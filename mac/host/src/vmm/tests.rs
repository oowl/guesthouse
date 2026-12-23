// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use std::os::unix::net::UnixListener;

#[test]
fn preference_serializes_deserializes_and_parses_env_aliases() {
    assert_eq!(VmmPreference::default(), VmmPreference::Auto);
    assert_eq!(serde_json::to_string(&VmmPreference::Auto).unwrap(), "\"auto\"");
    assert_eq!(serde_json::to_string(&VmmPreference::GuesthouseVmm).unwrap(), "\"guesthouse-vmm\"");

    assert_eq!(serde_json::from_str::<VmmPreference>("\"auto\"").unwrap(), VmmPreference::Auto);
    assert_eq!(serde_json::from_str::<VmmPreference>("\"qemu\"").unwrap(), VmmPreference::Auto);
    assert_eq!(
        serde_json::from_str::<VmmPreference>("\"guesthouse-vmm\"").unwrap(),
        VmmPreference::GuesthouseVmm
    );
    assert!(serde_json::from_str::<VmmPreference>("\"unknown\"").is_err());

    assert_eq!(VmmPreference::parse("qemu"), Some(VmmPreference::Auto));
    assert_eq!(VmmPreference::parse(" QEMU "), Some(VmmPreference::Auto));
    assert_eq!(VmmPreference::parse("native"), Some(VmmPreference::GuesthouseVmm));
    assert_eq!(VmmPreference::parse("guesthouse-vmm"), Some(VmmPreference::GuesthouseVmm));
    assert_eq!(VmmPreference::parse("auto"), Some(VmmPreference::Auto));
    assert_eq!(VmmPreference::parse(""), None);
    assert_eq!(VmmPreference::parse("virtualbox"), None);
}

#[test]
fn kind_metadata_names_match_expected_conventions() {
    assert_eq!(VmmKind::GuesthouseVmm.control_socket_name(), "vmm.sock");
    assert_eq!(VmmKind::GuesthouseVmm.pid_file_name(), "vmm.pid");
    assert_eq!(VmmKind::GuesthouseVmm.log_file_name(), "vmm.log");
    assert_eq!(VmmKind::GuesthouseVmm.display_name(), "guesthouse-vmm");
}

#[test]
fn routing_policy_enforces_auto_explicit_and_env_override_rules() {
    let linux_native = VmmEligibility { native_available: true, is_linux: true, ..Default::default() };

    // Auto routes eligible Linux VMs to native when available.
    assert!(linux_native.is_auto_eligible());
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &linux_native),
        Ok(VmmKind::GuesthouseVmm)
    );
    if VmmPreference::from_env().is_none() {
        assert_eq!(resolve_vmm(VmmPreference::Auto, &linux_native), VmmKind::GuesthouseVmm);
    }

    // Daily-driver and Wave 3B features now supported natively remain auto-eligible individually
    // and combined.
    let win_ready = VmmRoutingContext {
        native_available: true,
        is_windows: true,
        windows_kosm_bus_ready: true,
        ..Default::default()
    };
    for promoted in [
        VmmRoutingContext { is_offline_net: true, ..linux_native },
        VmmRoutingContext { has_readonly_extra_disk: true, ..linux_native },
        VmmRoutingContext { has_nvme_extra_disk: true, ..linux_native },
        VmmRoutingContext { has_remote_view: true, ..linux_native },
        VmmRoutingContext { has_mcp_control: true, ..linux_native },
        VmmRoutingContext { is_installer: true, ..linux_native },
        VmmRoutingContext { has_cdrom_disc: true, ..linux_native },
        VmmRoutingContext { has_tpm: true, ..linux_native },
        VmmRoutingContext {
            is_offline_net: true,
            has_readonly_extra_disk: true,
            has_nvme_extra_disk: true,
            has_remote_view: true,
            has_mcp_control: true,
            is_installer: true,
            has_cdrom_disc: true,
            has_tpm: true,
            ..linux_native
        },
        win_ready,
        VmmRoutingContext { is_bridged_net: true, ..linux_native },
        VmmRoutingContext { has_legacy_9p_share: true, ..linux_native },
        VmmRoutingContext { is_bridged_net: true, ..win_ready },
        VmmRoutingContext {
            is_bridged_net: true,
            has_tpm: true,
            has_cdrom_disc: true,
            is_installer: true,
            has_nvme_extra_disk: true,
            has_remote_view: true,
            has_mcp_control: true,
            ..win_ready
        },
    ] {
        assert!(promoted.is_auto_eligible(), "expected auto-eligible: {promoted:?}");
        assert_eq!(promoted.auto_fallback_reason(), None);
        assert_eq!(promoted.native_blocker(), None);
        assert_eq!(
            resolve_vmm_decision_with_env(VmmPreference::Auto, None, &promoted),
            Ok(VmmKind::GuesthouseVmm)
        );
        assert_eq!(
            resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &promoted),
            Ok(VmmKind::GuesthouseVmm)
        );
    }

    // All preferences route to native guesthouse-vmm when unblocked.
    for pref in [VmmPreference::Auto, VmmPreference::GuesthouseVmm] {
        assert_eq!(resolve_vmm_decision_with_env(pref, None, &linux_native), Ok(VmmKind::GuesthouseVmm));
    }

    // Unsupported host arch, missing native binary, and legacy PVG all fail cleanly.
    for (blocked, expected_substr) in [
        (VmmRoutingContext { is_unsupported_arch: true, ..linux_native }, "arm64"),
        (VmmRoutingContext { native_available: false, ..linux_native }, "not available"),
        (VmmRoutingContext { has_legacy_pvg: true, ..linux_native }, "PVG"),
    ] {
        let err = resolve_vmm_decision_with_env(VmmPreference::Auto, None, &blocked)
            .expect_err("must reject blocked native launch");
        assert!(err.contains(expected_substr), "expected '{expected_substr}' in '{err}'");
        assert!(resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &blocked).is_err());
        assert_eq!(resolve_vmm_with_env(VmmPreference::Auto, None, &blocked), VmmKind::GuesthouseVmm);
        assert_eq!(resolve_vmm(VmmPreference::Auto, &blocked), VmmKind::GuesthouseVmm);
    }
}

