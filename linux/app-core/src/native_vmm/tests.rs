// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod gpu;

use super::*;
use crate::gpu_identity::{AMD_RENDER, IdentityState, NVIDIA_RENDER, Shown, write_state};
use crate::gpu_maker::GpuMaker;
use crate::network::{Forward, Mode, Protocol};
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::vm_args::{UbuntuBoot, UbuntuInstall};

pub(super) fn fake_binaries(scratch: &Scratch) -> NativeVmmBinaries {
    NativeVmmBinaries {
        vmm: scratch.path("bin/guesthouse-vmm"),
        kosm_helper: Some(scratch.path("bin/guesthouse-kosm-helper")),
        nvfwd_worker: Some(scratch.path("bin/guesthouse-nvfwd-worker")),
        virgl_worker: Some(scratch.path("bin/guesthouse-virgl-worker")),
    }
}

pub(super) fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1].as_str())
}

pub(super) fn flag_values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
    args.windows(2).filter(|pair| pair[0] == flag).map(|pair| pair[1].as_str()).collect()
}

#[test]
fn linux_guest_launch_plan_covers_ovmf_direct_kernel_and_helpers() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let machine = Machine {
        kind: Kind::Linux,
        cores: 4,
        ram_gib: 8,
        share: "/home/user/shared".into(),
        share_read_only: true,
        forwards: vec![Forward::new(Protocol::Tcp, 2222, 22)],
        mac: "52:54:00:aa:bb:cc".into(),
        ..Machine::new("ubuntu", "Ubuntu", "/vm/ubuntu.raw", "/vm/OVMF_VARS.fd")
    };
    let boot = Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: "/r/reason".into() });
    let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
    let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    let run = &plan.run_folder;

    assert_eq!(native.program, bins.vmm);
    assert!(native.gpupv.is_none());
    assert!(native.inherited_fds.is_empty());
    assert!(native.require_sandbox);

    assert_eq!(flag_value(&native.args, "--guest"), Some("linux"));
    assert_eq!(flag_value(&native.args, "--acpi"), Some("0"));
    assert_eq!(flag_value(&native.args, "--cpus"), Some("4"));
    assert_eq!(flag_value(&native.args, "--memory-mb"), Some("8192"));
    assert_eq!(flag_value(&native.args, "--code"), Some(plan.firmware.code.to_str().unwrap()));
    assert_eq!(flag_value(&native.args, "--vars"), Some("/vm/OVMF_VARS.fd"));
    assert_eq!(flag_value(&native.args, "--disk"), Some("/vm/ubuntu.raw"));
    assert_eq!(flag_value(&native.args, "--disk-controller"), Some("virtio"));
    assert_eq!(flag_value(&native.args, "--smm"), Some("auto"));
    assert_eq!(flag_value(&native.args, "--vmm-sock"), Some(run.join(VMM_CONTROL_SOCKET).to_str().unwrap()));
    assert_eq!(flag_value(&native.args, "--frame-sock"), Some(run.join(FRAME_SOCKET).to_str().unwrap()));
    assert_eq!(flag_value(&native.args, "--serial-sock"), Some(run.join(SERIAL_SOCKET).to_str().unwrap()));
    assert_eq!(flag_value(&native.args, "--kosm-bus"), Some("input+stream+fs"));
    assert_eq!(
        flag_value(&native.args, "--net-helper-sock"),
        Some(run.join(NET_HELPER_SOCKET).to_str().unwrap())
    );
    assert_eq!(
        flag_value(&native.args, "--sound-sock"),
        Some(run.join(AUDIO_HELPER_SOCKET).to_str().unwrap())
    );
    assert_eq!(
        flag_value(&native.args, "--fs-supervisor-sock"),
        Some(run.join(FS_HELPER_SOCKET).to_str().unwrap())
    );
    assert_eq!(flag_value(&native.args, "--fs-writable"), Some("0"));
    assert_eq!(flag_value(&native.args, "--hostfwd"), Some("tcp:2222:22"));
    assert_eq!(flag_value(&native.args, "--require-sandbox"), Some("1"));
    assert_eq!(flag_value(&native.args, "--hyperv"), None);

    // Helpers: net-helper, sound-helper, fs-supervisor (no usb-helper for Linux by default), all `--detached`.
    let kinds: Vec<NativeHelperKind> = native.helpers.iter().map(|h| h.kind).collect();
    assert_eq!(kinds, [NativeHelperKind::Net, NativeHelperKind::Audio, NativeHelperKind::Fs]);
    for helper in &native.helpers {
        assert!(helper.args.contains(&"--detached".to_owned()), "missing --detached in {:?}", helper.args);
    }
    assert!(native.helpers[0].args.contains(&"net-helper".to_owned()));
    let expected_ssh = format!("tcp:{}:22", ssh_port(plan.slot));
    let helper_fwds = flag_values(&native.helpers[0].args, "--hostfwd");
    assert!(helper_fwds.contains(&"tcp:2222:22"), "{helper_fwds:?}");
    assert!(helper_fwds.contains(&expected_ssh.as_str()), "{helper_fwds:?}");
    assert!(
        native
            .forwards
            .iter()
            .any(|f| f.protocol == Protocol::Tcp && f.host_port == ssh_port(plan.slot) && f.guest_port == 22),
        "Ubuntu SSH forward missing: {:?}",
        native.forwards
    );
    assert!(
        !native.forwards.iter().any(|f| f.guest_port == GUEST_AGENT_PORT),
        "Linux guests must not emit Windows GUEST_AGENT_PORT forward: {:?}",
        native.forwards
    );
    assert_eq!(native.helpers[1].args[0], "sound-helper");
    assert_eq!(flag_value(&native.args, "--sound-microphone"), Some("0"));
    assert_eq!(flag_value(&native.helpers[1].args, "--name"), Some(machine.name.as_str()));
    assert_eq!(flag_value(&native.helpers[1].args, "--sink"), None);
    assert_eq!(native.helpers[2].args[0], "fs-supervisor");
    assert_eq!(flag_value(&native.helpers[2].args, "--share-path"), Some("/home/user/shared"));
    assert_eq!(flag_value(&native.helpers[2].args, "--writable"), Some("0"));

    // Direct Linux kernel install boot uses `--kernel`/`--initrd`/`--append` and `--smm off`.
    let install = Boot::UbuntuInstall(UbuntuInstall {
        iso: "/iso/ubuntu.iso".into(),
        seed: PathBuf::from("/vm/seed.iso"),
        kernel: PathBuf::from("/vm/vmlinuz"),
        initrd: PathBuf::from("/vm/initrd"),
    });
    let install_plan = VmPlan::new(&context, &machine, install, slots::first(), 0);
    let install_native = NativeVmmLaunchPlan::build(&install_plan, &machine, &bins).unwrap();
    assert_eq!(flag_value(&install_native.args, "--kernel"), Some("/vm/vmlinuz"));
    assert_eq!(flag_value(&install_native.args, "--initrd"), Some("/vm/initrd"));
    assert!(flag_value(&install_native.args, "--append").unwrap().contains("autoinstall"));
    assert_eq!(flag_value(&install_native.args, "--code"), None);
    assert_eq!(flag_value(&install_native.args, "--smm"), Some("off"));
    assert_eq!(flag_value(&install_native.args, "--cdrom"), Some("/iso/ubuntu.iso"));
    assert_eq!(flag_value(&install_native.args, "--answer-disc"), Some("/vm/seed.iso"));
}

