// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The command line.

use super::*;

#[test]
fn cli_parser_handles_all_required_flags_and_defaults() {
    let outcome = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/test-run",
        "--cpus",
        "6",
        "--memory-mb",
        "4096",
        "--code",
        "/tmp/edk2-aarch64-code.fd",
        "--vars",
        "/tmp/vars.fd",
        "--disk",
        "/tmp/disk.raw",
        "--disk-serial",
        "win0",
        "--disk-queues",
        "4",
        "--disk-flush",
        "barrier",
        "--disk-nocache",
        "1",
        "--ram-swap-mb",
        "1024",
        "--mac",
        "52:54:00:aa:bb:cc",
        "--hostfwd",
        "tcp:2252:22",
        "--hostfwd",
        "tcp:8080:80",
        "--mtu",
        "32768",
        "--fw-cfg",
        "opt/com.ruxn.guesthouse/tso=1",
        "--fw-cfg",
        "opt/com.ruxn.guesthouse/graphics=kosm",
        "--tso",
        "1",
        "--kosm-bus",
        "input+stream",
    ])
    .unwrap();

    let CliParseOutcome::Run(cfg) = outcome else {
        panic!("expected Run outcome");
    };
    assert_eq!(cfg.cpus, 6);
    assert_eq!(cfg.memory_mb, 4096);
    assert_eq!(cfg.disks.len(), 1);
    assert_eq!(cfg.disk_serial, "win0");
    assert_eq!(cfg.disk_queues, 4);
    assert_eq!(cfg.disk_flush, BlockFlushMode::Barrier);
    assert!(cfg.disk_nocache);
    assert_eq!(cfg.ram_swap_mb, 1024);
    assert_eq!(cfg.mac, [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc]);
    assert_eq!(
        cfg.hostfwds,
        vec![
            NetHostFwd { host_port: 2252, guest_port: 22, udp: false },
            NetHostFwd { host_port: 8080, guest_port: 80, udp: false },
        ]
    );
    assert_eq!(cfg.mtu, 32768);
    assert_eq!(cfg.fw_cfg.len(), 2);
    assert!(cfg.tso);
    assert!(cfg.balloon);
    assert_eq!(cfg.kosm_bus.as_deref(), Some("input+stream"));
    assert_eq!(cfg.resolved_vmm_sock(), Some(PathBuf::from("/tmp/test-run/vmm.sock")));
    assert_eq!(cfg.resolved_pid_file(), Some(PathBuf::from("/tmp/test-run/vmm.pid")));
    assert_eq!(cfg.resolved_console_log(), Some(PathBuf::from("/tmp/test-run/console.log")));
}