#[test]
fn from_launch_derives_full_eligibility_matrix_for_linux_and_windows() {
    use crate::launch::{DiskFlush, Launch, ShareWay, SharedFolder};
    use crate::network::{NetworkMode, NetworkSettings};

    let base_linux = Launch {
        kind: crate::launch::LINUX.into(),
        scale: 2,
        keyboard: None,
        sound: true,
        sound_on: true,
        tso: true,
        large_mtu: true,
        memory_give_back: true,
        host_swap_mb: 2048,
        kosm_input: false,
        kosm_bus: true,
        kosm_bus_services: Default::default(),
        kosm_fs_bin: None,
        kosm_rom: Some("/fw/kosmfb.rom".into()),
        hostmem_mb: 1024,
        cores: 4,
        memory_mb: 4096,
        disk: "/vm/disk.img".into(),
        disk_flush: DiskFlush::Fsync,
        system_disk_virtio: true,
        firmware_code: "/fw/code.fd".into(),
        firmware_vars: "/vm/vars.fd".into(),
        stick: None,
        manual_linux: false,
        disk_first: false,
        installer: None,
        disc: None,
        answer_disc: None,
        installer_boot: None,
        modes: vec!["1920x1080@60".into()],
        frame_name: "guesthouse.fed".into(),
        run_dir: "/run/fed".into(),
        control_socket: "/run/fed/qmp.sock".into(),
        input_socket: "/run/fed/input.sock".into(),
        remote_socket: "/run/fed/remote.sock".into(),
        clipboard_socket: "/run/fed/clip.sock".into(),
        guest_agent_socket: "/run/fed/agent.sock".into(),
        app_windows_socket: None,
        host_socket: "/run/fed/host.sock".into(),
        host_control: "/run/fed/control.sock".into(),
        shared_folder: None,
        extra_disks: vec![],
        network: NetworkSettings::default(),
        tpm_state: None,
        tpm_socket: None,
        secure_boot: false,
        vmm: VmmPreference::Auto,
    };

    // Standard Linux NAT desktop -> eligible for GuesthouseVmm.
    let ctx = VmmRoutingContext::from_launch(&base_linux, true, false);
    assert_eq!(resolve_vmm_decision_with_env(VmmPreference::Auto, None, &ctx), Ok(VmmKind::GuesthouseVmm));

    // VirtIO-FS / Kosm-FS shared folder -> still eligible for GuesthouseVmm.
    let with_virtiofs = Launch {
        shared_folder: Some(SharedFolder {
            path: "/Users/me/Work".into(),
            read_only: false,
            quarantine: true,
            way: ShareWay::VirtioFs { project_files: true, cache_ms: 1000, iothread: true },
        }),
        ..base_linux.clone()
    };
    assert_eq!(
        resolve_vmm_decision_with_env(
            VmmPreference::Auto,
            None,
            &VmmRoutingContext::from_launch(&with_virtiofs, true, false)
        ),
        Ok(VmmKind::GuesthouseVmm)
    );

    // Windows routes natively regardless of Kosm-Bus readiness marker.
    let win = Launch {
        kind: crate::launch::WINDOWS.into(),
        system_disk_virtio: false,
        tpm_state: Some("/vm/tpm".into()),
        tpm_socket: Some("/run/win/tpm.sock".into()),
        ..base_linux.clone()
    };
    let win_ctx = VmmRoutingContext::from_launch(&win, true, false);
    assert!(win_ctx.is_windows);
    assert!(!win_ctx.is_linux);
    assert!(win_ctx.has_tpm);
    assert!(!win_ctx.windows_kosm_bus_ready);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &win_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
    assert_eq!(win_ctx.auto_fallback_reason(), None);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &win_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );

    let win_unattended = Launch {
        installer: Some("/iso/win11.iso".into()),
        answer_disc: Some("/vm/answers.iso".into()),
        stick: Some("/vm/stick.img".into()),
        ..win.clone()
    };
    let win_unattended_ctx = VmmRoutingContext::from_launch(&win_unattended, true, false);
    assert!(win_unattended_ctx.needs_uefi_cdrom_boot);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &win_unattended_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
    let win_manual_iso = Launch { installer: Some("/iso/win11.iso".into()), ..win.clone() };
    let win_manual_ctx = VmmRoutingContext::from_launch(&win_manual_iso, true, false);
    assert!(win_manual_ctx.needs_uefi_cdrom_boot);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &win_manual_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );

    // Explicit native still blocks truly unsupported features (legacy PVG, missing native binary).
    // Bridged networking (vmnet) and Linux legacy 9p shares (auto-promoted to VirtIO-FS) now run natively.
    for (blocked, expected_substr) in [
        (VmmRoutingContext { native_available: false, ..win_ctx }, "not available"),
        (VmmRoutingContext { has_legacy_pvg: true, ..win_ctx }, "PVG"),
    ] {
        let err = resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &blocked)
            .expect_err("unsupported feature must be rejected for explicit native");
        assert!(err.contains(expected_substr), "expected '{expected_substr}' in '{err}'");
    }

    // Bridged networking -> GuesthouseVmm via net-helper vmnet-bridged.
    let bridged = Launch {
        network: NetworkSettings { mode: NetworkMode::Bridged, ..Default::default() },
        ..base_linux.clone()
    };
    let bridged_ctx = VmmRoutingContext::from_launch(&bridged, true, false);
    assert!(bridged_ctx.is_bridged_net);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &bridged_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &bridged_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );

    // Legacy 9p share -> GuesthouseVmm (auto-promoted to VirtIO-FS).
    let nine_p = Launch {
        shared_folder: Some(SharedFolder {
            path: "/Users/me/Work".into(),
            read_only: true,
            quarantine: false,
            way: ShareWay::Virtio9p { mount_tag: "guesthouse-share".into() },
        }),
        ..base_linux.clone()
    };
    let nine_p_ctx = VmmRoutingContext::from_launch(&nine_p, true, false);
    assert!(nine_p_ctx.has_legacy_9p_share);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &nine_p_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &nine_p_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );

    // Offline networking, read-only extra disks, and NVMe extra disks all route to GuesthouseVmm
    // in Auto and explicit native modes.
    use crate::extra_disks::DiskController;
    use crate::launch::ExtraDiskLaunch;
    let offline_linux = Launch {
        network: NetworkSettings { mode: NetworkMode::None, ..Default::default() },
        ..base_linux.clone()
    };
    let ro_extra = Launch {
        extra_disks: vec![ExtraDiskLaunch {
            path: "/vm/ro.img".into(),
            read_only: true,
            controller: DiskController::VirtioBlk,
        }],
        ..base_linux.clone()
    };
    let nvme_extra = Launch {
        extra_disks: vec![ExtraDiskLaunch {
            path: "/vm/data.img".into(),
            read_only: false,
            controller: DiskController::Nvme,
        }],
        ..base_linux.clone()
    };
    let ro_nvme_extra = Launch {
        extra_disks: vec![ExtraDiskLaunch {
            path: "/vm/ro-nvme.img".into(),
            read_only: true,
            controller: DiskController::Nvme,
        }],
        ..base_linux.clone()
    };
    let virtio_rw_extra = Launch {
        extra_disks: vec![ExtraDiskLaunch {
            path: "/vm/rw.img".into(),
            read_only: false,
            controller: DiskController::VirtioBlk,
        }],
        ..base_linux.clone()
    };
    // Wave 3B promoted Linux features: direct kernel boot installers, answer discs, removable
    // CD-ROM data disc, stick, and vTPM 2.0 all route to GuesthouseVmm in Auto and explicit native
    // modes. Installer ISOs without installer_boot require UEFI CD-ROM boot and stay on QEMU in
    // Auto (explicit native still works with custom AHCI-enabled EDK2).
    use crate::launch::InstallerBoot;
    for promoted_launch in [
        offline_linux,
        virtio_rw_extra,
        ro_extra,
        nvme_extra,
        ro_nvme_extra,
        Launch { answer_disc: Some("/vm/answers.iso".into()), ..base_linux.clone() },
        Launch {
            installer: Some("/iso/ubuntu.iso".into()),
            answer_disc: Some("/vm/answers.iso".into()),
            installer_boot: Some(InstallerBoot {
                kernel: "/vm/installer-boot/vmlinuz".into(),
                initrd: "/vm/installer-boot/initrd".into(),
                command_line: "autoinstall".into(),
            }),
            ..base_linux.clone()
        },
        Launch { disc: Some("/iso/data.iso".into()), ..base_linux.clone() },
        Launch { stick: Some("/vm/stick.img".into()), ..base_linux.clone() },
        Launch { tpm_socket: Some("/run/fed/swtpm.sock".into()), ..base_linux.clone() },
    ] {
        let promoted_ctx = VmmRoutingContext::from_launch(&promoted_launch, true, false);
        assert_eq!(
            resolve_vmm_decision_with_env(VmmPreference::Auto, None, &promoted_ctx),
            Ok(VmmKind::GuesthouseVmm),
            "expected auto GuesthouseVmm for {promoted_ctx:?}"
        );
        assert_eq!(
            resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &promoted_ctx),
            Ok(VmmKind::GuesthouseVmm)
        );
    }

    for uefi_iso_launch in [
        Launch { installer: Some("/iso/fed.iso".into()), ..base_linux.clone() },
        Launch { manual_linux: true, installer: Some("/iso/alpine.iso".into()), ..base_linux.clone() },
    ] {
        let iso_ctx = VmmRoutingContext::from_launch(&uefi_iso_launch, true, false);
        assert!(iso_ctx.needs_uefi_cdrom_boot);
        // xHCI USB 3.0 BOT CD-ROM enables native UEFI ISO boot without QEMU.
        assert_eq!(
            resolve_vmm_decision_with_env(VmmPreference::Auto, None, &iso_ctx),
            Ok(VmmKind::GuesthouseVmm)
        );
        assert_eq!(iso_ctx.auto_fallback_reason(), None);
        let confined = VmmRoutingContext { require_confinement: true, ..iso_ctx };
        assert_eq!(
            resolve_vmm_decision_with_env(VmmPreference::Auto, None, &confined),
            Ok(VmmKind::GuesthouseVmm)
        );
    }

    // USB host passthrough routes to native guesthouse-vmm; missing native binary errors cleanly.
    let usb_ctx = VmmRoutingContext::from_launch(&base_linux, true, true);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &usb_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
    let missing_ctx = VmmRoutingContext::from_launch(&base_linux, false, false);
    assert!(resolve_vmm_decision_with_env(VmmPreference::Auto, None, &missing_ctx).is_err());
}