#[test]
fn windows_11_gpupv_launch_plan_wires_tpm_smm_fds_identity_and_all_helpers() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let secure_code = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    let canon_secure_code = fs::canonicalize(&secure_code).unwrap();
    context.paths.firmware.code_secure = secure_code;
    let bins = fake_binaries(&scratch);
    let mut machine = Machine {
        kind: Kind::Windows,
        cores: 8,
        ram_gib: 16,
        tpm: true,
        nvme: true,
        sound: true,
        microphone: true,
        share: "/home/user/share".into(),
        iso: "/iso/game.iso".into(),
        ..Machine::new("win11", "Windows 11", "/vm/win11.raw", "/vm/OVMF_VARS.secboot.fd")
    };
    machine.use_windows_card(GpuMaker::Amd, "0000:7c:00.0");
    std::fs::create_dir_all(machine.folder(&context)).unwrap();
    write_state(
        &context,
        &machine,
        &IdentityState { shown: Shown::Maker, package_vendor: AMD_RENDER.vendor, ..IdentityState::default() },
    )
    .unwrap();

    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::number(1), 8);
    let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    let run = &plan.run_folder;

    // Guest, firmware, TPM, and SMM.
    assert_eq!(flag_value(&native.args, "--guest"), Some("windows"));
    assert_eq!(flag_value(&native.args, "--acpi"), Some("1"));
    assert_eq!(flag_value(&native.args, "--cpus"), Some("8"));
    assert_eq!(flag_value(&native.args, "--memory-mb"), Some("16384"));
    assert_eq!(flag_value(&native.args, "--code"), Some(canon_secure_code.to_str().unwrap()));
    assert_eq!(flag_value(&native.args, "--vars"), Some("/vm/OVMF_VARS.secboot.fd"));
    assert_eq!(flag_value(&native.args, "--smm"), Some("on"));
    assert_eq!(
        flag_value(&native.args, "--tpm-socket"),
        Some(run.join(TPM_SUBDIR).join(TPM_SOCKET).to_str().unwrap())
    );
    assert_eq!(flag_value(&native.args, "--disk-controller"), Some("nvme"));
    assert_eq!(flag_value(&native.args, "--cdrom"), Some("/iso/game.iso"));
    assert_eq!(flag_value(&native.args, "--xhci"), Some("1"));

    // Jailed swtpm spec uses `swtpm-jail --detached` and strips `--daemon`.
    let tpm = native.tpm.as_ref().unwrap();
    assert!(tpm.jailed);
    assert_eq!(tpm.program, bins.kosm_helper.clone().unwrap());
    assert_eq!(tpm.args[0], "swtpm-jail");
    assert!(tpm.args.contains(&"--detached".to_owned()), "{:?}", tpm.args);
    assert!(!tpm.args.contains(&"--daemon".to_owned()), "{:?}", tpm.args);

    // Hyper-V + GPU-PV flags and sealed memfd handover.
    let expected_mmio_base = format!("{:#x}", vmbus_mmio_base());
    assert_eq!(flag_value(&native.args, "--hyperv"), Some("on"));
    assert_eq!(flag_value(&native.args, "--ram-fd"), Some("13"));
    assert_eq!(flag_value(&native.args, "--gpupv-iomem-fd"), Some("12"));
    assert_eq!(
        flag_value(&native.args, "--gpupv-global-sock"),
        Some(run.join("global.sock").to_str().unwrap())
    );
    assert_eq!(flag_value(&native.args, "--gpupv-vgpu-sock"), Some(run.join("vgpu.sock").to_str().unwrap()));
    assert_eq!(flag_value(&native.args, "--gpupv-render-vendor"), Some("0x1002"));
    assert_eq!(flag_value(&native.args, "--gpupv-render-device"), Some("0x7ffe"));
    assert_eq!(flag_value(&native.args, "--gpupv-render-luid"), Some("0x0000000100000abc"));
    assert_eq!(flag_value(&native.args, "--gpupv-render-version"), Some("43"));
    assert_eq!(flag_value(&native.args, "--gpupv-render-hostcaps"), Some("1"));
    assert_eq!(flag_value(&native.args, "--gpupv-vgpu-guid"), Some(GPUPV_VGPU_INSTANCE_GUID));
    assert_eq!(flag_value(&native.args, "--vmbus-mmio-base"), Some(expected_mmio_base.as_str()));
    assert_eq!(flag_value(&native.args, "--vmbus-mmio-size"), Some("0x1000000000"));
    assert_eq!(
        native.inherited_fds,
        [InheritedFd { part: Part::Window, target_fd: 12 }, InheritedFd { part: Part::Ram, target_fd: 13 },]
    );
    let gpupv = native.gpupv.as_ref().unwrap();
    assert_eq!(gpupv.render_identity, AMD_RENDER);
    assert_eq!((gpupv.ram_fd, gpupv.iomem_fd), (13, 12));
    assert_eq!(gpupv.vmbus_mmio_base, vmbus_mmio_base());

    // All 4 helpers planned for Windows 11 with net + audio + share + USB, all `--detached`.
    let kinds: Vec<NativeHelperKind> = native.helpers.iter().map(|h| h.kind).collect();
    assert_eq!(
        kinds,
        [NativeHelperKind::Net, NativeHelperKind::Audio, NativeHelperKind::Fs, NativeHelperKind::Usb]
    );
    for helper in &native.helpers {
        assert!(helper.args.contains(&"--detached".to_owned()), "{:?}", helper.args);
    }
    assert_eq!(
        flag_value(&native.args, "--usb-helper-sock"),
        Some(run.join(USB_HELPER_SOCKET).to_str().unwrap())
    );
    assert_eq!(flag_value(&native.helpers[1].args, "--capture"), Some("1"));
    assert_eq!(
        flag_value(&native.helpers[3].args, "--socket"),
        Some(run.join(USB_HELPER_SOCKET).to_str().unwrap())
    );

    // Verify NVIDIA maker identity too.
    let nv_machine = Machine::new("nv", "NV", "/vm/nv.raw", "/vm/vars.fd");
    std::fs::create_dir_all(nv_machine.folder(&context)).unwrap();
    write_state(
        &context,
        &nv_machine,
        &IdentityState {
            shown: Shown::Maker,
            package_vendor: NVIDIA_RENDER.vendor,
            ..IdentityState::default()
        },
    )
    .unwrap();
    let nv_plan = VmPlan::new(&context, &nv_machine, Boot::Gpu, slots::first(), 0);
    let nv_native = NativeVmmLaunchPlan::build(&nv_plan, &nv_machine, &bins).unwrap();
    assert_eq!(flag_value(&nv_native.args, "--gpupv-render-vendor"), Some("0x10de"));
    assert_eq!(flag_value(&nv_native.args, "--gpupv-render-device"), Some("0x2bfe"));
}