#[test]
fn cli_parser_handles_a_full_set_of_flags() {
    let outcome = MachineConfig::parse_args([
        "--run-dir",
        "/s/Run/fed",
        "--cpus",
        "6",
        "--memory-mb",
        "8192",
        "--code",
        "/fw/edk2-aarch64-code.fd",
        "--vars",
        "/vm/vars.fd",
        "--disk",
        "/vm/disk.img",
        "--disk",
        "/vm/data1.img",
        "--disk-serial",
        "win0",
        "--disk-queues",
        "4",
        "--disk-flush",
        "full",
        "--disk-nocache",
        "0",
        "--ram-swap-mb",
        "2048",
        "--mac",
        "52:54:00:ab:cd:ef",
        "--hostfwd",
        "tcp:2222:22",
        "--hostfwd",
        "udp:5353:5353",
        "--fw-cfg",
        "opt/com.ruxn.guesthouse/scale=2",
        "--tso",
        "1",
        "--balloon",
        "1",
        "--pvg-socket",
        "/s/Run/fed/host.sock",
        "--pvg-rom",
        "/fw/kosmfb.rom",
        "--pvg-hostmem-mb",
        "1024",
        "--pvg-kosm-only",
        "1",
        "--kosm-bus",
        "input+stream+fs+net+audio",
        "--fs-path",
        "/Users/alex/Work",
        "--fs-bin",
        "/helpers/guesthouse-fsd",
        "--fs-tag",
        "guesthouse-fs",
        "--fs-writable",
        "1",
        "--fs-project",
        "1",
        "--fs-noflush",
        "0",
        "--fs-quarantine",
        "1",
        "--fs-cache-ms",
        "1000",
        "--net-queues",
        "4",
        "--net-host-loopback",
        "1",
        "--net-guestfwd",
        "10.0.2.4:80:/s/Run/fed/share.sock",
        "--audio-rate",
        "48000",
        "--audio-channels",
        "2",
        "--audio-volume",
        "204",
        "--audio-muted",
        "0",
        "--audio-capture",
        "1",
    ])
    .unwrap();

    let CliParseOutcome::Run(cfg) = outcome else {
        panic!("expected Run outcome");
    };
    assert_eq!(cfg.disks.len(), 2);
    assert_eq!(cfg.pvg_socket, Some(PathBuf::from("/s/Run/fed/host.sock")));
    assert_eq!(cfg.pvg_rom, Some(PathBuf::from("/fw/kosmfb.rom")));
    assert_eq!(cfg.pvg_hostmem_mb, 1024);
    assert!(cfg.pvg_kosm_only);
    assert_eq!(cfg.kosm_bus.as_deref(), Some("input+stream+fs+net+audio"));
    assert!(cfg.kosm_net_active());
    assert_eq!(cfg.mtu, 32_768);
    assert_eq!(
        cfg.hostfwds,
        vec![
            NetHostFwd { host_port: 2222, guest_port: 22, udp: false },
            NetHostFwd { host_port: 5353, guest_port: 5353, udp: true },
        ]
    );
    assert_eq!(cfg.fs_path, Some(PathBuf::from("/Users/alex/Work")));
    assert_eq!(cfg.fs_bin, Some(PathBuf::from("/helpers/guesthouse-fsd")));
    assert_eq!(cfg.fs_tag, "guesthouse-fs");
    assert!(cfg.fs_writable);
    assert!(cfg.fs_project);
    assert!(!cfg.fs_noflush);
    assert!(cfg.fs_quarantine);
    assert_eq!(cfg.fs_cache_ms, 1000);
    assert_eq!(cfg.net_queues, 4);
    assert!(cfg.net_host_loopback);
    assert_eq!(
        cfg.net_guestfwds,
        vec![NetGuestFwd {
            guest_ipv4: Ipv4Addr::new(10, 0, 2, 4).to_bits(),
            guest_port: 80,
            unix_path: PathBuf::from("/s/Run/fed/share.sock"),
        }]
    );
    assert_eq!(cfg.audio_rate, 48_000);
    assert_eq!(cfg.audio_channels, 2);
    assert_eq!(cfg.audio_volume, 204);
    assert!(!cfg.audio_muted);
    assert!(cfg.audio_capture);
    assert!(cfg.balloon);
}