#[test]
fn from_machine_launch_routes_fedora_daily_driver_with_remote_view_mcp_offline_ro_nvme_to_native() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let fed_dir = machines.join("fedora");
    fs::create_dir_all(&fed_dir).unwrap();
    fs::write(
        fed_dir.join(crate::store::MACHINE_FILE),
        serde_json::json!({
            "name": "Fedora",
            "kind": "linux",
            "cores": 4,
            "memory_mb": 4096,
            "disk": "disk.img",
            "firmware_code": "code.fd",
            "firmware_vars": "vars.fd",
            "allow_remote_view": true,
            "allow_mcp": true,
            "shared_folder": "/Users/alex/Work",
            "shared_folder_virtiofs": true,
            "network": { "mode": "none" },
            "extra_disks": [
                { "path": "ro-blk.img", "read_only": true, "controller": "virtio-blk" },
                { "path": "rw-nvme.img", "read_only": false, "controller": "nvme" },
                { "path": "ro-nvme.img", "read_only": true, "controller": "nvme" }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let mut machine = crate::store::find(&machines, "fedora").unwrap();
    let launch = machine.launch.clone().expect("launch built from machine.json");
    let ctx = VmmRoutingContext::from_machine_launch(&machine, &launch, true, false);

    assert!(ctx.is_linux);
    assert!(ctx.has_remote_view);
    assert!(ctx.has_mcp_control);
    assert!(ctx.is_offline_net);
    assert!(ctx.has_readonly_extra_disk);
    assert!(ctx.has_nvme_extra_disk);
    assert!(!ctx.has_legacy_9p_share);
    assert!(ctx.is_auto_eligible());
    assert_eq!(ctx.auto_fallback_reason(), None);
    assert_eq!(ctx.native_blocker(), None);
    assert_eq!(resolve_vmm_decision_with_env(VmmPreference::Auto, None, &ctx), Ok(VmmKind::GuesthouseVmm));

    // Legacy 9p shared folder setting auto-promotes to VirtIO-FS and routes to native.
    machine.shared_folder_virtiofs = false;
    let legacy_ctx = VmmRoutingContext::from_machine_launch(&machine, &launch, true, false);
    assert!(legacy_ctx.has_legacy_9p_share);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &legacy_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::GuesthouseVmm, None, &legacy_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
}

#[test]
fn from_machine_launch_promotes_kosm_bus_ready_windows_and_gates_legacy_windows_safely() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let win_dir = machines.join("win11");
    fs::create_dir_all(&win_dir).unwrap();
    fs::write(
        win_dir.join(crate::store::MACHINE_FILE),
        serde_json::json!({
            "name": "Windows 11",
            "kind": "windows",
            "cores": 4,
            "memory_mb": 8192,
            "disk": "disk.img",
            "firmware_code": "code.fd",
            "firmware_vars": "vars.fd",
            "tpm": true,
            "allow_remote_view": true,
            "allow_mcp": true,
            "disc": "/tmp/tools.iso",
            "stick": "stick.img"
        })
        .to_string(),
    )
    .unwrap();

    // 1. Legacy Windows VM (no marker, no driver-version.txt) still resolves to native guesthouse-vmm.
    let machine = crate::store::find(&machines, "win11").unwrap();
    let launch = machine.launch.clone().unwrap();
    let legacy = VmmRoutingContext::from_machine_launch(&machine, &launch, true, false);
    assert!(legacy.is_windows && legacy.has_tpm && legacy.has_cdrom_disc);
    assert!(!legacy.windows_kosm_bus_ready);
    assert_eq!(resolve_vmm_decision_with_env(VmmPreference::Auto, None, &legacy), Ok(VmmKind::GuesthouseVmm));

    // 2. Older Windows driver version (0.3.243) still leaves marker unset while routing natively.
    crate::driver_version::record_reported(&win_dir, "0.3.243").unwrap();
    let old_drv = VmmRoutingContext::from_machine_launch(&machine, &launch, true, false);
    assert!(!old_drv.windows_kosm_bus_ready);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &old_drv),
        Ok(VmmKind::GuesthouseVmm)
    );

    // 3. Windows driver version >= MIN_WINDOWS_KOSM_BUS_DRIVER marks kosm-bus-ready.
    crate::driver_version::record_reported(&win_dir, VmmRoutingContext::MIN_WINDOWS_KOSM_BUS_DRIVER).unwrap();
    let new_drv = VmmRoutingContext::from_machine_launch(&machine, &launch, true, false);
    assert!(new_drv.windows_kosm_bus_ready);
    assert_eq!(new_drv.auto_fallback_reason(), None);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &new_drv),
        Ok(VmmKind::GuesthouseVmm)
    );

    // 4. Explicit kosm-bus-ready marker remains sticky even if driver-version.txt is older.
    crate::driver_version::record_reported(&win_dir, "0.3.243").unwrap();
    fs::write(win_dir.join(VmmRoutingContext::WINDOWS_KOSM_BUS_MARKER), "").unwrap();
    let marked = VmmRoutingContext::from_machine_launch(&machine, &launch, true, false);
    assert!(marked.windows_kosm_bus_ready);
    assert_eq!(resolve_vmm_decision_with_env(VmmPreference::Auto, None, &marked), Ok(VmmKind::GuesthouseVmm));

    // 5. Manual interactive Windows ISO leaves windows_kosm_bus_ready false while routing natively.
    let mut manual_iso = launch.clone();
    manual_iso.installer = Some("/tmp/win11.iso".into());
    manual_iso.answer_disc = None;
    let manual_ctx = VmmRoutingContext::from_machine_launch(&machine, &manual_iso, true, false);
    assert!(!manual_ctx.windows_kosm_bus_ready);
    assert_eq!(
        resolve_vmm_decision_with_env(VmmPreference::Auto, None, &manual_ctx),
        Ok(VmmKind::GuesthouseVmm)
    );
}