#[test]
fn cpu_pinning_throwaway_bridged_and_offline_modes_are_planned_accurately() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let machine = Machine {
        kind: Kind::Plain,
        cores: 4,
        ram_gib: 4,
        throwaway: true,
        sound: false,
        network_mode: Mode::Bridged,
        bridge: "br0".into(),
        mac: "52:54:00:11:22:33".into(),
        ..Machine::new("pinned", "Pinned", "/vm/base.raw", "/vm/vars.fd")
    };
    let mut plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    plan.vcpu_pins = vec![0, 8, 1, 9];
    plan.pin = Some("0-3".into());
    let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    let run = &plan.run_folder;

    assert_eq!(flag_value(&native.args, "--cpu-pin"), Some("0,8,1,9"));
    assert_eq!(flag_value(&native.args, "--kosm-bus"), Some("input+stream"));
    assert_eq!(flag_value(&native.args, "--net-queues"), None);
    assert_eq!(flag_value(&native.args, "--mtu"), Some("1500"));
    assert_eq!(
        flag_value(&native.args, "--net-helper-sock"),
        Some(run.join(BRIDGE_HELPER_SOCKET).to_str().unwrap())
    );
    assert!(native.require_sandbox);
    let kinds: Vec<NativeHelperKind> = native.helpers.iter().map(|h| h.kind).collect();
    assert_eq!(kinds, [NativeHelperKind::Bridge, NativeHelperKind::Net]);
    assert!(native.helpers[0].args.contains(&"--detached".to_owned()));
    assert_eq!(flag_value(&native.helpers[0].args, "--bridge"), Some("br0"));
    assert!(flag_value(&native.helpers[0].args, "--bridge-helper").is_some());

    // Bridged mode without helper fails closed even without a jail, as the VMM's own NAT would
    // take the bridge's place.
    let no_helper = NativeVmmBinaries { kosm_helper: None, ..bins.clone() };
    for start_without_jail in [false, true] {
        let machine = Machine { start_without_jail, ..machine.clone() };
        let err = NativeVmmLaunchPlan::build(&plan, &machine, &no_helper).unwrap_err();
        assert!(err.0.contains("the bridge can't be kept"), "{err}");
    }

    // With no CPU for each vCPU, `plan.pin` is one pool for the VMM and its helpers, as it is for QEMU,
    // and no vCPU is kept to a CPU of it. `Mode::None` has one restricted card.
    let offline = Machine { network_mode: Mode::None, ..machine };
    let mut offline_plan =
        VmPlan::new(&context, &offline, Boot::Plain { iso: String::new() }, slots::first(), 0);
    offline_plan.pin = Some("2-5".into());
    let offline_native = NativeVmmLaunchPlan::build(&offline_plan, &offline, &bins).unwrap();
    assert_eq!(flag_value(&offline_native.args, "--cpu-pin"), None);
    let programs = std::iter::once((&offline_native.program, &offline_native.args))
        .chain(offline_native.helpers.iter().map(|helper| (&helper.program, &helper.args)));
    for (program, args) in programs {
        assert!(program.ends_with("taskset"), "{program:?}");
        assert_eq!(args[..2], ["-c", "2-5"]);
        assert!(args[2].starts_with('/') && args[2].contains("/guesthouse-"), "{args:?}");
    }
    assert!(!offline_native.helpers.is_empty());
    assert_eq!(flag_value(&offline_native.args, "--no-net"), None);
    assert_eq!(flag_value(&offline_native.args, "--kosm-bus"), Some("input+stream"));
    assert_eq!(offline_native.helpers.len(), 1);
    assert_eq!(flag_value(&offline_native.helpers[0].args, "--restrict"), Some("1"));

    // Without a helper it has no card at all, unless a forward has to arrive by one.
    let cardless = NativeVmmLaunchPlan::build(&offline_plan, &offline, &no_helper).unwrap();
    assert_eq!(flag_value(&cardless.args, "--no-net"), Some("1"));
    assert_eq!(flag_value(&cardless.args, "--kosm-bus"), Some("input+stream"));
    assert!(cardless.helpers.is_empty());
    offline_plan.network.forwards = vec![Forward::new(Protocol::Tcp, 2222, 22)];
    let err = NativeVmmLaunchPlan::build(&offline_plan, &offline, &no_helper).unwrap_err();
    assert!(err.0.contains("no internet can't be kept"), "{err}");
}