#[test]
fn cli_parser_default_mtu_and_pvg_hostmem_follow_active_services() {
    // Without Kosm-Net: default MTU is 1500, default pvg_hostmem_mb is 0.
    let CliParseOutcome::Run(virtio_net_cfg) = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/r",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--kosm-bus",
        "input+stream",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(!virtio_net_cfg.kosm_net_active());
    assert_eq!(virtio_net_cfg.mtu, 1500);
    assert_eq!(virtio_net_cfg.pvg_hostmem_mb, 0);
    assert!(virtio_net_cfg.balloon);

    // With Kosm-Net + --pvg-socket (no explicit --mtu or --pvg-hostmem-mb):
    // default MTU is 32768 and default pvg_hostmem_mb is 512.
    let CliParseOutcome::Run(kosm_net_cfg) = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/r",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--pvg-socket",
        "/tmp/r/host.sock",
        "--kosm-bus",
        "input+stream+net",
        "--balloon",
        "0",
        "--net-queues",
        "9",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(kosm_net_cfg.kosm_net_active());
    assert_eq!(kosm_net_cfg.mtu, 32_768);
    assert_eq!(kosm_net_cfg.pvg_hostmem_mb, 512);
    assert!(!kosm_net_cfg.balloon);
    assert_eq!(kosm_net_cfg.net_queues, 4); // clamped 1..=4

    // Explicit --mtu and --pvg-hostmem-mb 0 override defaults.
    let CliParseOutcome::Run(override_cfg) = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/r",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--pvg-socket",
        "/tmp/r/host.sock",
        "--pvg-hostmem-mb",
        "0",
        "--kosm-bus",
        "net",
        "--mtu",
        "9000",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(override_cfg.mtu, 9000);
    assert_eq!(override_cfg.pvg_hostmem_mb, 0);

    // Windows defaults --pvg-hostmem-mb to 0 (avoids BAR 2 ahead of BAR 4 for pre-BAR-match
    // ruxnwddm); explicit --pvg-hostmem-mb still overrides.
    let CliParseOutcome::Run(win_default_cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--run-dir",
        "/tmp/r",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--pvg-socket",
        "/tmp/r/host.sock",
        "--kosm-bus",
        "input+stream",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(win_default_cfg.pvg_hostmem_mb, 0);

    let CliParseOutcome::Run(win_explicit_cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--run-dir",
        "/tmp/r",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--pvg-socket",
        "/tmp/r/host.sock",
        "--pvg-hostmem-mb",
        "256",
        "--kosm-bus",
        "input+stream",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(win_explicit_cfg.pvg_hostmem_mb, 256);
}

#[test]
fn cli_parser_guest_defaults_and_order_independent_overrides() {
    // Default (`--guest` omitted -> Linux): acpi=false, smbios=true, virtio, pvg_slot=0x10.
    let CliParseOutcome::Run(linux_default) =
        MachineConfig::parse_args(["--code", "/fw/code.fd", "--vars", "/vm/vars.fd"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(linux_default.guest, GuestOs::Linux);
    assert!(!linux_default.acpi);
    assert!(linux_default.smbios);
    assert!(linux_default.smbios_oem.is_empty());
    assert_eq!(linux_default.disk_controller, DiskController::Virtio);
    assert_eq!(linux_default.pvg_slot, 0x10);
    assert!(linux_default.tpm_socket.is_none());
    assert!(!linux_default.tpm_builtin);
    assert!(!linux_default.tpm_enabled());

    // `--guest linux` explicit defaults.
    let CliParseOutcome::Run(linux_cfg) =
        MachineConfig::parse_args(["--guest", "linux", "--code", "/fw/code.fd", "--vars", "/vm/vars.fd"])
            .unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(linux_cfg.guest, GuestOs::Linux);
    assert!(!linux_cfg.acpi);
    assert!(linux_cfg.smbios);
    assert_eq!(linux_cfg.disk_controller, DiskController::Virtio);
    assert_eq!(linux_cfg.pvg_slot, 0x10);

    // `--guest windows` defaults: acpi=true, smbios=true, nvme, pvg_slot=0x06.
    let CliParseOutcome::Run(win_cfg) =
        MachineConfig::parse_args(["--guest", "windows", "--code", "/fw/code.fd", "--vars", "/vm/vars.fd"])
            .unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(win_cfg.guest, GuestOs::Windows);
    assert!(win_cfg.acpi);
    assert!(win_cfg.smbios);
    assert_eq!(win_cfg.disk_controller, DiskController::Nvme);
    assert_eq!(win_cfg.pvg_slot, 0x06);
    assert!(!win_cfg.tpm_enabled());

    // Explicit overrides BEFORE `--guest linux` must NOT be clobbered by `--guest linux`.
    let CliParseOutcome::Run(override_before_linux) = MachineConfig::parse_args([
        "--pvg-slot",
        "0x06",
        "--acpi",
        "1",
        "--disk-controller",
        "nvme",
        "--tpm-builtin",
        "1",
        "--smbios-oem",
        "ds=nocloud",
        "--smbios-oem",
        "extra=1",
        "--guest",
        "linux",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(override_before_linux.guest, GuestOs::Linux);
    assert!(override_before_linux.acpi);
    assert!(override_before_linux.smbios);
    assert_eq!(override_before_linux.smbios_oem, vec!["ds=nocloud", "extra=1"]);
    assert_eq!(override_before_linux.disk_controller, DiskController::Nvme);
    assert_eq!(override_before_linux.pvg_slot, 0x06);
    assert!(override_before_linux.tpm_builtin);
    assert!(override_before_linux.tpm_socket.is_none());
    assert!(override_before_linux.tpm_enabled());

    // Explicit overrides BEFORE `--guest windows` (decimal slot, false bools, `--tpm-socket`).
    let CliParseOutcome::Run(override_before_win) = MachineConfig::parse_args([
        "--acpi",
        "false",
        "--smbios",
        "false",
        "--disk-controller",
        "virtio",
        "--pvg-slot",
        "16",
        "--tpm-socket",
        "/tmp/swtpm.sock",
        "--tpm-builtin",
        "false",
        "--guest",
        "windows",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(override_before_win.guest, GuestOs::Windows);
    assert!(!override_before_win.acpi);
    assert!(!override_before_win.smbios);
    assert_eq!(override_before_win.disk_controller, DiskController::Virtio);
    assert_eq!(override_before_win.pvg_slot, 16);
    assert_eq!(override_before_win.tpm_socket, Some(PathBuf::from("/tmp/swtpm.sock")));
    assert!(!override_before_win.tpm_builtin);
    assert!(override_before_win.tpm_enabled());

    // Boundary valid `--pvg-slot` values (`1` and `31` / `0x1f`).
    let CliParseOutcome::Run(slot1) =
        MachineConfig::parse_args(["--pvg-slot", "1", "--code", "/fw/code.fd", "--vars", "/vm/vars.fd"])
            .unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(slot1.pvg_slot, 1);

    let CliParseOutcome::Run(slot31) =
        MachineConfig::parse_args(["--pvg-slot", "0x1f", "--code", "/fw/code.fd", "--vars", "/vm/vars.fd"])
            .unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(slot31.pvg_slot, 31);
}

#[test]
fn cli_parser_rejects_invalid_pvg_slot_guest_controller_and_tpm_conflict() {
    let base = ["--code", "/fw/code.fd", "--vars", "/vm/vars.fd"];
    for bad_slot in ["0", "0x00", "32", "0x20", "255", "-1", "bogus", "0xZZ"] {
        let mut args = base.to_vec();
        args.extend(["--pvg-slot", bad_slot]);
        assert!(MachineConfig::parse_args(args).is_err(), "--pvg-slot {bad_slot} must be rejected");
    }

    // Invalid `--guest` and `--disk-controller`.
    assert!(MachineConfig::parse_args(["--code", "a", "--vars", "b", "--guest", "freebsd"]).is_err());
    assert!(MachineConfig::parse_args(["--code", "a", "--vars", "b", "--disk-controller", "ahci"]).is_err());

    // Mutually exclusive `--tpm-socket` + `--tpm-builtin 1`.
    assert!(
        MachineConfig::parse_args([
            "--code",
            "a",
            "--vars",
            "b",
            "--tpm-socket",
            "/tmp/tpm.sock",
            "--tpm-builtin",
            "1",
        ])
        .is_err()
    );
    // Empty `--tpm-socket`.
    assert!(MachineConfig::parse_args(["--code", "a", "--vars", "b", "--tpm-socket", ""]).is_err());
}

#[test]
fn cli_parser_accepts_exact_native_launch_windows11_and_linux_command_args() {
    // Exact CLI surface emitted by `mac/host/src/vmm/native.rs::NativeLaunch::command_args`
    // for Windows 11 ARM64 with swtpm, NVMe primary + extra disk, and Profil B at 00:06.0/1.
    let win11_args = [
        "--guest",
        "windows",
        "--acpi",
        "1",
        "--smbios",
        "1",
        "--run-dir",
        "/s/Run/win11",
        "--cpus",
        "4",
        "--memory-mb",
        "8192",
        "--code",
        "/fw/edk2-aarch64-secure-code.fd",
        "--vars",
        "/vm/win11/vars.fd",
        "--disk",
        "/vm/win11/disk.img",
        "--disk",
        "/vm/win11/games.img",
        "--disk-controller",
        "nvme",
        "--disk-serial",
        "win0",
        "--disk-queues",
        "4",
        "--disk-flush",
        "barrier",
        "--disk-nocache",
        "0",
        "--mac",
        "52:54:00:11:22:33",
        "--hostfwd",
        "tcp:3389:3389",
        "--mtu",
        "1500",
        "--tso",
        "0",
        "--balloon",
        "0",
        "--console-log",
        "/s/Run/win11/serial.log",
        "--vmm-sock",
        "/s/Run/win11/vmm.sock",
        "--pid-file",
        "/s/Run/win11/vmm.pid",
        "--tpm-socket",
        "/s/Run/win11/tpm.sock",
        "--pvg-slot",
        "0x06",
        "--pvg-socket",
        "/s/Run/win11/host.sock",
        "--pvg-rom",
        "/fw/kosmfb.rom",
        "--pvg-hostmem-mb",
        "0",
        "--pvg-kosm-only",
        "1",
        "--kosm-bus",
        "input+stream",
    ];
    let CliParseOutcome::Run(win_cfg) = MachineConfig::parse_args(win11_args).unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(win_cfg.guest, GuestOs::Windows);
    assert!(win_cfg.acpi);
    assert!(win_cfg.smbios);
    assert_eq!(win_cfg.disk_controller, DiskController::Nvme);
    assert_eq!(win_cfg.pvg_slot, 0x06);
    assert_eq!(win_cfg.pvg_hostmem_mb, 0);
    assert_eq!(win_cfg.tpm_socket, Some(PathBuf::from("/s/Run/win11/tpm.sock")));
    assert!(!win_cfg.tpm_builtin);
    assert!(win_cfg.tpm_enabled());

    // Verify Windows PCI slot plan: primary NVMe at 00:02.0, Profil B at 00:06.0/1,
    // extra disk automatically skips 0x06 and lands at 00:07.0.
    let win_plan = PciSlotPlan::from_config(&win_cfg).unwrap();
    assert_eq!(win_plan.net_bdf, Some(PciBdf::new(0, 1, 0)));
    assert_eq!(win_plan.primary_disk_bdf, Some(PciBdf::new(0, 2, 0)));
    assert_eq!(win_plan.ram_swap_bdf, None);
    assert_eq!(win_plan.rng_bdf, PciBdf::new(0, 4, 0));
    assert_eq!(win_plan.balloon_bdf, None);
    assert_eq!(win_plan.pvg_slot, 0x06);
    assert_eq!(win_plan.extra_disk_bdfs, vec![PciBdf::new(0, 7, 0)]);

    // Exact CLI surface emitted by `native.rs` for Linux NVMe + ACPI override + NoCloud OEM.
    let linux_nvme_args = [
        "--guest",
        "linux",
        "--acpi",
        "1",
        "--smbios",
        "1",
        "--smbios-oem",
        "ds=nocloud",
        "--run-dir",
        "/s/Run/fed",
        "--cpus",
        "6",
        "--memory-mb",
        "8192",
        "--code",
        "/fw/edk2-aarch64-code.fd",
        "--vars",
        "/vm/vars.fd",
        "--disk",
        "/vm/disk.img",
        "--disk",
        "/vm/data1.img",
        "--disk-controller",
        "nvme",
        "--disk-serial",
        "win0",
        "--disk-queues",
        "4",
        "--disk-flush",
        "full",
        "--disk-nocache",
        "0",
        "--ram-swap-mb",
        "2048",
        "--mac",
        "52:54:00:ab:cd:ef",
        "--hostfwd",
        "tcp:2222:22",
        "--mtu",
        "32768",
        "--fw-cfg",
        "opt/com.ruxn.guesthouse/scale=2",
        "--tso",
        "1",
        "--balloon",
        "1",
        "--console-log",
        "/s/Run/fed/serial.log",
        "--vmm-sock",
        "/s/Run/fed/vmm.sock",
        "--pid-file",
        "/s/Run/fed/vmm.pid",
        "--pvg-slot",
        "0x10",
        "--pvg-socket",
        "/s/Run/fed/host.sock",
        "--pvg-rom",
        "/fw/kosmfb.rom",
        "--pvg-hostmem-mb",
        "1024",
        "--pvg-kosm-only",
        "1",
        "--kosm-bus",
        "input+stream+net",
        "--net-queues",
        "2",
        "--net-host-loopback",
        "0",
    ];
    let CliParseOutcome::Run(lin_cfg) = MachineConfig::parse_args(linux_nvme_args).unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(lin_cfg.guest, GuestOs::Linux);
    assert!(lin_cfg.acpi);
    assert!(lin_cfg.smbios);
    assert_eq!(lin_cfg.smbios_oem, vec!["ds=nocloud"]);
    assert_eq!(lin_cfg.disk_controller, DiskController::Nvme);
    assert_eq!(lin_cfg.pvg_slot, 0x10);
    let lin_plan = PciSlotPlan::from_config(&lin_cfg).unwrap();
    assert_eq!(lin_plan.net_bdf, None);
    assert_eq!(lin_plan.primary_disk_bdf, Some(PciBdf::new(0, 2, 0)));
    assert_eq!(lin_plan.ram_swap_bdf, Some(PciBdf::new(0, 3, 0)));
    assert_eq!(lin_plan.rng_bdf, PciBdf::new(0, 4, 0));
    assert_eq!(lin_plan.balloon_bdf, Some(PciBdf::new(0, 5, 0)));
    assert_eq!(lin_plan.extra_disk_bdfs, vec![PciBdf::new(0, 6, 0)]);
    assert_eq!(lin_plan.pvg_slot, 0x10);
}

#[test]
fn cli_parser_rejects_missing_required_or_invalid_flags() {
    assert!(MachineConfig::parse_args(["--cpus", "4"]).is_err());
    assert!(MachineConfig::parse_args(["--code", "a", "--vars", "b", "--disk-flush", "bogus"]).is_err());
    assert!(MachineConfig::parse_args(["--code", "a", "--vars", "b", "--hostfwd", "icmp:1:2"]).is_err());
    assert!(MachineConfig::parse_args(["--code", "a", "--vars", "b", "--mac", "ff:ff:ff:ff:ff:ff"]).is_err());
    assert!(
        MachineConfig::parse_args(["--run-dir", "/tmp/r", "--code", "a", "--vars", "b", "--kosm-bus", "fs",])
            .is_err()
    );
    assert!(MachineConfig::parse_args(["--code", "a", "--vars", "b", "--pvg-hostmem-mb", "300"]).is_err());
    assert!(
        MachineConfig::parse_args(
            ["--code", "a", "--vars", "b", "--net-guestfwd", "10.0.2.4:0:/tmp/x.sock",]
        )
        .is_err()
    );
    assert!(matches!(MachineConfig::parse_args(["--version"]).unwrap(), CliParseOutcome::Version));
    assert!(matches!(MachineConfig::parse_args(["--help"]).unwrap(), CliParseOutcome::Help));
}

#[test]
fn cli_parser_handles_linux_kvm_flags_and_validation() {
    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/kvm-run",
        "--code",
        "/usr/share/edk2/ovmf/OVMF_CODE.fd",
        "--vars",
        "/tmp/kvm-run/OVMF_VARS.fd",
        "--cpu-pin",
        "0-3,6,7",
        "--halt-poll-ns",
        "0",
        "--disk-cow",
        "auto",
        "--frame-sock",
        "/tmp/kvm-run/frames.sock",
        "--kvm-fd",
        "5",
        "--no-namespaces",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(cfg.cpu_pin.as_deref(), Some("0-3,6,7"));
    assert_eq!(cfg.halt_poll_ns, Some(0));
    assert_eq!(cfg.disk_cow, DiskCowMode::Auto);
    assert_eq!(cfg.frame_sock, Some(PathBuf::from("/tmp/kvm-run/frames.sock")));
    assert_eq!(cfg.kvm_fd, Some(5));
    assert!(cfg.no_namespaces);

    // Explicit `--no-namespaces 0` and `--no-namespaces` followed by another flag both work.
    let CliParseOutcome::Run(ns_off) = MachineConfig::parse_args([
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--no-namespaces",
        "0",
        "--disk-cow",
        "reflink",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(!ns_off.no_namespaces);
    assert_eq!(ns_off.disk_cow, DiskCowMode::Reflink);

    let CliParseOutcome::Run(ns_flag_mid) = MachineConfig::parse_args([
        "--no-namespaces",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--disk-cow",
        "overlay",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(ns_flag_mid.no_namespaces);
    assert_eq!(ns_flag_mid.disk_cow, DiskCowMode::Overlay);

    // Invalid KVM flag values are rejected cleanly.
    let base = ["--code", "/fw/code.fd", "--vars", "/fw/vars.fd"];
    for extra in [
        vec!["--disk-cow", "qcow2"],
        vec!["--halt-poll-ns", "notanumber"],
        vec!["--kvm-fd", "2"],
        vec!["--kvm-fd", "-1"],
        vec!["--kvm-fd", "abc"],
        vec!["--frame-sock", ""],
        vec!["--cpu-pin", ""],
        vec!["--no-namespaces", "2"],
    ] {
        let mut args: Vec<&str> = base.to_vec();
        args.extend(extra);
        assert!(MachineConfig::parse_args(args).is_err());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        // Linux x86_64 allows direct kernel boot without `--code` or `--vars`.
        let CliParseOutcome::Run(direct) = MachineConfig::parse_args([
            "--kernel",
            "/boot/vmlinuz",
            "--initrd",
            "/boot/initrd.img",
            "--append",
            "console=ttyS0",
            "--no-net",
            "1",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(direct.kernel, Some(PathBuf::from("/boot/vmlinuz")));
        assert!(direct.code_path.as_os_str().is_empty());
        assert!(direct.vars_path.as_os_str().is_empty());

        // Linux x86_64 allows OVMF `--code` without `--vars`.
        let CliParseOutcome::Run(ovmf_ro) =
            MachineConfig::parse_args(["--code", "/usr/share/edk2/ovmf/OVMF_CODE.fd", "--no-net", "1"])
                .unwrap()
        else {
            panic!("expected Run");
        };
        assert!(!ovmf_ro.code_path.as_os_str().is_empty());
        assert!(ovmf_ro.vars_path.as_os_str().is_empty());

        // Missing BOTH `--kernel` and `--code` fails validation.
        assert!(MachineConfig::parse_args(["--no-net", "1"]).is_err());

        // Invalid `--cpu-pin` syntax rejected via `CpuAffinity::parse`.
        for bad_pin in ["5-2", "abc", "0,,2", "999999"] {
            assert!(
                MachineConfig::parse_args(["--kernel", "/boot/vmlinuz", "--cpu-pin", bad_pin]).is_err(),
                "--cpu-pin {bad_pin} must fail validation"
            );
        }
    }
}

#[test]
fn cli_parser_parses_usb_stick_and_activates_xhci() {
    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--usb-stick",
        "/vm/stick.img",
    ])
    .unwrap() else {
        panic!("expected Run outcome");
    };
    assert_eq!(cfg.usb_stick.as_deref(), Some(Path::new("/vm/stick.img")));
    assert!(cfg.xhci_active());

    let err =
        MachineConfig::parse_args(["--code", "/fw/code.fd", "--vars", "/vm/vars.fd", "--usb-stick", ""])
            .unwrap_err();
    assert!(err.contains("--usb-stick"), "unexpected error: {err}");

    let err = MachineConfig::parse_args([
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--usb-stick",
        "/vm/stick.img",
        "--xhci",
        "0",
    ])
    .unwrap_err();
    assert!(err.contains("--xhci 0"), "unexpected error: {err}");
}

#[test]
fn cli_parser_validates_ipa_bits_override_and_ram_ceiling() {
    let base = ["--code", "/fw/code.fd", "--vars", "/fw/vars.fd"];
    let CliParseOutcome::Run(c36) =
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "36"])).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(c36.ipa_bits, Some(36));

    let CliParseOutcome::Run(c40) =
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "40"])).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(c40.ipa_bits, Some(40));

    assert!(
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "32"]))
            .unwrap_err()
            .contains("must be 36 or 40")
    );
    assert!(
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "36", "--memory-mb", "60000"]))
            .unwrap_err()
            .contains("36-bit IPA RAM ceiling")
    );
}