#[test]
fn find_native_vmm_binary_prefers_env_then_qemu_sibling_then_bundle() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let env_dir = dir.path().join("env");
    let qemu_dir = dir.path().join("qemu");
    let bundle_macos = dir.path().join("Guesthouse.app/Contents/MacOS");
    let bundle_helpers = dir.path().join("Guesthouse.app/Contents/Helpers");
    for d in [&env_dir, &qemu_dir, &bundle_macos, &bundle_helpers] {
        fs::create_dir_all(d).unwrap();
    }
    let make_exec = |p: &Path| {
        fs::write(p, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let env_bin = env_dir.join("custom-vmm");
    let qemu_bin = qemu_dir.join("qemu-system-aarch64");
    let sibling_vmm = qemu_dir.join("guesthouse-vmm");
    let agent_exe = bundle_macos.join("guesthouse-agent");
    let bundled_vmm = bundle_helpers.join("guesthouse-vmm");
    make_exec(&qemu_bin);
    make_exec(&agent_exe);

    // Missing everywhere -> None (Auto cleanly falls back to QEMU).
    assert_eq!(find_native_vmm_binary_in(None, Some(&qemu_bin), Some(&agent_exe), false), None);

    // Non-executable placeholder is ignored so Auto falls back to QEMU instead of EACCES.
    fs::write(&bundled_vmm, b"not-executable").unwrap();
    fs::set_permissions(&bundled_vmm, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(find_native_vmm_binary_in(None, Some(&qemu_bin), Some(&agent_exe), false), None);
    assert!(!NativeBackend::is_available(Some(&bundled_vmm)));

    // App bundle helper discovered via Contents/MacOS/guesthouse-agent once executable.
    make_exec(&bundled_vmm);
    assert!(NativeBackend::is_available(Some(&bundled_vmm)));
    assert_eq!(
        find_native_vmm_binary_in(None, Some(&qemu_bin), Some(&agent_exe), false),
        Some(bundled_vmm.clone())
    );

    // Sibling next to qemu-system-aarch64 takes precedence over bundle.
    make_exec(&sibling_vmm);
    assert_eq!(
        find_native_vmm_binary_in(None, Some(&qemu_bin), Some(&agent_exe), false),
        Some(sibling_vmm.clone())
    );

    // Explicit GUESTHOUSE_VMM_BIN overrides everything.
    make_exec(&env_bin);
    assert_eq!(
        find_native_vmm_binary_in(Some(&env_bin), Some(&qemu_bin), Some(&agent_exe), false),
        Some(env_bin)
    );

    // Symlinks to executable files must be rejected in discovery (matching tools.rs).
    let sym_dir = dir.path().join("sym");
    fs::create_dir_all(&sym_dir).unwrap();
    let sym_vmm = sym_dir.join("guesthouse-vmm");
    let sym_fsd = sym_dir.join("guesthouse-fsd");
    let real_vmm = dir.path().join("real-vmm");
    let real_fsd = dir.path().join("real-fsd");
    make_exec(&real_vmm);
    make_exec(&real_fsd);
    std::os::unix::fs::symlink(&real_vmm, &sym_vmm).unwrap();
    std::os::unix::fs::symlink(&real_fsd, &sym_fsd).unwrap();
    assert!(!NativeBackend::is_available(Some(&sym_vmm)));
    assert_eq!(find_native_vmm_binary_in(Some(&sym_vmm), None, None, false), None);
    let sym_qemu = sym_dir.join("qemu-system-aarch64");
    make_exec(&sym_qemu);
    assert_eq!(find_native_vmm_binary_in(None, Some(&sym_qemu), None, false), None);
    assert_eq!(find_fsd_binary(&sym_qemu, None), None);
}

#[test]
fn live_pid_recognizes_vmm_pid_with_responsive_vmm_sock_and_rejects_stale_vmm_pid() {
    use std::io::{BufRead, BufReader, Write};
    use std::thread;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run = dir.path();

    // Stale vmm.pid without a live vmm.sock is NOT treated as running.
    fs::write(run.join(NATIVE_PID_FILE), format!("{}\n", std::process::id())).unwrap();
    assert_eq!(live_pid(run), None);

    // Bind a responsive vmm.sock alongside vmm.pid -> detected as alive.
    let listener = UnixListener::bind(run.join(NATIVE_CONTROL_SOCKET)).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
        writeln!(stream, r#"{{"ok":true,"running":true}}"#).unwrap();
    });
    let found = live_pid(run).expect("live native VM should be detected");
    assert_eq!(found.pid, std::process::id() as i32);
    server.join().unwrap();
}

#[test]
fn detect_kind_and_kind_for_socket_always_select_native() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run = dir.path();
    assert_eq!(detect_kind(run), VmmKind::GuesthouseVmm);
    assert_eq!(control_socket_for_run_dir(run), run.join("vmm.sock"));
    fs::write(run.join(BACKEND_MARKER_FILE), "qemu\n").unwrap();
    assert_eq!(detect_kind(run), VmmKind::GuesthouseVmm);
    assert_eq!(kind_for_socket(Path::new("/tmp/run/vmm.sock")), VmmKind::GuesthouseVmm);
    assert_eq!(kind_for_socket(Path::new("/tmp/run/custom.sock")), VmmKind::GuesthouseVmm);
}