#[test]
fn missing_kosm_helper_fails_closed_unless_start_without_jail_is_set() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let no_helper = NativeVmmBinaries {
        vmm: scratch.path("bin/guesthouse-vmm"),
        kosm_helper: None,
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let machine = Machine { kind: Kind::Plain, ..Machine::new("vm", "VM", "/vm/d.raw", "/vm/v.fd") };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&plan, &machine, &no_helper).unwrap_err();
    assert!(err.0.contains("guesthouse-kosm-helper"), "{err}");

    let allowed = Machine { start_without_jail: true, ..machine };
    let native = NativeVmmLaunchPlan::build(&plan, &allowed, &no_helper).unwrap();
    assert!(!native.require_sandbox);
    assert_eq!(flag_value(&native.args, "--require-sandbox"), Some("0"));
    assert!(native.helpers.is_empty());
}

#[test]
fn rejects_qcow2_primary_extra_and_throwaway_disks_without_touching_headers() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);

    let qcow2_header: Vec<u8> = [b"QFI\xfb".as_slice(), &[0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 16]].concat();
    let raw_disk = scratch.write("disks/clean.raw", vec![0x55u8; 64]);

    // 1. Primary disk with `.qcow2` extension AND `QFI\xfb` magic.
    let primary_qcow2 = scratch.write("disks/primary.qcow2", &qcow2_header);
    let m_primary = Machine {
        kind: Kind::Plain,
        sound: false,
        network_mode: Mode::None,
        ..Machine::new("p", "P", primary_qcow2.to_str().unwrap(), "/vm/vars.fd")
    };
    let p_primary = VmPlan::new(&context, &m_primary, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&p_primary, &m_primary, &bins).unwrap_err();
    assert!(err.0.contains("raw") && err.0.contains("QEMU"), "{err}");
    assert_eq!(fs::read(&primary_qcow2).unwrap(), qcow2_header, "primary qcow2 header must stay untouched");

    // 1b. Primary disk with `.raw` extension disguised with `QFI\xfb` magic bytes.
    let disguised = scratch.write("disks/disguised.raw", &qcow2_header);
    let m_disguised = Machine { disk: disguised.display().to_string(), ..m_primary.clone() };
    let p_disguised =
        VmPlan::new(&context, &m_disguised, Boot::Plain { iso: String::new() }, slots::first(), 0);
    assert!(NativeVmmLaunchPlan::build(&p_disguised, &m_disguised, &bins).is_err());
    assert_eq!(fs::read(&disguised).unwrap(), qcow2_header, "disguised qcow2 header must stay untouched");

    // 1c. Uppercase `.QCOW2` extension even when file does not exist yet.
    let m_upper = Machine { disk: "/vm/DISK.QCOW2".into(), ..m_primary.clone() };
    let p_upper = VmPlan::new(&context, &m_upper, Boot::Plain { iso: String::new() }, slots::first(), 0);
    assert!(NativeVmmLaunchPlan::build(&p_upper, &m_upper, &bins).is_err());

    // 2. Extra disk with `QFI\xfb` magic.
    let extra_qcow2 = scratch.write("disks/extra.img", &qcow2_header);
    let m_extra = Machine {
        disk: raw_disk.display().to_string(),
        extra_disks: vec![crate::machine::ExtraDisk::attached(extra_qcow2.display().to_string())],
        ..m_primary.clone()
    };
    let p_extra = VmPlan::new(&context, &m_extra, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&p_extra, &m_extra, &bins).unwrap_err();
    assert!(err.0.contains("extra disk"), "{err}");
    assert_eq!(fs::read(&extra_qcow2).unwrap(), qcow2_header, "extra qcow2 header must stay untouched");

    // 3. Throwaway base disk with `QFI\xfb` magic.
    let throwaway_qcow2 = scratch.write("disks/base-throwaway.qcow2", &qcow2_header);
    let m_throw = Machine { disk: raw_disk.display().to_string(), throwaway: true, ..m_primary };
    let mut p_throw = VmPlan::new(&context, &m_throw, Boot::Plain { iso: String::new() }, slots::first(), 0);
    p_throw.throwaway = Some(throwaway_qcow2.display().to_string());
    let err = NativeVmmLaunchPlan::build(&p_throw, &m_throw, &bins).unwrap_err();
    assert!(err.0.contains("throwaway disk"), "{err}");
    assert_eq!(
        fs::read(&throwaway_qcow2).unwrap(),
        qcow2_header,
        "throwaway qcow2 header must stay untouched"
    );
}

