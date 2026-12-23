// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Machines with a card.

use super::*;

#[test]
fn linux_nvidia_with_gpu_launch_plan_wires_nvfwd_worker_and_fails_closed_when_missing() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let card = ForwardedCard {
        pci: "0000:05:00.0".into(),
        minor: 1,
        render_node: Some("renderD129".into()),
        memory_mib: Some(32607),
    };
    let boot = UbuntuBoot::WithGpu {
        image: PathBuf::from("/images/driver.iso"),
        allow_list: PathBuf::from("/p/allow.txt"),
        sensor_daemon: PathBuf::from("/q/nvfwd-sensord"),
        card: card.clone(),
    };

    // 1. `Boot::Ubuntu(UbuntuBoot::WithGpu)` with card-budgeted VRAM (32607 MiB -> 28 GiB).
    let machine = Machine {
        kind: Kind::Linux,
        cores: 4,
        ram_gib: 8,
        sound: false,
        network_mode: Mode::None,
        ..Machine::new("ubuntu-nv", "Ubuntu NV", "/vm/ubuntu.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Ubuntu(boot.clone()), slots::first(), 0);
    let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    let run = &plan.run_folder;

    assert!(native.require_sandbox);
    assert_eq!(flag_value(&native.args, "--require-sandbox"), Some("1"));
    assert_eq!(flag_value(&native.args, "--smm"), Some("off"));
    assert_eq!(
        flag_value(&native.args, "--nvfwd-sock"),
        Some(run.join(NVFWD_WORKER_SOCKET).to_str().unwrap())
    );
    assert_eq!(flag_value(&native.args, "--nvfwd-win-gb"), Some("64"));
    assert_eq!(flag_value(&native.args, "--frame-sock"), Some(run.join(FRAME_SOCKET).to_str().unwrap()));
    assert_eq!(flag_value(&native.args, "--virgl-sock"), None);

    let disk_spec_raw = flag_value(&native.args, "--disk-spec").expect("nvdriver disk spec");
    let disk_spec: serde_json::Value = serde_json::from_str(disk_spec_raw).unwrap();
    assert_eq!(disk_spec["path"], "/images/driver.iso");
    assert_eq!(disk_spec["read_only"].as_bool(), Some(true));
    assert_eq!(disk_spec["controller"], "virtio-blk");
    assert_eq!(disk_spec["serial"], "nvdriver");

    let nvfwd = native.helpers.iter().find(|h| h.kind == NativeHelperKind::Nvfwd).expect("nvfwd helper");
    assert_eq!(nvfwd.kind.role(), "nvfwd");
    assert_eq!(nvfwd.program, bins.nvfwd_worker.clone().unwrap());
    assert_eq!(nvfwd.socket, run.join(NVFWD_WORKER_SOCKET));
    assert_eq!(nvfwd.log_file, run.join(NVFWD_WORKER_LOG));
    assert!(nvfwd.env.is_empty());
    assert_eq!(nvfwd.cache_dir, None);
    assert_eq!(flag_value(&nvfwd.args, "--sock"), Some(run.join(NVFWD_WORKER_SOCKET).to_str().unwrap()));
    assert_eq!(flag_value(&nvfwd.args, "--allow"), Some("/p/allow.txt"));
    assert_eq!(flag_value(&nvfwd.args, "--log"), Some(run.join(NVFWD_CALLS_LOG).to_str().unwrap()));
    assert_eq!(flag_value(&nvfwd.args, "--card"), Some("0000:05:00.0"));
    assert_eq!(flag_value(&nvfwd.args, "--card-minor"), Some("1"));
    assert_eq!(flag_value(&nvfwd.args, "--render-node"), Some("/dev/dri/renderD129"));
    assert_eq!(flag_value(&nvfwd.args, "--show"), Some(run.join(FRAMES_PREFIX).to_str().unwrap()));
    assert_eq!(flag_value(&nvfwd.args, "--sensord"), Some("/q/nvfwd-sensord"));
    assert_eq!(flag_value(&nvfwd.args, "--max-vram"), Some((28u64 << 30).to_string().as_str()));
    assert!(nvfwd.args.contains(&"--detached".to_owned()));
    assert_eq!(flag_value(&nvfwd.args, "--require-sandbox"), Some("1"));

    // 2. `Boot::OwnLinux { iso, gpu: UbuntuBoot::WithGpu }` with explicit VRAM cap (12 GiB)
    //    and optional render_node / sensor_daemon omitted.
    let own_boot = UbuntuBoot::WithGpu {
        image: PathBuf::from("/images/driver.raw"),
        allow_list: PathBuf::from("/p/allow.txt"),
        sensor_daemon: PathBuf::new(),
        card: ForwardedCard { render_node: None, memory_mib: Some(32607), ..card },
    };
    let own_machine =
        Machine { kind: Kind::Plain, vram_gib: 12, start_without_jail: true, ..machine.clone() };
    let own_plan = VmPlan::new(
        &context,
        &own_machine,
        Boot::OwnLinux { iso: "/iso/fedora.iso".into(), gpu: own_boot },
        slots::first(),
        12,
    );
    let own_native = NativeVmmLaunchPlan::build(&own_plan, &own_machine, &bins).unwrap();
    assert_eq!(flag_value(&own_native.args, "--cdrom"), Some("/iso/fedora.iso"));
    assert_eq!(flag_value(&own_native.args, "--smm"), Some("off"));
    assert_eq!(flag_value(&own_native.args, "--nvfwd-win-gb"), Some("64"));
    let own_nvfwd = own_native.helpers.iter().find(|h| h.kind == NativeHelperKind::Nvfwd).unwrap();
    assert_eq!(flag_value(&own_nvfwd.args, "--render-node"), None);
    assert_eq!(flag_value(&own_nvfwd.args, "--sensord"), None);
    assert_eq!(flag_value(&own_nvfwd.args, "--max-vram"), Some((12u64 << 30).to_string().as_str()));
    assert_eq!(flag_value(&own_nvfwd.args, "--require-sandbox"), Some("0"));

    // 3. Uncapped when neither `plan.vram` nor `card.memory_mib` is known -> omits `--max-vram`.
    let uncapped_boot = UbuntuBoot::WithGpu {
        image: PathBuf::from("/images/driver.raw"),
        allow_list: PathBuf::from("/p/allow.txt"),
        sensor_daemon: PathBuf::new(),
        card: ForwardedCard { pci: "0000:02:00.0".into(), minor: 0, render_node: None, memory_mib: None },
    };
    let uncapped_plan = VmPlan::new(&context, &machine, Boot::Ubuntu(uncapped_boot), slots::first(), 0);
    let uncapped_native = NativeVmmLaunchPlan::build(&uncapped_plan, &machine, &bins).unwrap();
    let uncapped_nvfwd = uncapped_native.helpers.iter().find(|h| h.kind == NativeHelperKind::Nvfwd).unwrap();
    assert_eq!(flag_value(&uncapped_nvfwd.args, "--max-vram"), None);

    // 4. Missing `nvfwd_worker` binary FAILS CLOSED even if `start_without_jail` is true.
    let no_nvfwd = NativeVmmBinaries { nvfwd_worker: None, ..bins.clone() };
    let err = NativeVmmLaunchPlan::build(&plan, &machine, &no_nvfwd).unwrap_err();
    assert!(err.0.contains("guesthouse-nvfwd-worker"), "{err}");
    let err_unjailed = NativeVmmLaunchPlan::build(&own_plan, &own_machine, &no_nvfwd).unwrap_err();
    assert!(err_unjailed.0.contains("guesthouse-nvfwd-worker"), "{err_unjailed}");

    // 5. `.qcow2` driver image is rejected up front.
    let qcow2_driver = scratch.write("driver.qcow2", b"QFI\xfb\x00\x00\x00\x03");
    let bad_boot = UbuntuBoot::WithGpu {
        image: qcow2_driver,
        allow_list: PathBuf::from("/p/allow.txt"),
        sensor_daemon: PathBuf::new(),
        card: ForwardedCard { pci: "0000:02:00.0".into(), minor: 0, render_node: None, memory_mib: None },
    };
    let bad_plan = VmPlan::new(&context, &machine, Boot::Ubuntu(bad_boot), slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&bad_plan, &machine, &bins).unwrap_err();
    assert!(err.0.contains("NVIDIA driver image") && err.0.contains("qcow2"), "{err}");
}

#[test]
fn linux_amd_and_intel_virgl_launch_plans_wire_virgl_worker_icd_env_and_fail_closed() {
    use crate::linux::amd::AmdCard;

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let machine = Machine {
        kind: Kind::Linux,
        cores: 4,
        ram_gib: 8,
        sound: false,
        share: "/home/user/share".into(),
        ..Machine::new("ubuntu-amd", "Ubuntu AMD", "/vm/ubuntu.raw", "/vm/vars.fd")
    };

    // 1. AMD `AmdMode::Native` on `Boot::Ubuntu`.
    let amd_boot = AmdBoot {
        maker: GpuMaker::Amd,
        card: AmdCard {
            pci: "0000:7c:00.0".into(),
            render_node: PathBuf::from("/dev/dri/renderD128"),
            name: "AMD Radeon".into(),
            device: 0x13c0,
        },
        mode: AmdMode::Native,
        setup_image: None,
    };
    let amd_plan =
        VmPlan::new(&context, &machine, Boot::Ubuntu(UbuntuBoot::Amd(amd_boot)), slots::first(), 0);
    let amd_native = NativeVmmLaunchPlan::build(&amd_plan, &machine, &bins).unwrap();
    let run = &amd_plan.run_folder;

    assert!(amd_native.require_sandbox);
    assert_eq!(flag_value(&amd_native.args, "--require-sandbox"), Some("1"));
    assert_eq!(flag_value(&amd_native.args, "--smm"), Some("off"));
    assert_eq!(
        flag_value(&amd_native.args, "--virgl-sock"),
        Some(run.join(VIRGL_WORKER_SOCKET).to_str().unwrap())
    );
    assert_eq!(flag_value(&amd_native.args, "--virgl-hostmem-mb"), Some("8192"));
    assert_eq!(
        flag_value(&amd_native.args, "--frame-sock"),
        None,
        "virgl-worker owns frames.sock; VMM must omit --frame-sock"
    );
    assert_eq!(flag_values(&amd_native.args, "--fw-cfg-string"), ["opt/guesthouse/amd-mode=native"]);
    assert_eq!(flag_value(&amd_native.args, "--disk-spec"), None);

    let virgl = amd_native.helpers.iter().find(|h| h.kind == NativeHelperKind::Virgl).expect("virgl helper");
    assert_eq!(virgl.kind.role(), "virgl");
    assert_eq!(virgl.program, bins.virgl_worker.clone().unwrap());
    assert_eq!(virgl.socket, run.join(VIRGL_WORKER_SOCKET));
    assert_eq!(virgl.log_file, run.join(VIRGL_WORKER_LOG));
    assert_eq!(virgl.cache_dir, Some(run.join(VIRGL_SHADER_CACHE_DIR)));
    assert_eq!(flag_value(&virgl.args, "--sock"), Some(run.join(VIRGL_WORKER_SOCKET).to_str().unwrap()));
    assert_eq!(flag_value(&virgl.args, "--render-node"), Some("/dev/dri/renderD128"));
    assert_eq!(flag_value(&virgl.args, "--mode"), Some("native"));
    assert_eq!(flag_value(&virgl.args, "--frame-sock"), Some(run.join(FRAME_SOCKET).to_str().unwrap()));
    assert_eq!(
        flag_value(&virgl.args, "--cache-dir"),
        Some(run.join(VIRGL_SHADER_CACHE_DIR).to_str().unwrap())
    );
    assert_eq!(flag_value(&virgl.args, "--hostmem-mb"), Some("8192"));
    assert!(virgl.args.contains(&"--detached".to_owned()));
    assert_eq!(flag_value(&virgl.args, "--require-sandbox"), Some("1"));

    fn env_val<'a>(spec: &'a NativeHelperSpec, key: &str) -> Option<&'a str> {
        spec.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    assert!(env_val(virgl, "VK_DRIVER_FILES").unwrap().contains("radeon_icd"), "{:?}", virgl.env);
    assert!(!env_val(virgl, "VK_DRIVER_FILES").unwrap().contains("intel_icd"), "{:?}", virgl.env);
    assert!(
        env_val(virgl, "__EGL_VENDOR_LIBRARY_FILENAMES").unwrap().ends_with("50_mesa.json"),
        "{:?}",
        virgl.env
    );
    assert_eq!(env_val(virgl, "XDG_CACHE_HOME"), Some(run.join(VIRGL_SHADER_CACHE_DIR).to_str().unwrap()));
    assert_eq!(env_val(virgl, "RENDER_SERVER_EXEC_PATH"), None, "native mode must not set render server");
    assert_eq!(env_val(virgl, "SHARE"), None, "must not leak QEMU share env vars");

    // The system's virglrenderer unless the app brought one, and the worker's own before QEMU's.
    assert_eq!(env_val(virgl, "LD_LIBRARY_PATH"), None);
    let mut with_library = amd_plan.clone();
    with_library.qemu = scratch.path("qemu/build/qemu-system-x86_64");
    for beside in ["qemu/build/lib", "bin/lib"] {
        let folder = scratch.path(beside);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(VIRGLRENDERER), b"").unwrap();
        let native = NativeVmmLaunchPlan::build(&with_library, &machine, &bins).unwrap();
        let virgl = native.helpers.iter().find(|h| h.kind == NativeHelperKind::Virgl).unwrap();
        assert_eq!(env_val(virgl, "LD_LIBRARY_PATH"), folder.to_str());
    }

    // 2. Intel Xe `AmdMode::Venus` on `Boot::OwnLinux` with a raw setup image.
    let intel_boot = AmdBoot {
        maker: GpuMaker::Intel,
        card: AmdCard {
            pci: "0000:03:00.0".into(),
            render_node: PathBuf::from("/dev/dri/renderD129"),
            name: "Intel Arc B580".into(),
            device: 0xe20b,
        },
        mode: AmdMode::Venus,
        setup_image: Some(PathBuf::from("/images/linux-setup.img")),
    };
    let intel_machine = Machine { kind: Kind::Plain, ..machine.clone() };
    let intel_plan = VmPlan::new(
        &context,
        &intel_machine,
        Boot::OwnLinux { iso: "/iso/arch.iso".into(), gpu: UbuntuBoot::Amd(intel_boot) },
        slots::first(),
        0,
    );
    let intel_native = NativeVmmLaunchPlan::build(&intel_plan, &intel_machine, &bins).unwrap();
    assert_eq!(flag_value(&intel_native.args, "--cdrom"), Some("/iso/arch.iso"));
    assert_eq!(flag_value(&intel_native.args, "--smm"), Some("off"));
    assert_eq!(flag_value(&intel_native.args, "--frame-sock"), None);
    assert_eq!(
        flag_values(&intel_native.args, "--fw-cfg-string"),
        ["opt/guesthouse/amd-mode=venus", "opt/guesthouse/gpu-maker=intel"]
    );
    let setup_spec: serde_json::Value =
        serde_json::from_str(flag_value(&intel_native.args, "--disk-spec").unwrap()).unwrap();
    assert_eq!(setup_spec["path"], "/images/linux-setup.img");
    assert_eq!(setup_spec["read_only"].as_bool(), Some(true));
    assert_eq!(setup_spec["controller"], "virtio-blk");
    assert_eq!(setup_spec["serial"], "gsetup");

    let intel_virgl = intel_native.helpers.iter().find(|h| h.kind == NativeHelperKind::Virgl).unwrap();
    assert_eq!(flag_value(&intel_virgl.args, "--mode"), Some("venus"));
    assert_eq!(flag_value(&intel_virgl.args, "--render-node"), Some("/dev/dri/renderD129"));
    assert!(env_val(intel_virgl, "VK_DRIVER_FILES").unwrap().contains("intel_icd"), "{:?}", intel_virgl.env);
    assert!(
        !env_val(intel_virgl, "VK_DRIVER_FILES").unwrap().contains("radeon_icd"),
        "{:?}",
        intel_virgl.env
    );
    assert!(
        env_val(intel_virgl, "RENDER_SERVER_EXEC_PATH").unwrap().ends_with("/virgl_render_server"),
        "{:?}",
        intel_virgl.env
    );

    // 3. Missing `virgl_worker` binary FAILS CLOSED even if `start_without_jail` is true.
    let no_virgl = NativeVmmBinaries { virgl_worker: None, ..bins.clone() };
    let err = NativeVmmLaunchPlan::build(&amd_plan, &machine, &no_virgl).unwrap_err();
    assert!(err.0.contains("guesthouse-virgl-worker"), "{err}");
    let unjailed = Machine { start_without_jail: true, ..intel_machine };
    let err_unjailed = NativeVmmLaunchPlan::build(&intel_plan, &unjailed, &no_virgl).unwrap_err();
    assert!(err_unjailed.0.contains("guesthouse-virgl-worker"), "{err_unjailed}");

    // 4. `.qcow2` setup image is rejected up front.
    let qcow2_setup = scratch.write("setup.qcow2", b"QFI\xfb\x00\x00\x00\x03");
    let bad_amd = AmdBoot {
        maker: GpuMaker::Amd,
        card: AmdCard {
            pci: "0000:7c:00.0".into(),
            render_node: PathBuf::from("/dev/dri/renderD128"),
            name: "AMD".into(),
            device: 0x13c0,
        },
        mode: AmdMode::Native,
        setup_image: Some(qcow2_setup),
    };
    let bad_plan = VmPlan::new(&context, &machine, Boot::Ubuntu(UbuntuBoot::Amd(bad_amd)), slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&bad_plan, &machine, &bins).unwrap_err();
    assert!(err.0.contains("Linux GPU setup image") && err.0.contains("qcow2"), "{err}");
}