#[test]
fn windows_promotion_ratchet_is_monotonic_and_atomic_0600() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let win_dir = machines.join("win-ratchet");
    fs::create_dir_all(&win_dir).unwrap();
    fs::write(
        win_dir.join(crate::store::MACHINE_FILE),
        serde_json::json!({
            "name": "Windows Ratchet",
            "kind": "windows",
            "cores": 4,
            "memory_mb": 4096,
            "disk": "disk.img",
            "firmware_code": "code.fd",
            "firmware_vars": "vars.fd"
        })
        .to_string(),
    )
    .unwrap();
    let machine = crate::store::find(&machines, "win-ratchet").unwrap();
    let launch = machine.launch.clone().unwrap();
    let marker = win_dir.join(VmmRoutingContext::WINDOWS_KOSM_BUS_MARKER);

    // Reporting 0.4.0 writes kosm-bus-ready atomically with 0600 permissions.
    crate::driver_version::record_reported(&win_dir, "0.4.0").unwrap();
    let meta = fs::symlink_metadata(&marker).unwrap();
    assert!(meta.file_type().is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert!(VmmRoutingContext::windows_kosm_bus_installed(&win_dir));

    // Subsequent lower report ("0.3.1") must NOT remove kosm-bus-ready or downgrade Auto to QEMU.
    crate::driver_version::record_reported(&win_dir, "0.3.1").unwrap();
    assert!(VmmRoutingContext::windows_kosm_bus_installed(&win_dir));
    let ctx = VmmRoutingContext::from_machine_launch(&machine, &launch, true, false);
    assert!(ctx.windows_kosm_bus_ready);
    assert_eq!(ctx.resolve(VmmPreference::Auto, None), Ok(VmmKind::GuesthouseVmm));

    // Symlink at kosm-bus-ready is ignored by detection and atomically replaced without following.
    let sym_dir = dir.path().join("sym-win");
    let target = dir.path().join("outside-target");
    fs::create_dir_all(&sym_dir).unwrap();
    fs::write(&target, b"untouched").unwrap();
    let sym_marker = sym_dir.join(VmmRoutingContext::WINDOWS_KOSM_BUS_MARKER);
    std::os::unix::fs::symlink(&target, &sym_marker).unwrap();
    assert!(!VmmRoutingContext::windows_kosm_bus_installed(&sym_dir));
    VmmRoutingContext::mark_windows_kosm_bus_ready(&sym_dir).unwrap();
    let replaced = fs::symlink_metadata(&sym_marker).unwrap();
    assert!(replaced.file_type().is_file());
    assert_eq!(replaced.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&target).unwrap(), b"untouched");
}