#[test]
fn canonicalizes_ovmf_symlinks_and_rejects_qcow2_firmware() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);

    let real_code = scratch.write("ovmf/real/OVMF_CODE.fd", vec![0xAAu8; 64]);
    let real_vars = scratch.write("ovmf/real/OVMF_VARS.fd", vec![0xBBu8; 64]);
    let link_code = scratch.path("ovmf/link-code.fd");
    let link_vars = scratch.path("ovmf/link-vars.fd");
    std::os::unix::fs::symlink(&real_code, &link_code).unwrap();
    std::os::unix::fs::symlink(&real_vars, &link_vars).unwrap();

    context.paths.firmware.code = link_code;
    let machine = Machine {
        kind: Kind::Plain,
        sound: false,
        network_mode: Mode::None,
        ..Machine::new("fw", "FW", "/vm/raw.img", link_vars.to_str().unwrap())
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    assert_eq!(
        flag_value(&native.args, "--code"),
        Some(fs::canonicalize(&real_code).unwrap().to_str().unwrap())
    );
    assert_eq!(
        flag_value(&native.args, "--vars"),
        Some(fs::canonicalize(&real_vars).unwrap().to_str().unwrap())
    );

    // `.qcow2` firmware code without an adjacent raw `.fd` fails closed.
    let qcow2_code = scratch.write("ovmf/sec/OVMF_CODE.secboot.qcow2", b"QFI\xfb\x00\x00\x00\x03");
    context.paths.firmware.code = qcow2_code.clone();
    let plan_qcow2 = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&plan_qcow2, &machine, &bins).unwrap_err();
    assert!(err.0.contains("raw .fd") && err.0.contains("qcow2"), "{err}");

    // `.qcow2` firmware code WITH an adjacent verified raw `.fd` resolves to the canonical `.fd`.
    let sibling_fd = scratch.write("ovmf/sec/OVMF_CODE.secboot.fd", vec![0xCCu8; 64]);
    let native_sibling = NativeVmmLaunchPlan::build(&plan_qcow2, &machine, &bins).unwrap();
    assert_eq!(
        flag_value(&native_sibling.args, "--code"),
        Some(fs::canonicalize(&sibling_fd).unwrap().to_str().unwrap())
    );

    // `.qcow2` NVRAM vars ALWAYS fails closed even if a `.fd` exists beside it.
    context.paths.firmware.code = real_code;
    let qcow2_vars = scratch.write("ovmf/sec/OVMF_VARS.qcow2", b"QFI\xfb\x00\x00\x00\x03");
    let _sibling_vars = scratch.write("ovmf/sec/OVMF_VARS.fd", vec![0xDDu8; 64]);
    let m_qcow2_vars = Machine { vars: qcow2_vars.display().to_string(), ..machine.clone() };
    let p_qcow2_vars =
        VmPlan::new(&context, &m_qcow2_vars, Boot::Plain { iso: String::new() }, slots::first(), 0);
    assert!(NativeVmmLaunchPlan::build(&p_qcow2_vars, &m_qcow2_vars, &bins).is_err());

    // Disguised `QFI\xfb` magic inside a `.fd` firmware code file fails closed.
    let disguised_code = scratch.write("ovmf/fake.fd", b"QFI\xfb\x00\x00\x00\x03");
    context.paths.firmware.code = disguised_code;
    let p_disguised = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    assert!(NativeVmmLaunchPlan::build(&p_disguised, &machine, &bins).is_err());
}