#[test]
fn linux_no_gpu_launch_plan_passes_fw_cfg_off_reason_file_without_requiring_gpu_workers() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = NativeVmmBinaries {
        vmm: scratch.path("bin/guesthouse-vmm"),
        kosm_helper: Some(scratch.path("bin/guesthouse-kosm-helper")),
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let machine = Machine {
        kind: Kind::Linux,
        sound: false,
        network_mode: Mode::None,
        ..Machine::new("ubuntu-nogpu", "Ubuntu NoGPU", "/vm/ubuntu.raw", "/vm/vars.fd")
    };

    for boot in [
        Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::from("/r/gpu-off-reason") }),
        Boot::OwnLinux {
            iso: String::new(),
            gpu: UbuntuBoot::NoGpu { reason_file: PathBuf::from("/r/gpu-off-reason") },
        },
    ] {
        let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
        let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
        assert_eq!(
            flag_value(&native.args, "--fw-cfg-file"),
            Some("opt/nvfwd/gpu-off-reason=/r/gpu-off-reason")
        );
        assert_eq!(
            flag_value(&native.args, "--frame-sock"),
            Some(plan.run_folder.join(FRAME_SOCKET).to_str().unwrap())
        );
        assert_eq!(flag_value(&native.args, "--smm"), Some("auto"));
        assert_eq!(flag_value(&native.args, "--nvfwd-sock"), None);
        assert_eq!(flag_value(&native.args, "--virgl-sock"), None);
        assert!(native.helpers.iter().all(|spec| spec.kind == NativeHelperKind::Net));
    }

    // Empty reason_file omits `--fw-cfg-file` while keeping `--smm auto`.
    let empty_reason_plan = VmPlan::new(
        &context,
        &machine,
        Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::new() }),
        slots::first(),
        0,
    );
    let empty_reason_native = NativeVmmLaunchPlan::build(&empty_reason_plan, &machine, &bins).unwrap();
    assert_eq!(flag_value(&empty_reason_native.args, "--fw-cfg-file"), None);
    assert_eq!(flag_value(&empty_reason_native.args, "--smm"), Some("auto"));
}

