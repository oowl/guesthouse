// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

fn mock_gr1x_caps() -> KvmProbeCaps {
    KvmProbeCaps {
        irqchip: true,
        irqfd: true,
        ioeventfd: true,
        user_memory2: true,
        halt_poll: true,
        multi_address_space: 1,
        max_vcpus: 512,
        max_memslots: 509,
        msi_devid: true,
        device_ctrl: true,
        arm_vm_ipa_size: 48,
        arm_psci_0_2: true,
        arm_pmu_v3: true,
        arm_sve: true,
        ..Default::default()
    }
}

fn mock_x86_caps(full_smm: bool) -> KvmProbeCaps {
    KvmProbeCaps {
        irqchip: true,
        irqfd: true,
        ioeventfd: true,
        user_memory2: true,
        adjust_clock: true,
        halt_poll: true,
        x86_smm: full_smm,
        multi_address_space: if full_smm { 2 } else { 1 },
        max_vcpus: 1024,
        max_memslots: 32764,
        device_ctrl: true,
        ..Default::default()
    }
}

fn arm_devs(vgic_v3: ProbeSupport, vgic_its: ProbeSupport, smccc_ctrl: ProbeSupport) -> ArmKvmDeviceProbe {
    ArmKvmDeviceProbe { vgic_v3, vgic_its, smccc_ctrl }
}

fn arm_report(
    page_size: usize,
    caps: KvmProbeCaps,
    devs: ArmKvmDeviceProbe,
    abi: u32,
    apparmor: Option<bool>,
) -> HostProbeReport {
    HostProbeReport::from_parts(
        "aarch64",
        "linux",
        Some("6.14.0-gr1x".into()),
        page_size,
        Some(abi),
        apparmor,
        KvmProbeStatus {
            device_path: KVM_DEVICE_PATH.into(),
            available: true,
            error: None,
            api_version: Some(KVM_API_VERSION_EXPECTED),
            caps: Some(caps),
            arm_devices: Some(devs),
        },
    )
}

#[test]
fn mock_gr1x_aarch64_full_ready_4k_and_64k_pages() {
    let full_devs = ArmKvmDeviceProbe::all(ProbeSupport::Supported);

    let r4k = arm_report(4096, mock_gr1x_caps(), full_devs, 10, Some(false));
    assert!(r4k.verdict.aarch64_kvm_ready);
    assert!(r4k.verdict.aarch64_its_ready);
    assert!(r4k.verdict.aarch64_hyperv_spike_ready);
    assert!(!r4k.verdict.x86_64_kvm_ready);
    assert!(!r4k.verdict.x86_64_smm_ready);
    assert!(r4k.verdict.notes.is_empty(), "unexpected notes: {:?}", r4k.verdict.notes);

    let r64k = arm_report(65536, mock_gr1x_caps(), full_devs, 10, Some(false));
    assert!(r64k.verdict.aarch64_kvm_ready);
    assert!(r64k.verdict.aarch64_its_ready);
    assert!(r64k.verdict.aarch64_hyperv_spike_ready);
    assert!(r64k.verdict.notes.iter().any(|n| n.contains("64 KiB")));

    let legacy = KvmProbeCaps { arm_vm_ipa_size: 0, ..mock_gr1x_caps() };
    let r_legacy = arm_report(4096, legacy, full_devs, 10, Some(false));
    assert!(r_legacy.verdict.aarch64_kvm_ready);
    assert!(r_legacy.verdict.notes.iter().any(|n| n.contains("40-bit")));

    let narrow = KvmProbeCaps { arm_vm_ipa_size: 36, ..mock_gr1x_caps() };
    let r_narrow = arm_report(4096, narrow, full_devs, 10, Some(false));
    assert!(!r_narrow.verdict.aarch64_kvm_ready);
    assert!(!r_narrow.verdict.aarch64_its_ready);
    assert!(!r_narrow.verdict.aarch64_hyperv_spike_ready);
    assert!(r_narrow.verdict.notes.iter().any(|n| n.contains("36-bit")));
}

#[test]
fn mock_gr1x_aarch64_missing_kvm_reports_el2_note() {
    let report = HostProbeReport::from_parts(
        "aarch64",
        "linux",
        Some("6.14.0-gr1x".into()),
        4096,
        Some(6),
        Some(false),
        KvmProbeStatus::unavailable("No such file or directory (os error 2)", None),
    );
    assert!(!report.verdict.aarch64_kvm_ready);
    assert!(!report.verdict.aarch64_its_ready);
    assert!(!report.verdict.aarch64_hyperv_spike_ready);
    assert!(!report.verdict.x86_64_kvm_ready);
    assert!(report.verdict.notes.iter().any(|n| n.contains("EL2") && n.contains("/dev/kvm")));
}