#[test]
fn private_forwards_are_allocated_and_passed_to_net_helper() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let machine = Machine {
        kind: Kind::Windows,
        sound: false,
        forwards: vec![Forward::new(Protocol::Tcp, 2222, 22)],
        ..Machine::new("win", "Win", "/vm/win.raw", "/vm/vars.fd")
    };
    let mut plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    plan.files_forward = true;
    plan.app_windows_forward = true;
    plan.remote_view_forward = true;
    plan.plugin_ports.push(serial_ports::tests::plugin_port("bulk", PortKind::Tcp, Some(43241)));

    let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    let find_fwd = |proto: Protocol, guest: u16| {
        native.forwards.iter().find(|f| f.protocol == proto && f.guest_port == guest).copied()
    };

    let user = find_fwd(Protocol::Tcp, 22).expect("user forward");
    assert_eq!(user.host_port, 2222);
    let agent = find_fwd(Protocol::Tcp, GUEST_AGENT_PORT).expect("agent forward");
    let files = find_fwd(Protocol::Tcp, GUEST_FILES_PORT).expect("files forward");
    let appwin = find_fwd(Protocol::Tcp, GUEST_APP_WINDOWS_PORT).expect("app windows forward");
    let remote = find_fwd(Protocol::Udp, REMOTEMAN_PORT).expect("remote view UDP forward");
    let plugin = find_fwd(Protocol::Tcp, 43241).expect("plugin TCP forward");

    // All allocated TCP host ports are distinct and non-zero.
    let tcp_hosts: BTreeSet<u16> =
        [user.host_port, agent.host_port, files.host_port, appwin.host_port, plugin.host_port]
            .into_iter()
            .collect();
    assert_eq!(tcp_hosts.len(), 5);
    assert!(tcp_hosts.iter().all(|&p| p != 0));
    assert_ne!(remote.host_port, 0);

    let net_helper = native.helpers.iter().find(|h| h.kind == NativeHelperKind::Net).unwrap();
    let helper_fwds = flag_values(&net_helper.args, "--hostfwd");
    for fwd in [user, agent, files, appwin, remote, plugin] {
        let token = format!("{}:{}:{}", fwd.protocol.word(), fwd.host_port, fwd.guest_port);
        assert!(helper_fwds.contains(&token.as_str()), "missing {token} in {helper_fwds:?}");
    }
}