#[test]
fn require_confinement_forbids_all_qemu_fallbacks_and_explicit_qemu() {
    let linux_confined = VmmRoutingContext {
        native_available: true,
        is_linux: true,
        require_confinement: true,
        ..Default::default()
    };
    let win_confined_no_drv = VmmRoutingContext {
        native_available: true,
        is_windows: true,
        windows_kosm_bus_ready: false,
        require_confinement: true,
        ..Default::default()
    };
    let win_confined_ready = VmmRoutingContext { windows_kosm_bus_ready: true, ..win_confined_no_drv };

    // Eligible confined machines (including bridged net & legacy 9p) resolve to GuesthouseVmm cleanly.
    assert_eq!(linux_confined.resolve(VmmPreference::Auto, None), Ok(VmmKind::GuesthouseVmm));
    assert_eq!(win_confined_ready.resolve(VmmPreference::Auto, None), Ok(VmmKind::GuesthouseVmm));
    assert_eq!(win_confined_no_drv.resolve(VmmPreference::GuesthouseVmm, None), Ok(VmmKind::GuesthouseVmm));
    assert_eq!(
        VmmRoutingContext { is_bridged_net: true, ..linux_confined }.resolve(VmmPreference::Auto, None),
        Ok(VmmKind::GuesthouseVmm)
    );
    assert_eq!(
        VmmRoutingContext { is_bridged_net: true, ..linux_confined }
            .resolve(VmmPreference::GuesthouseVmm, None),
        Ok(VmmKind::GuesthouseVmm)
    );
    assert_eq!(
        VmmRoutingContext { has_legacy_9p_share: true, ..linux_confined }.resolve(VmmPreference::Auto, None),
        Ok(VmmKind::GuesthouseVmm)
    );

    // Every blocked native launch errors with the confinement message.
    let prefix = "This machine requires hypervisor confinement (require_confinement=true) and cannot start: ";
    for (pref, env_ovr, ctx, reason_hint) in [
        (VmmPreference::Auto, None, VmmRoutingContext { has_legacy_pvg: true, ..linux_confined }, "PVG"),
        (
            VmmPreference::Auto,
            None,
            VmmRoutingContext { native_available: false, ..linux_confined },
            "not available",
        ),
        (
            VmmPreference::Auto,
            None,
            VmmRoutingContext { is_unsupported_arch: true, ..linux_confined },
            "arm64",
        ),
    ] {
        let err = resolve_vmm_decision_with_env(pref, env_ovr, &ctx)
            .expect_err("require_confinement=true must fail when native backend is blocked");
        assert!(err.starts_with(prefix), "missing confinement prefix in '{err}'");
        assert!(
            err.to_ascii_lowercase().contains(&reason_hint.to_ascii_lowercase()),
            "expected '{reason_hint}' in '{err}'"
        );
    }

    // Store backward compatibility: absent require_confinement defaults to false; true wires through.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let vm = machines.join("win-c");
    fs::create_dir_all(&vm).unwrap();
    fs::write(
        vm.join(crate::store::MACHINE_FILE),
        serde_json::json!({
            "name": "Confined Win",
            "kind": "windows",
            "cores": 4,
            "memory_mb": 4096,
            "disk": "disk.img",
            "firmware_code": "code.fd",
            "firmware_vars": "vars.fd"
        })
        .to_string(),
    )
    .unwrap();
    let m = crate::store::find(&machines, "win-c").unwrap();
    assert!(!m.require_confinement);
    crate::store::set_require_confinement(&machines, "win-c", true).unwrap();
    let m2 = crate::store::find(&machines, "win-c").unwrap();
    assert!(m2.require_confinement);
    let ctx = VmmRoutingContext::from_machine_launch(&m2, m2.launch.as_ref().unwrap(), true, false);
    assert!(ctx.require_confinement);
    assert_eq!(ctx.resolve(VmmPreference::Auto, None), Ok(VmmKind::GuesthouseVmm));
    assert!(VmmRoutingContext { native_available: false, ..ctx }.resolve(VmmPreference::Auto, None).is_err());
}