#[test]
fn mock_aarch64_granular_its_and_smccc_verdicts() {
    use ProbeSupport::{Supported as S, Unsupported as U};

    let no_its = arm_report(4096, mock_gr1x_caps(), arm_devs(S, U, S), 10, Some(false));
    assert!(no_its.verdict.aarch64_kvm_ready);
    assert!(!no_its.verdict.aarch64_its_ready);
    assert!(no_its.verdict.aarch64_hyperv_spike_ready);
    assert!(no_its.verdict.notes.iter().any(|n| n.contains("ITS")));

    let no_devid_caps = KvmProbeCaps { msi_devid: false, ..mock_gr1x_caps() };
    let no_devid = arm_report(4096, no_devid_caps, arm_devs(S, S, S), 10, Some(false));
    assert!(no_devid.verdict.aarch64_kvm_ready);
    assert!(!no_devid.verdict.aarch64_its_ready);
    assert!(no_devid.verdict.aarch64_hyperv_spike_ready);

    let no_smccc = arm_report(4096, mock_gr1x_caps(), arm_devs(S, S, U), 10, Some(false));
    assert!(no_smccc.verdict.aarch64_kvm_ready);
    assert!(no_smccc.verdict.aarch64_its_ready);
    assert!(!no_smccc.verdict.aarch64_hyperv_spike_ready);
    assert!(no_smccc.verdict.notes.iter().any(|n| n.contains("SMCCC")));

    let no_vgic3 = arm_report(4096, mock_gr1x_caps(), arm_devs(U, S, S), 10, Some(false));
    assert!(!no_vgic3.verdict.aarch64_kvm_ready);
    assert!(!no_vgic3.verdict.aarch64_its_ready);
    assert!(!no_vgic3.verdict.aarch64_hyperv_spike_ready);
}

#[test]
fn mock_x86_64_smm_landlock_abi_tiers_and_apparmor() {
    let mk = |full_smm: bool, abi: u32, apparmor: Option<bool>| {
        HostProbeReport::from_parts(
            "x86_64",
            "linux",
            Some("6.14.0-x86_64".into()),
            4096,
            Some(abi),
            apparmor,
            KvmProbeStatus {
                device_path: KVM_DEVICE_PATH.into(),
                available: true,
                error: None,
                api_version: Some(KVM_API_VERSION_EXPECTED),
                caps: Some(mock_x86_caps(full_smm)),
                arm_devices: Some(ArmKvmDeviceProbe::not_applicable()),
            },
        )
    };

    let full = mk(true, 10, Some(false));
    assert!(full.verdict.x86_64_kvm_ready);
    assert!(full.verdict.x86_64_smm_ready);
    assert!(!full.verdict.aarch64_kvm_ready);
    assert!(full.verdict.notes.is_empty(), "unexpected notes: {:?}", full.verdict.notes);

    let no_smm = mk(false, 10, Some(false));
    assert!(no_smm.verdict.x86_64_kvm_ready);
    assert!(!no_smm.verdict.x86_64_smm_ready);
    assert!(no_smm.verdict.notes.iter().any(|n| n.contains("SMM")));

    assert!(mk(true, 0, Some(false)).verdict.notes.iter().any(|n| n.contains("ABI 0")));
    assert!(mk(true, 3, Some(false)).verdict.notes.iter().any(|n| n.contains("ABI 3 < 4")));
    assert!(mk(true, 4, Some(false)).verdict.notes.iter().any(|n| n.contains("ABI 4 < 6")));
    assert!(mk(true, 6, Some(false)).verdict.notes.iter().any(|n| n.contains("ABI 6 < 9")));
    assert!(mk(true, 9, Some(false)).verdict.notes.iter().any(|n| n.contains("ABI 9 < 10")));
    assert!(
        mk(true, 10, Some(true))
            .verdict
            .notes
            .iter()
            .any(|n| n.contains("apparmor_restrict_unprivileged_userns"))
    );
}

#[test]
fn markdown_and_json_round_trip() {
    let report =
        arm_report(65536, mock_gr1x_caps(), ArmKvmDeviceProbe::all(ProbeSupport::Supported), 6, Some(true));

    let json = format_json(&report).expect("format_json");
    assert!(json.ends_with('\n'));
    let parsed: HostProbeReport = serde_json::from_str(&json).expect("deserialize report");
    assert_eq!(parsed, report);

    let md = format_markdown(&report);
    assert!(md.ends_with('\n'));
    for needle in [
        "# Guesthouse VMM Host KVM / EL2 Capability Probe",
        "| Architecture | `aarch64` |",
        "64 KiB",
        "| `KVM_CAP_ARM_VM_IPA_SIZE` | `48`-bit |",
        "| `KVM_DEV_TYPE_ARM_VGIC_V3` | `supported` |",
        "| `KVM_DEV_TYPE_ARM_VGIC_ITS` | `supported` |",
        "| `KVM_ARM_VM_SMCCC_CTRL` | `supported` |",
        "| `aarch64_kvm_ready` | READY |",
        "| `aarch64_its_ready` | READY |",
        "| `aarch64_hyperv_spike_ready` | READY |",
        "apparmor_restrict_unprivileged_userns",
    ] {
        assert!(md.contains(needle), "missing markdown fragment '{needle}'");
    }
}