#[test]
fn jailed_swtpm_construction_and_fail_closed_when_no_wrapper_available() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.paths.firmware.code_secure = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    let bins = fake_binaries(&scratch);
    let machine = Machine {
        kind: Kind::Plain,
        tpm: true,
        sound: false,
        network_mode: Mode::None,
        ..Machine::new("tpm", "TPM", "/vm/tpm.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);

    // 1. With kosm_helper available -> confined via `swtpm-jail --detached` inside `<run>/tpm/`.
    let with_helper = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    let tpm_dir = plan.run_folder.join(TPM_SUBDIR);
    let expected_sock = tpm_dir.join(TPM_SOCKET);
    let expected_log = tpm_dir.join(SWTPM_LOG);
    let tpm = with_helper.tpm.as_ref().unwrap();
    assert!(tpm.jailed);
    assert_eq!(tpm.program, bins.kosm_helper.clone().unwrap());
    assert_eq!(tpm.socket, expected_sock);
    assert_eq!(tpm.swtpm_log, expected_log);
    assert_eq!(with_helper.tpm_sock.as_ref(), Some(&expected_sock));
    assert_eq!(flag_value(&with_helper.args, "--tpm-socket"), Some(expected_sock.to_str().unwrap()));
    assert_eq!(tpm.args[0], "swtpm-jail");
    assert!(tpm.args.contains(&"--detached".to_owned()));
    assert!(tpm.args.contains(&"--bin".to_owned()));
    assert!(tpm.args.contains(&"--state-dir".to_owned()));
    assert_eq!(flag_value(&tpm.args, "--sock"), Some(expected_sock.to_str().unwrap()));
    assert_eq!(flag_value(&tpm.args, "--log"), Some(expected_log.to_str().unwrap()));
    assert!(tpm.args.contains(&format!("type=unixio,path={}", expected_sock.display())), "{:?}", tpm.args);
    assert!(tpm.args.contains(&format!("file={}", expected_log.display())), "{:?}", tpm.args);
    assert!(tpm.args.contains(&"--".to_owned()));
    assert!(!tpm.args.contains(&"--daemon".to_owned()));

    // 2. Without kosm_helper AND without plan.jail while require_sandbox == true -> FAILS CLOSED!
    let no_helper = NativeVmmBinaries { kosm_helper: None, ..bins };
    let err = NativeVmmLaunchPlan::build(&plan, &machine, &no_helper).unwrap_err();
    assert!(err.0.contains("swtpm") && err.0.contains("Start without a jail"), "{err}");

    // 3. Without kosm_helper, WITH plan.jail configured -> falls back to `guesthouse-jail --tpm`
    //    granting only `<run>/tpm` instead of `<run>`.
    let mut plan_with_jail = plan.clone();
    plan_with_jail.jail = Some(crate::vm_args::QemuJail {
        launcher: PathBuf::from("/p/guesthouse-jail"),
        namespaces: false,
        qemu_sandbox: false,
        sound_socket: None,
        backing_files: Vec::new(),
    });
    let with_jail = NativeVmmLaunchPlan::build(&plan_with_jail, &machine, &no_helper).unwrap();
    let jail_tpm = with_jail.tpm.as_ref().unwrap();
    assert!(jail_tpm.jailed);
    assert_eq!(jail_tpm.program, PathBuf::from("/p/guesthouse-jail"));
    assert!(jail_tpm.args.contains(&"--tpm".to_owned()));
    assert!(jail_tpm.args.contains(&tpm_dir.display().to_string()), "{:?}", jail_tpm.args);
    assert!(!jail_tpm.args.contains(&plan.run_folder.display().to_string()), "{:?}", jail_tpm.args);
    assert!(
        jail_tpm.args.contains(&format!("type=unixio,path={}", expected_sock.display())),
        "{:?}",
        jail_tpm.args
    );
    assert!(!jail_tpm.args.contains(&"--daemon".to_owned()));

    // 4. With start_without_jail == true and no wrapper -> unjailed swtpm directly in `<run>/tpm/`.
    let unjailed_machine = Machine { start_without_jail: true, ..machine };
    let unjailed = NativeVmmLaunchPlan::build(&plan, &unjailed_machine, &no_helper).unwrap();
    let raw_tpm = unjailed.tpm.as_ref().unwrap();
    assert!(!raw_tpm.jailed);
    assert_eq!(raw_tpm.socket, expected_sock);
    assert!(raw_tpm.args.contains(&format!("type=unixio,path={}", expected_sock.display())));
    assert!(!raw_tpm.args.contains(&"--daemon".to_owned()));
}

#[test]
fn vmbus_window_base_matches_cpu_physical_address_width() {
    const GIB: u64 = 1 << 30;
    assert_eq!(window_base_for_phys_bits(39), 256 * GIB);
    assert_eq!(window_base_for_phys_bits(40), 512 * GIB);
    assert_eq!(window_base_for_phys_bits(48), 1024 * GIB);
    assert_eq!(window_base_for_phys_bits(36), 64 * GIB);
    assert_eq!(
        parse_cpuinfo_phys_bits(
            "model name\t: Intel Core\naddress sizes\t: 39 bits physical, 48 bits virtual\n"
        ),
        Some(39)
    );
    assert_eq!(parse_cpuinfo_phys_bits("address sizes\t: 48 bits physical, 48 bits virtual\n"), Some(48));
    assert_eq!(vmbus_mmio_base(), guesthouse_daemon::guest_memory::window_base());
}

#[test]
fn fails_closed_for_only_through_without_dns_and_unsupported_vm_plan_features() {
    use crate::only_through::OnlyThrough;
    use crate::vm_args::{AndroidBoot, AndroidCard, MacosBoot, MacosCard};

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);

    // 1. A machine held to a VPN fails closed without a name server there, or without the
    //    helper that does the holding.
    let plain =
        Machine { kind: Kind::Plain, sound: false, ..Machine::new("vpn", "VPN", "/vm/d.raw", "/vm/v.fd") };
    let mut vpn_plan = VmPlan::new(&context, &plain, Boot::Plain { iso: String::new() }, slots::first(), 0);
    vpn_plan.network.only_through = Some(OnlyThrough { interface: "wg0".into(), ipv6: false });
    for resolver in [None, Some("".to_owned()), Some("nobody".to_owned())] {
        vpn_plan.network.resolver = resolver;
        let err = NativeVmmLaunchPlan::build(&vpn_plan, &plain, &bins).unwrap_err();
        assert!(err.0.contains("wg0") && err.0.contains("DNS server"), "{err}");
    }
    vpn_plan.network.resolver = Some("10.64.0.1".into());
    let no_helper = NativeVmmBinaries { kosm_helper: None, ..bins.clone() };
    let unjailed = Machine { start_without_jail: true, ..plain.clone() };
    let err = NativeVmmLaunchPlan::build(&vpn_plan, &unjailed, &no_helper).unwrap_err();
    assert!(err.0.contains("wg0 as the only way out can't be kept"), "{err}");

    // 2. `Boot::Macos(_)` fails closed.
    let macos_boot = Boot::Macos(MacosBoot {
        opencore: PathBuf::from("/vm/opencore.img"),
        firmware_code: PathBuf::from("/vm/OVMF_CODE.fd"),
        installer: String::new(),
        rom: PathBuf::from("/vm/reims.rom"),
        card: MacosCard::default(),
        home: PathBuf::from("/vm/home"),
    });
    let macos_plan = VmPlan::new(&context, &plain, macos_boot, slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&macos_plan, &plain, &bins).unwrap_err();
    assert!(err.0.contains("macOS"), "{err}");

    // 3. `Boot::Android(_)` fails closed.
    let android_boot = Boot::Android(AndroidBoot {
        data: PathBuf::from("/vm/data.raw"),
        data_base: None,
        card: AndroidCard {
            maker: GpuMaker::Amd,
            render_node: PathBuf::from("/dev/dri/renderD128"),
            nodes: vec![PathBuf::from("/dev/dri/renderD128")],
        },
        cache: PathBuf::from("/vm/cache"),
        play: false,
    });
    let android_plan = VmPlan::new(&context, &plain, android_boot, slots::first(), 0);
    let err = NativeVmmLaunchPlan::build(&android_plan, &plain, &bins).unwrap_err();
    assert!(err.0.contains("Android"), "{err}");
}