#[test]
fn smm_policy_disables_smm_for_linux_gpu_workers_and_keeps_windows_tpm_on() {
    use crate::linux::amd::AmdCard;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.paths.firmware.code_secure = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    let bins = fake_binaries(&scratch);

    let linux = Machine {
        kind: Kind::Linux,
        tpm: true,
        sound: false,
        network_mode: Mode::None,
        ..Machine::new("linux-smm", "Linux SMM", "/vm/ubuntu.raw", "/vm/vars.fd")
    };

    // Linux NVIDIA (`WithGpu`) -> `--smm off` even if TPM is enabled.
    let nv_boot = Boot::Ubuntu(UbuntuBoot::WithGpu {
        image: PathBuf::new(),
        allow_list: PathBuf::from("/p/allow.txt"),
        sensor_daemon: PathBuf::new(),
        card: ForwardedCard { pci: "0000:01:00.0".into(), minor: 0, render_node: None, memory_mib: None },
    });
    let nv_plan = VmPlan::new(&context, &linux, nv_boot, slots::first(), 0);
    let nv_native = NativeVmmLaunchPlan::build(&nv_plan, &linux, &bins).unwrap();
    assert_eq!(flag_value(&nv_native.args, "--smm"), Some("off"));

    // Linux AMD/Intel (`Amd`) -> `--smm off` even if TPM is enabled.
    let amd_boot = Boot::Ubuntu(UbuntuBoot::Amd(AmdBoot {
        maker: GpuMaker::Amd,
        card: AmdCard {
            pci: "0000:02:00.0".into(),
            render_node: PathBuf::from("/dev/dri/renderD128"),
            name: "AMD".into(),
            device: 0x13c0,
        },
        mode: AmdMode::Native,
        setup_image: None,
    }));
    let amd_plan = VmPlan::new(&context, &linux, amd_boot, slots::first(), 0);
    let amd_native = NativeVmmLaunchPlan::build(&amd_plan, &linux, &bins).unwrap();
    assert_eq!(flag_value(&amd_native.args, "--smm"), Some("off"));

    // Linux `NoGpu` -> `--smm auto`.
    let nogpu_boot = Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::new() });
    let nogpu_plan = VmPlan::new(&context, &linux, nogpu_boot, slots::first(), 0);
    let nogpu_native = NativeVmmLaunchPlan::build(&nogpu_plan, &linux, &bins).unwrap();
    assert_eq!(flag_value(&nogpu_native.args, "--smm"), Some("auto"));

    // Windows + TPM + GPU-PV -> `--smm on`.
    let win = Machine {
        kind: Kind::Windows,
        tpm: true,
        sound: false,
        ..Machine::new("win-smm", "Win SMM", "/vm/win.raw", "/vm/vars.fd")
    };
    let win_plan = VmPlan::new(&context, &win, Boot::Gpu, slots::first(), 0);
    let win_native = NativeVmmLaunchPlan::build(&win_plan, &win, &bins).unwrap();
    assert_eq!(flag_value(&win_native.args, "--smm"), Some("on"));
}
