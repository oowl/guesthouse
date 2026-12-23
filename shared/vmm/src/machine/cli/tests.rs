// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::path::{Path, PathBuf};

use super::*;
use crate::machine::resolve_smm_enabled;

#[test]
fn smm_mode_cli_parsing_and_resolve_smm_enabled_matrix() {
    assert_eq!(SmmMode::default(), SmmMode::Auto);
    assert_eq!(SmmMode::parse("auto"), Ok(SmmMode::Auto));
    assert_eq!(SmmMode::parse(" AUTO "), Ok(SmmMode::Auto));
    for tok in ["on", "ON", "1", "true", "True"] {
        assert_eq!(SmmMode::parse(tok), Ok(SmmMode::On), "token '{tok}'");
    }
    for tok in ["off", "OFF", "0", "false", "False"] {
        assert_eq!(SmmMode::parse(tok), Ok(SmmMode::Off), "token '{tok}'");
    }
    for bad in ["", "yes", "no", "2", "strict"] {
        assert!(SmmMode::parse(bad).is_err(), "invalid token '{bad}' must fail");
    }

    let CliParseOutcome::Run(default_cfg) =
        MachineConfig::parse_args(["--code", "/fw/OVMF_CODE.fd", "--vars", "/vm/OVMF_VARS.fd"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(default_cfg.smm, SmmMode::Auto);

    let CliParseOutcome::Run(on_cfg) = MachineConfig::parse_args([
        "--code",
        "/fw/OVMF_CODE.secboot.fd",
        "--vars",
        "/vm/OVMF_VARS.secboot.fd",
        "--smm",
        "on",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(on_cfg.smm, SmmMode::On);

    let CliParseOutcome::Run(off_cfg) = MachineConfig::parse_args([
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
        "--smm",
        "off",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(off_cfg.smm, SmmMode::Off);
    assert!(
        MachineConfig::parse_args(["--code", "/fw/code.fd", "--vars", "/vm/vars.fd", "--smm", "bogus"])
            .is_err()
    );

    // Off always resolves to Ok(false).
    for host_smm in [false, true] {
        assert_eq!(resolve_smm_enabled(&off_cfg, host_smm), Ok(false));
        let mut off_kernel = (*off_cfg).clone();
        off_kernel.kernel = Some(PathBuf::from("/boot/vmlinuz"));
        assert_eq!(resolve_smm_enabled(&off_kernel, host_smm), Ok(false));
    }

    // On fails on direct --kernel boot OR missing host KVM SMM capability.
    assert_eq!(resolve_smm_enabled(&on_cfg, true), Ok(true));
    let no_cap_err = resolve_smm_enabled(&on_cfg, false).unwrap_err();
    assert!(no_cap_err.contains("KVM_CAP_X86_SMM"), "unexpected err: {no_cap_err}");

    let mut on_kernel = (*on_cfg).clone();
    on_kernel.kernel = Some(PathBuf::from("/boot/vmlinuz"));
    let kernel_err = resolve_smm_enabled(&on_kernel, true).unwrap_err();
    assert!(kernel_err.contains("OVMF"), "unexpected err: {kernel_err}");
    assert!(resolve_smm_enabled(&on_kernel, false).is_err());

    // Auto: Windows + OVMF (with or without --vars), Linux + OVMF + --vars -> true iff host_supports_smm.
    let win_ovmf_no_vars = MachineConfig {
        guest: GuestOs::Windows,
        code_path: PathBuf::from("/fw/OVMF_CODE.secboot.fd"),
        smm: SmmMode::Auto,
        ..MachineConfig::default()
    };
    assert_eq!(resolve_smm_enabled(&win_ovmf_no_vars, true), Ok(true));
    assert_eq!(resolve_smm_enabled(&win_ovmf_no_vars, false), Ok(false));
    assert_eq!(resolve_smm_enabled(&default_cfg, true), Ok(true));
    assert_eq!(resolve_smm_enabled(&default_cfg, false), Ok(false));

    let linux_ovmf_no_vars = MachineConfig {
        guest: GuestOs::Linux,
        code_path: PathBuf::from("/fw/OVMF_CODE.fd"),
        smm: SmmMode::Auto,
        ..MachineConfig::default()
    };
    assert_eq!(resolve_smm_enabled(&linux_ovmf_no_vars, true), Ok(false));
    assert_eq!(resolve_smm_enabled(&linux_ovmf_no_vars, false), Ok(false));

    let win_direct_kernel = MachineConfig {
        guest: GuestOs::Windows,
        kernel: Some(PathBuf::from("/boot/vmlinuz")),
        vars_path: PathBuf::from("/vm/OVMF_VARS.fd"),
        smm: SmmMode::Auto,
        ..MachineConfig::default()
    };
    assert_eq!(resolve_smm_enabled(&win_direct_kernel, true), Ok(false));
}

#[test]
fn windows11_x64_defaults_and_usb_helper_strict_sandbox_eligibility() {
    let CliParseOutcome::Run(win_cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--run-dir",
        "/tmp/win11-run",
        "--code",
        "/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd",
        "--vars",
        "/tmp/win11-run/OVMF_VARS.secboot.fd",
        "--disk",
        "/tmp/win11-run/win11.raw",
        "--tpm-builtin",
        "1",
        "--kosm-bus",
        "input+stream+fs+net+audio",
        "--fs-supervisor-sock",
        "/tmp/win11-run/fsd-sup.sock",
        "--audio-helper-sock",
        "/tmp/win11-run/audio-sup.sock",
        "--net-helper-sock",
        "/tmp/win11-run/net-sup.sock",
        "--usb-helper-sock",
        "/tmp/win11-run/usb-sup.sock",
        "--require-sandbox",
        "1",
    ])
    .unwrap() else {
        panic!("expected Run");
    };

    assert_eq!(win_cfg.guest, GuestOs::Windows);
    assert!(win_cfg.acpi);
    assert!(win_cfg.smbios);
    assert!(win_cfg.tpm_enabled());
    assert!(win_cfg.xhci_active());
    assert_eq!(win_cfg.disk_controller, DiskController::Nvme);
    assert_eq!(win_cfg.pvg_slot, 0x06);
    assert_eq!(win_cfg.smm, SmmMode::Auto);
    assert_eq!(resolve_smm_enabled(&win_cfg, true), Ok(true));
    assert_eq!(win_cfg.usb_helper_sock.as_deref(), Some(Path::new("/tmp/win11-run/usb-sup.sock")));

    // `--guest windows` enables xHCI 1.1 by default; `--xhci 0` overrides it.
    let CliParseOutcome::Run(win_minimal) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--code",
        "/fw/OVMF_CODE.secboot.fd",
        "--vars",
        "/vm/OVMF_VARS.secboot.fd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(win_minimal.xhci_active());

    let CliParseOutcome::Run(win_no_xhci) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--xhci",
        "0",
        "--code",
        "/fw/OVMF_CODE.secboot.fd",
        "--vars",
        "/vm/OVMF_VARS.secboot.fd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(!win_no_xhci.xhci_active());

    assert!(
        MachineConfig::parse_args([
            "--code",
            "/fw/OVMF_CODE.fd",
            "--vars",
            "/vm/OVMF_VARS.fd",
            "--usb-helper-sock",
            "",
        ])
        .is_err()
    );

    let helpers = crate::sandbox::HelperIsolation {
        has_fs_supervisor: win_cfg.fs_supervisor_sock.is_some(),
        has_audio_helper: win_cfg.audio_helper_sock.is_some(),
        has_net_helper: win_cfg.net_helper_sock.is_some(),
    };
    assert_eq!(crate::sandbox::check_strict_eligibility_with_helpers(&win_cfg, helpers), Ok(()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_host_drive_is_handed_by_descriptor_and_never_beside_a_path_or_without_a_serial() {
    use crate::machine::{HandedDrive, HandedDriveKind};
    let parse = |specs: &[&str]| {
        let mut args = vec!["--code", "/fw/code.fd", "--vars", "/vm/vars.fd", "--disk", "/vm/disk.raw"];
        for spec in specs {
            args.extend(["--disk-spec", spec]);
        }
        match MachineConfig::parse_args(args) {
            Ok(CliParseOutcome::Run(cfg)) => Ok(cfg),
            Ok(_) => panic!("expected Run"),
            Err(error) => Err(error),
        }
    };
    let whole = r#"{"fd":40,"kind":"block","controller":"nvme","serial":"gh-a"}"#;
    let parts = r#"{"fd":41,"kind":"nbd","serial":"gh-b"}"#;
    let cfg = parse(&[whole, parts]).unwrap();
    assert_eq!(cfg.disks[1].handed, Some(HandedDrive { fd: 40, kind: HandedDriveKind::Block }));
    assert_eq!(cfg.disks[1].controller, Some(DiskController::Nvme));
    assert_eq!(cfg.disks[2].handed, Some(HandedDrive { fd: 41, kind: HandedDriveKind::Nbd }));
    assert!(cfg.has_whole_host_drive());
    assert!(!parse(&[parts]).unwrap().has_whole_host_drive());
    assert!(!parse(&[]).unwrap().has_whole_host_drive());

    for (bad, why) in [
        (r#"{"fd":40,"serial":"a"}"#, "'fd' needs a 'kind'"),
        (r#"{"fd":40,"kind":"file","serial":"a"}"#, "'fd' needs a 'kind'"),
        (r#"{"path":"/x.raw","kind":"block","serial":"a"}"#, "'fd' needs a 'kind'"),
        (r#"{"path":"/x.raw","fd":40,"kind":"block","serial":"a"}"#, "both a path and an fd"),
        (r#"{"fd":40,"kind":"block"}"#, "needs a serial"),
        (r#"{"fd":40,"kind":"block","serial":"a","read_only":true}"#, "never read-only"),
        (r#"{"fd":2,"kind":"block","serial":"a"}"#, "must be >= 3"),
        (r#"{"serial":"a"}"#, "'path' must not be empty"),
    ] {
        let error = parse(&[bad]).unwrap_err();
        assert!(error.contains(why), "{bad}: {error}");
    }
    assert!(parse(&[whole, whole]).unwrap_err().contains("same file descriptor"));
}

#[test]
fn hyperv_vmbus_gpupv_and_ram_fd_cli_parsing_and_validation() {
    use crate::machine::{DEFAULT_VMBUS_MMIO_BASE, DEFAULT_VMBUS_MMIO_SIZE, HypervMode};

    // 1. CLI_USAGE documents every one of these flags.
    for flag in [
        "--hyperv",
        "--ram-fd",
        "--gpupv-iomem-fd",
        "--gpupv-global-sock",
        "--gpupv-vgpu-sock",
        "--gpupv-render-vendor",
        "--gpupv-render-device",
        "--gpupv-render-luid",
        "--gpupv-render-version",
        "--gpupv-render-hostcaps",
        "--gpupv-vgpu-guid",
        "--vmbus-mmio-base",
        "--vmbus-mmio-size",
    ] {
        assert!(CLI_USAGE.contains(flag), "CLI_USAGE missing {flag}");
    }

    // 2. HypervMode parsing and Auto defaults for Linux vs Windows.
    assert_eq!(HypervMode::default(), HypervMode::Auto);
    assert_eq!(HypervMode::parse("auto"), Ok(HypervMode::Auto));
    for tok in ["on", "ON", "1", "true", "yes"] {
        assert_eq!(HypervMode::parse(tok), Ok(HypervMode::On));
    }
    for tok in ["off", "OFF", "0", "false", "no"] {
        assert_eq!(HypervMode::parse(tok), Ok(HypervMode::Off));
    }
    assert!(HypervMode::parse("maybe").is_err());

    let CliParseOutcome::Run(linux_default) =
        MachineConfig::parse_args(["--code", "/fw/OVMF_CODE.fd", "--vars", "/vm/OVMF_VARS.fd"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(linux_default.hyperv, HypervMode::Auto);
    assert!(!linux_default.hyperv_enabled());
    assert!(!linux_default.gpupv_enabled());
    assert_eq!(linux_default.vmbus_mmio_base, DEFAULT_VMBUS_MMIO_BASE);
    assert_eq!(linux_default.vmbus_mmio_size, DEFAULT_VMBUS_MMIO_SIZE);
    assert!(!linux_default.vmbus_mmio_base_explicit);

    // Bare `--hyperv` enables Hyper-V on Linux (including when followed by another flag).
    let CliParseOutcome::Run(linux_bare_hv) = MachineConfig::parse_args([
        "--hyperv",
        "--guest",
        "linux",
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(linux_bare_hv.hyperv, HypervMode::On);
    assert!(linux_bare_hv.hyperv_enabled());

    // `--guest windows` automatically enables Hyper-V; `--hyperv off` overrides it.
    let CliParseOutcome::Run(win_auto) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(win_auto.hyperv_enabled());

    let CliParseOutcome::Run(win_hv_off) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--hyperv",
        "off",
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(!win_hv_off.hyperv_enabled());

    // 3. Full GPU-PV + sealed FD handover + hex/dec render overrides + custom VMBus window.
    let guid = "7a1e2f30-4c55-4d6e-9f10-0123456789ab";
    let CliParseOutcome::Run(full_gpupv) = MachineConfig::parse_args([
        "--guest",
        "linux",
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
        "--kvm-fd",
        "11",
        "--ram-fd",
        "13",
        "--gpupv-iomem-fd",
        "12",
        "--gpupv-global-sock",
        "/run/gh/global.sock",
        "--gpupv-vgpu-sock",
        "/run/gh/vgpu.sock",
        "--gpupv-render-vendor",
        "0x10de",
        "--gpupv-render-device",
        "9860",
        "--gpupv-render-luid",
        "0x0000000200001234",
        "--gpupv-render-version",
        "44",
        "--gpupv-render-hostcaps",
        "0x3",
        "--gpupv-vgpu-guid",
        guid,
        "--vmbus-mmio-base",
        "0x20000000000",
        "--vmbus-mmio-size",
        "0x1000000000",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(full_gpupv.hyperv_enabled(), "GPU-PV options must auto-enable Hyper-V on Linux");
    assert!(full_gpupv.gpupv_enabled());
    assert_eq!(full_gpupv.kvm_fd, Some(11));
    assert_eq!(full_gpupv.gpupv_iomem_fd, Some(12));
    assert_eq!(full_gpupv.ram_fd, Some(13));
    assert_eq!(full_gpupv.gpupv_global_sock.as_deref(), Some(Path::new("/run/gh/global.sock")));
    assert_eq!(full_gpupv.gpupv_vgpu_sock.as_deref(), Some(Path::new("/run/gh/vgpu.sock")));
    assert_eq!(full_gpupv.gpupv_render_vendor, Some(0x10de));
    assert_eq!(full_gpupv.gpupv_render_device, Some(9860));
    assert_eq!(full_gpupv.gpupv_render_luid, Some(0x0000_0002_0000_1234));
    assert_eq!(full_gpupv.gpupv_render_version, Some(44));
    assert_eq!(full_gpupv.gpupv_render_hostcaps, Some(0x3));
    assert_eq!(full_gpupv.gpupv_vgpu_guid.as_deref(), Some(guid));
    assert_eq!(full_gpupv.vmbus_mmio_base, 0x200_0000_0000);
    assert_eq!(full_gpupv.vmbus_mmio_size, 0x10_0000_0000);
    assert!(full_gpupv.vmbus_mmio_base_explicit);

    // 4. Negative validation matrix: partial GPU-PV sockets, empty paths, --hyperv off conflict,
    //    invalid GUID, invalid vendor ID, bad/duplicate inherited FDs, unaligned/zero/overflowing VMBus window.
    let base = ["--code", "/fw/OVMF_CODE.fd", "--vars", "/vm/OVMF_VARS.fd"];
    let expect_err = |extra: &[&str], needle: &str| {
        let mut args = base.to_vec();
        args.extend_from_slice(extra);
        let err = MachineConfig::parse_args(args).expect_err(&format!("expected CLI error for {extra:?}"));
        assert!(err.contains(needle), "for {extra:?}: expected '{needle}' in '{err}'");
    };

    // Partial & empty GPU-PV sockets.
    expect_err(&["--gpupv-global-sock", "/tmp/g.sock"], "both be specified");
    expect_err(&["--gpupv-vgpu-sock", "/tmp/v.sock"], "both be specified");
    expect_err(&["--gpupv-global-sock", "", "--gpupv-vgpu-sock", "/tmp/v.sock"], "must not be empty");
    expect_err(&["--gpupv-global-sock", "/tmp/g.sock", "--gpupv-vgpu-sock", ""], "must not be empty");

    // GPU-PV conflicts with explicit `--hyperv off`.
    expect_err(
        &["--hyperv", "off", "--gpupv-global-sock", "/tmp/g.sock", "--gpupv-vgpu-sock", "/tmp/v.sock"],
        "--hyperv off",
    );
    expect_err(&["--hyperv", "off", "--gpupv-iomem-fd", "12"], "--hyperv off");
    expect_err(&["--hyperv", "off", "--gpupv-render-vendor", "0x1414"], "--hyperv off");

    // Invalid GUID and vendor ID.
    expect_err(&["--gpupv-vgpu-guid", "not-a-guid"], "--gpupv-vgpu-guid");
    expect_err(&["--gpupv-render-vendor", "0xffff"], "--gpupv-render-vendor");
    expect_err(&["--gpupv-render-vendor", "0"], "--gpupv-render-vendor");
    expect_err(&["--gpupv-render-vendor", "0x10000"], "invalid --gpupv-render-vendor");

    // Inherited FDs: must be >= 3 and mutually distinct.
    for flag in ["--kvm-fd", "--ram-fd", "--gpupv-iomem-fd"] {
        for bad_fd in ["-1", "0", "1", "2"] {
            expect_err(&[flag, bad_fd], "must be >= 3");
        }
    }
    expect_err(&["--kvm-fd", "10", "--ram-fd", "10"], "same file descriptor");
    expect_err(&["--kvm-fd", "10", "--gpupv-iomem-fd", "10"], "same file descriptor");
    expect_err(&["--ram-fd", "12", "--gpupv-iomem-fd", "12"], "same file descriptor");

    // VMBus MMIO window: non-zero, page-aligned, non-overflowing.
    expect_err(&["--vmbus-mmio-base", "0"], "--vmbus-mmio-base");
    expect_err(&["--vmbus-mmio-base", "0x1001"], "aligned");
    expect_err(&["--vmbus-mmio-size", "0"], "--vmbus-mmio-size");
    expect_err(&["--vmbus-mmio-size", "4095"], "aligned");
    expect_err(&["--vmbus-mmio-base", "0xfffffffffffff000", "--vmbus-mmio-size", "0x2000"], "overflows");
}

#[test]
fn nvfwd_virgl_and_fw_cfg_cli_parsing_and_validation() {
    use crate::machine::{
        DEFAULT_NVFWD_WIN_GB, DEFAULT_VIRGL_HEIGHT, DEFAULT_VIRGL_HOSTMEM_MB, DEFAULT_VIRGL_WIDTH,
    };

    // 1. CLI_USAGE documents every one of these flags.
    for flag in [
        "--nvfwd-sock",
        "--nvfwd-win-gb",
        "--virgl-sock",
        "--virgl-hostmem-mb",
        "--virgl-width",
        "--virgl-height",
        "--fw-cfg-file",
        "--fw-cfg-string",
    ] {
        assert!(CLI_USAGE.contains(flag), "CLI_USAGE missing {flag}");
    }

    // 2. Defaults when omitted.
    let CliParseOutcome::Run(default_cfg) =
        MachineConfig::parse_args(["--code", "/fw/OVMF_CODE.fd", "--vars", "/vm/OVMF_VARS.fd"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(default_cfg.nvfwd_sock, None);
    assert_eq!(default_cfg.nvfwd_win_gb, DEFAULT_NVFWD_WIN_GB);
    assert_eq!(default_cfg.nvfwd_win_bytes(), 64u64 << 30);
    assert_eq!(default_cfg.virgl_sock, None);
    assert_eq!(default_cfg.virgl_hostmem_mb, DEFAULT_VIRGL_HOSTMEM_MB);
    assert_eq!(default_cfg.virgl_hostmem_bytes(), 8192u64 << 20);
    assert_eq!(default_cfg.virgl_width, DEFAULT_VIRGL_WIDTH);
    assert_eq!(default_cfg.virgl_height, DEFAULT_VIRGL_HEIGHT);
    assert!(default_cfg.fw_cfg_files.is_empty());
    assert!(default_cfg.fw_cfg_strings.is_empty());

    // 3. Valid `--nvfwd-sock` + custom `--nvfwd-win-gb` + repeatable `--fw-cfg-file` & `--fw-cfg-string`.
    let CliParseOutcome::Run(nv_cfg) = MachineConfig::parse_args([
        "--guest",
        "linux",
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
        "--nvfwd-sock",
        "/run/gh/nvfwd.sock",
        "--nvfwd-win-gb",
        "128",
        "--fw-cfg-file",
        "opt/nvfwd/gpu-off-reason=/run/gh/gpu-off-reason",
        "--fw-cfg-string",
        "opt/guesthouse/tag=alpha=1",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(nv_cfg.nvfwd_sock.as_deref(), Some(Path::new("/run/gh/nvfwd.sock")));
    assert_eq!(nv_cfg.nvfwd_win_gb, 128);
    assert_eq!(nv_cfg.nvfwd_win_bytes(), 128u64 << 30);
    assert_eq!(
        nv_cfg.fw_cfg_files,
        vec![("opt/nvfwd/gpu-off-reason".to_string(), PathBuf::from("/run/gh/gpu-off-reason"))]
    );
    assert_eq!(nv_cfg.fw_cfg_strings, vec![("opt/guesthouse/tag".to_string(), "alpha=1".to_string())]);

    // 4. Valid `--virgl-sock` + custom hostmem/width/height + AMD/Intel fw_cfg strings.
    let CliParseOutcome::Run(vg_cfg) = MachineConfig::parse_args([
        "--guest",
        "linux",
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
        "--virgl-sock",
        "/run/gh/virgl.sock",
        "--virgl-hostmem-mb",
        "16384",
        "--virgl-width",
        "2560",
        "--virgl-height",
        "1440",
        "--fw-cfg-string",
        "opt/guesthouse/amd-mode=native",
        "--fw-cfg-string",
        "opt/guesthouse/gpu-maker=intel",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(vg_cfg.virgl_sock.as_deref(), Some(Path::new("/run/gh/virgl.sock")));
    assert_eq!(vg_cfg.virgl_hostmem_mb, 16_384);
    assert_eq!(vg_cfg.virgl_hostmem_bytes(), 16_384u64 << 20);
    assert_eq!(vg_cfg.virgl_width, 2560);
    assert_eq!(vg_cfg.virgl_height, 1440);
    assert_eq!(
        vg_cfg.fw_cfg_strings,
        vec![
            ("opt/guesthouse/amd-mode".to_string(), "native".to_string()),
            ("opt/guesthouse/gpu-maker".to_string(), "intel".to_string()),
        ]
    );

    // 5. Negative validation matrix.
    let base = ["--code", "/fw/OVMF_CODE.fd", "--vars", "/vm/OVMF_VARS.fd"];
    let expect_err = |extra: &[&str], needle: &str| {
        let mut args = base.to_vec();
        args.extend_from_slice(extra);
        let err = MachineConfig::parse_args(args).expect_err(&format!("expected CLI error for {extra:?}"));
        assert!(err.contains(needle), "for {extra:?}: expected '{needle}' in '{err}'");
    };

    // Mutual exclusions: nvfwd + virgl, and nvfwd/virgl + GPU-PV.
    expect_err(&["--nvfwd-sock", "/tmp/n.sock", "--virgl-sock", "/tmp/v.sock"], "simultaneously");
    expect_err(
        &[
            "--nvfwd-sock",
            "/tmp/n.sock",
            "--gpupv-global-sock",
            "/tmp/g.sock",
            "--gpupv-vgpu-sock",
            "/tmp/vg.sock",
        ],
        "GPU-PV",
    );
    expect_err(
        &[
            "--virgl-sock",
            "/tmp/v.sock",
            "--gpupv-global-sock",
            "/tmp/g.sock",
            "--gpupv-vgpu-sock",
            "/tmp/vg.sock",
        ],
        "GPU-PV",
    );
    expect_err(&["--nvfwd-sock", "/tmp/n.sock", "--gpupv-global-sock", "/tmp/g.sock"], "GPU-PV");

    // Empty socket paths.
    expect_err(&["--nvfwd-sock", ""], "--nvfwd-sock");
    expect_err(&["--virgl-sock", ""], "--virgl-sock");

    // Range & power-of-two bounds.
    for bad_gb in ["0", "3", "48", "512"] {
        expect_err(&["--nvfwd-win-gb", bad_gb], "--nvfwd-win-gb");
    }
    for bad_mb in ["0", "32", "100", "131072"] {
        expect_err(&["--virgl-hostmem-mb", bad_mb], "--virgl-hostmem-mb");
    }
    for bad_dim in ["0", "63", "16385"] {
        expect_err(&["--virgl-width", bad_dim], "--virgl-width");
        expect_err(&["--virgl-height", bad_dim], "--virgl-height");
    }

    // `--fw-cfg-file` and `--fw-cfg-string` validation (`opt/` prefix, `=`, non-empty path).
    expect_err(&["--fw-cfg-file", "no-equals"], "invalid --fw-cfg-file");
    expect_err(&["--fw-cfg-file", "etc/foo=/tmp/a"], "opt/");
    expect_err(&["--fw-cfg-file", "opt/=/tmp/a"], "opt/");
    expect_err(&["--fw-cfg-file", "opt/nvfwd/reason="], "must not be empty");
    expect_err(&["--fw-cfg-string", "no-equals"], "invalid --fw-cfg-string");
    expect_err(&["--fw-cfg-string", "etc/foo=bar"], "opt/");
    expect_err(&["--fw-cfg-string", "opt/=bar"], "opt/");
}