#[test]
fn scratch_disk_attaches_as_read_only_virtio_blk_disk_spec_and_ubuntu_ssh_forward_reserves_slot_port() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);

    // 1. Windows GPU-PV with `plan.scratch_disk` attaches read-only virtio-blk `--disk-spec`, as on QEMU.
    let scratch_img = scratch.write("disks/virtio-scratch.img", vec![0u8; 4096]);
    let win = Machine {
        kind: Kind::Windows,
        sound: false,
        ..Machine::new("win-scratch", "Win Scratch", "/vm/win.raw", "/vm/vars.fd")
    };
    let mut win_plan = VmPlan::new(&context, &win, Boot::Gpu, slots::first(), 0);
    win_plan.scratch_disk = Some(scratch_img.display().to_string());
    let win_native = NativeVmmLaunchPlan::build(&win_plan, &win, &bins).unwrap();
    let spec_raw = flag_value(&win_native.args, "--disk-spec").expect("scratch --disk-spec");
    let spec: serde_json::Value = serde_json::from_str(spec_raw).unwrap();
    assert_eq!(spec["path"], scratch_img.display().to_string());
    assert_eq!(spec["read_only"].as_bool(), Some(true));
    assert_eq!(spec["controller"], "virtio-blk");
    assert_eq!(spec["serial"], SCRATCH_DISK_SERIAL);
    // Windows guests get GUEST_AGENT_PORT.
    assert!(win_native.forwards.iter().any(|f| f.guest_port == GUEST_AGENT_PORT));

    // 2. Ubuntu guest on slot 2 reserves `ssh_port(slot 2) -> 22`, skips `GUEST_AGENT_PORT`,
    //    and does not collide with plugin TCP forwards.
    let ubuntu = Machine {
        kind: Kind::Linux,
        sound: false,
        ..Machine::new("ubuntu-ssh", "Ubuntu SSH", "/vm/ubuntu.raw", "/vm/vars.fd")
    };
    let slot = slots::number(2);
    let mut ubuntu_plan = VmPlan::new(
        &context,
        &ubuntu,
        Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::new() }),
        slot,
        0,
    );
    ubuntu_plan.plugin_ports.push(serial_ports::tests::plugin_port("p", PortKind::Tcp, Some(43241)));
    let ubuntu_native = NativeVmmLaunchPlan::build(&ubuntu_plan, &ubuntu, &bins).unwrap();
    let expected_ssh_port = ssh_port(slot);
    assert!(
        ubuntu_native.forwards.contains(&NativeForward {
            protocol: Protocol::Tcp,
            host_port: expected_ssh_port,
            guest_port: 22,
        }),
        "{:?}",
        ubuntu_native.forwards
    );
    assert!(!ubuntu_native.forwards.iter().any(|f| f.guest_port == GUEST_AGENT_PORT));
    let plugin_fwd = ubuntu_native.forwards.iter().find(|f| f.guest_port == 43241).unwrap();
    assert_ne!(plugin_fwd.host_port, expected_ssh_port);

    // Plain non-Ubuntu non-Windows guest emits neither SSH nor GUEST_AGENT_PORT.
    let plain = Machine {
        kind: Kind::Plain,
        sound: false,
        ..Machine::new("plain-nat", "Plain NAT", "/vm/plain.raw", "/vm/vars.fd")
    };
    let plain_plan = VmPlan::new(&context, &plain, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let plain_native = NativeVmmLaunchPlan::build(&plain_plan, &plain, &bins).unwrap();
    assert!(plain_native.forwards.is_empty(), "{:?}", plain_native.forwards);
}

#[test]
fn bwrap_wrapper_isolates_namespaces_binds_paths_and_sets_no_namespaces_for_inner_vmm() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let bins = fake_binaries(&scratch);
    let disk = scratch.path("disk.raw");
    let vars = scratch.path("vars.fd");
    let code = scratch.path("OVMF_CODE.fd");
    let extra_scratch = scratch.path("scratch.raw");
    fs::write(&disk, b"raw").unwrap();
    fs::write(&vars, b"vars").unwrap();
    fs::write(&code, b"code").unwrap();
    fs::write(&extra_scratch, b"scratch").unwrap();

    let machine = Machine {
        kind: Kind::Linux,
        sound: false,
        ..Machine::new("bwrap-test", "Bwrap Test", disk.to_str().unwrap(), vars.to_str().unwrap())
    };
    let mut plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    plan.firmware.code = code.clone();
    plan.scratch_disk = Some(extra_scratch.display().to_string());

    let mut native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
    native.wrap_in_bwrap(Path::new("/usr/bin/bwrap"), &plan.run_folder);

    assert_eq!(native.program, PathBuf::from("/usr/bin/bwrap"));
    assert!(native.args.contains(&"--unshare-user".to_owned()));
    assert!(native.args.contains(&"--unshare-net".to_owned()));
    assert!(native.args.contains(&"--unshare-ipc".to_owned()));
    assert!(native.args.contains(&"--unshare-uts".to_owned()));
    let sep = native.args.iter().position(|a| a == "--").expect("bwrap separator");
    let before = &native.args[..sep];
    let after = &native.args[sep + 1..];
    assert!(before.windows(3).any(|w| w[0] == "--ro-bind-try" && w[1] == code.display().to_string()));
    assert!(before.windows(3).any(|w| w[0] == "--bind-try" && w[1] == disk.display().to_string()));
    assert!(before.windows(3).any(|w| w[0] == "--bind-try" && w[1] == vars.display().to_string()));
    assert!(
        before.windows(3).any(|w| w[0] == "--ro-bind-try" && w[1] == extra_scratch.display().to_string())
    );
    assert!(before.windows(3).any(|w| w[0] == "--bind-try" && w[1] == plan.run_folder.display().to_string()));
    assert_eq!(after[0], bins.vmm.display().to_string());
    assert_eq!(flag_value(after, "--no-namespaces"), Some("1"));
    assert_eq!(flag_value(after, "--require-sandbox"), Some("1"));
}
