// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

fn launch() -> Launch {
    Launch {
        kind: WINDOWS.into(),
        scale: DEFAULT_SCALE,
        keyboard: None,
        sound: false,
        sound_on: true,
        tso: false,
        large_mtu: false,
        memory_give_back: false,
        host_swap_mb: 0,
        kosm_input: false,
        kosm_bus: false,
        kosm_bus_services: KosmBusServices::default(),
        kosm_fs_bin: None,
        kosm_rom: Some("/s/Run/win/kosmfb.rom".into()),
        hostmem_mb: 0,
        cores: 4,
        memory_mb: 6144,
        disk: "/m/win/disk.img".into(),
        disk_flush: DiskFlush::Fsync,
        system_disk_virtio: false,
        firmware_code: "/f/edk2-aarch64-code.fd".into(),
        firmware_vars: "/m/win/edk2-arm-vars.fd".into(),
        stick: None,
        manual_linux: false,
        disk_first: false,
        installer: None,
        disc: None,
        answer_disc: None,
        installer_boot: None,
        modes: vec!["1024x768@60".into()],
        frame_name: "guesthouse.win".into(),
        run_dir: "/s/Run/win".into(),
        control_socket: "/s/Run/win/vmm.sock".into(),
        input_socket: "/s/Run/win/input.sock".into(),
        remote_socket: "/s/Run/win/remote.sock".into(),
        clipboard_socket: "/s/Run/win/clipboard.sock".into(),
        guest_agent_socket: "/s/Run/win/agent.sock".into(),
        app_windows_socket: None,
        host_socket: "/s/Run/win/host.sock".into(),
        host_control: "/s/Run/win/control.sock".into(),
        shared_folder: None,
        extra_disks: vec![],
        network: crate::network::NetworkSettings::default(),
        tpm_state: None,
        tpm_socket: None,
        secure_boot: false,
        vmm: crate::vmm::VmmPreference::Auto,
    }
}

#[test]
fn the_graphics_process_gets_its_sockets_frame_name_and_modes() {
    let mut launch = launch();
    launch.modes = vec!["1024x768@60".into(), "640x480@60".into()];
    assert_eq!(
        host_args(&launch),
        [
            "--socket",
            "/s/Run/win/host.sock",
            "--control",
            "/s/Run/win/control.sock",
            "--frames",
            "guesthouse.win",
            "--modes",
            "1024x768@60,640x480@60"
        ]
    );
    assert!(!host_args(&launch).iter().any(|arg| arg == "--window" || arg == "--kosm-only"));
}

#[test]
fn the_graphics_sockets_count_for_length() {
    let mut long = launch();
    long.host_control = PathBuf::from("/x".repeat(60));
    assert!(long.problem().unwrap().contains("too long"));
}

#[test]
fn modes_at_refresh_updates_rate_and_clamps_bounds() {
    let base = vec!["1280x800@60".into(), "1920x1080@120".into(), "plain".into()];
    assert_eq!(modes_at_refresh(&base, 240), vec!["1280x800@240", "1920x1080@240", "plain"]);
    assert_eq!(modes_at_refresh(&base, 0), vec!["1280x800@60", "1920x1080@60", "plain"]);
    assert_eq!(modes_at_refresh(&base, 500), vec!["1280x800@240", "1920x1080@240", "plain"]);
}

#[test]
fn long_socket_paths_and_missing_files_are_reported_before_starting() {
    let mut long = launch();
    long.input_socket = PathBuf::from("/x".repeat(60));
    assert!(long.problem().unwrap().contains("too long"));
    // The files in the fixture do not exist.
    assert!(launch().problem().unwrap().contains("is not there"));
}

#[test]
fn share_env_sets_access_and_quarantine_flags() {
    let share = SharedFolder {
        path: PathBuf::from("/Users/alex/Shared Files"),
        read_only: true,
        quarantine: true,
        way: ShareWay::WebDav {
            program: "/bin/share".into(),
            key: "k1".into(),
            socket: true,
            folders: vec![],
        },
    };
    let env = share_env(&share, "k1", Path::new("/s/Run/win"));
    assert!(env.contains(&("SHARE_ACCESS", "read-only-quarantine".into())));
}

#[path = "kosm_tests.rs"]
mod kosm_tests;