#[test]
fn live_run_probe_cli_succeeds_in_markdown_and_json() {
    let md = run_probe_cli(false).expect("run_probe_cli(false) must succeed even without KVM");
    assert!(md.contains("# Guesthouse VMM Host KVM / EL2 Capability Probe"));
    assert!(md.contains("## Readiness Verdict"));
    assert!(md.ends_with('\n'));

    let json = run_probe_cli(true).expect("run_probe_cli(true) must succeed even without KVM");
    assert!(json.ends_with('\n'));
    let parsed: HostProbeReport = serde_json::from_str(&json).expect("parse live JSON report");
    assert_eq!(parsed.arch, std::env::consts::ARCH);
    assert_eq!(parsed.os, std::env::consts::OS);
    assert_eq!(parsed.host_page_size, crate::os::host_page_size());
    assert_eq!(parsed.kvm.device_path, KVM_DEVICE_PATH);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(parsed.kvm.arm_devices, Some(ArmKvmDeviceProbe::not_applicable()));
}

#[test]
fn kvm_create_vm_failure_marks_targets_not_ready() {
    let x86 = HostProbeReport::from_parts(
        "x86_64",
        "linux",
        Some("6.14.0-x86_64".into()),
        4096,
        Some(10),
        Some(false),
        KvmProbeStatus {
            device_path: KVM_DEVICE_PATH.into(),
            available: true,
            error: Some("KVM_CREATE_VM failed: Permission denied (os error 13)".into()),
            api_version: Some(KVM_API_VERSION_EXPECTED),
            caps: Some(mock_x86_caps(true)),
            arm_devices: Some(ArmKvmDeviceProbe::not_applicable()),
        },
    );
    assert!(!x86.verdict.x86_64_kvm_ready);
    assert!(!x86.verdict.x86_64_smm_ready);
    assert!(!x86.verdict.aarch64_kvm_ready);
    assert!(!x86.verdict.aarch64_its_ready);
    assert!(!x86.verdict.aarch64_hyperv_spike_ready);
    assert!(x86.verdict.notes.iter().any(|n| n.contains("KVM_CREATE_VM failed")));
    assert!(!x86.verdict.notes.iter().any(|n| n.contains("Non-fatal")));

    let arm = HostProbeReport::from_parts(
        "aarch64",
        "linux",
        Some("6.14.0-gr1x".into()),
        4096,
        Some(10),
        Some(false),
        KvmProbeStatus {
            device_path: KVM_DEVICE_PATH.into(),
            available: true,
            error: Some("KVM_CREATE_VM failed: Invalid argument (os error 22)".into()),
            api_version: Some(KVM_API_VERSION_EXPECTED),
            caps: Some(mock_gr1x_caps()),
            arm_devices: Some(ArmKvmDeviceProbe::unknown()),
        },
    );
    assert!(!arm.verdict.aarch64_kvm_ready);
    assert!(!arm.verdict.aarch64_its_ready);
    assert!(!arm.verdict.aarch64_hyperv_spike_ready);
    assert!(!arm.verdict.x86_64_kvm_ready);
    assert!(!arm.verdict.x86_64_smm_ready);
    assert!(arm.verdict.notes.iter().any(|n| n.contains("KVM_CREATE_VM failed")));
    assert!(!arm.verdict.notes.iter().any(|n| n.contains("Non-fatal")));
}

#[test]
fn uapi_constants_and_helpers_match_linux_headers() {
    assert_eq!(KVM_API_VERSION_EXPECTED, 12);
    assert_eq!(KVM_CREATE_DEVICE_TEST, 1);
    assert_eq!(KVM_DEV_TYPE_ARM_VGIC_V3, 7);
    assert_eq!(KVM_DEV_TYPE_ARM_VGIC_ITS, 8);
    assert_eq!(KVM_ARM_VM_SMCCC_CTRL, 0);
    assert_eq!(KVM_ARM_VM_SMCCC_FILTER, 0);
    assert_eq!(encode_kvm_iowr(0xe0, 12), 0xC00C_AEE0);
    assert_eq!(parse_sysctl_bool("1\n"), Some(true));
    assert_eq!(parse_sysctl_bool("0"), Some(false));
    assert_eq!(parse_sysctl_bool(" "), None);
    assert_eq!(parse_sysctl_bool("2"), None);
}
