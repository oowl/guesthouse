// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host KVM / EL2 / IPA / GICv3-ITS / SMCCC / Landlock capability probe (`--probe-kvm`, M6).
//!
//! Produces deterministic Markdown and JSON host capability reports for `guesthouse-vmm --probe-kvm`
//! and `guesthouse-vmm --probe-kvm-json`, covering Linux `aarch64` GR1X/N1X readiness (EL2
//! `/dev/kvm`, dynamic IPA width, in-kernel vGICv3, GICv3 ITS + `KVM_CAP_MSI_DEVID`, and
//! `KVM_ARM_VM_SMCCC_CTRL` hypercall filtering) and Linux confinement diagnostics (Landlock ABI
//! tiers and AppArmor unprivileged user namespace restrictions).

#![deny(unsafe_op_in_unsafe_fn)]

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Default Linux KVM character device path.
pub const KVM_DEVICE_PATH: &str = "/dev/kvm";

/// Expected Linux KVM UAPI version (`KVM_API_VERSION`).
pub const KVM_API_VERSION_EXPECTED: i32 = 12;

/// Minimum effective ARM64 IPA width in bits required by `guesthouse-vmm`.
pub const MIN_ARM64_IPA_BITS: u32 = 40;

/// Linux UAPI `KVM_CREATE_DEVICE_TEST` flag (`uapi/linux/kvm.h`).
pub const KVM_CREATE_DEVICE_TEST: u32 = 1;

/// Linux UAPI `KVM_DEV_TYPE_ARM_VGIC_V3` (`uapi/linux/kvm.h`).
pub const KVM_DEV_TYPE_ARM_VGIC_V3: u32 = 7;

/// Linux UAPI `KVM_DEV_TYPE_ARM_VGIC_ITS` (`uapi/linux/kvm.h`).
pub const KVM_DEV_TYPE_ARM_VGIC_ITS: u32 = 8;

/// Linux UAPI `KVM_ARM_VM_SMCCC_CTRL` VM attribute group (`arch/arm64/include/uapi/asm/kvm.h`).
pub const KVM_ARM_VM_SMCCC_CTRL: u32 = 0;

/// Linux UAPI `KVM_ARM_VM_SMCCC_FILTER` attribute within [`KVM_ARM_VM_SMCCC_CTRL`].
pub const KVM_ARM_VM_SMCCC_FILTER: u64 = 0;

/// Encode a Linux `_IOWR(KVMIO, nr, size)` ioctl request number (`asm-generic/ioctl.h`).
#[inline]
pub const fn encode_kvm_iowr(nr: u32, size: u32) -> u32 {
    const KVMIO: u32 = 0xAE;
    const IOC_READ_WRITE: u32 = 3;
    (IOC_READ_WRITE << 30) | (size << 16) | (KVMIO << 8) | nr
}

/// Support state for an optional or architecture-specific kernel KVM device or attribute.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeSupport {
    /// Device or attribute probe succeeded on the host kernel.
    Supported,
    /// Host kernel explicitly reported the device or attribute as unsupported.
    Unsupported,
    /// Probe does not apply on this architecture or OS (e.g. ARM64 GICv3 on `x86_64`).
    #[default]
    NotApplicable,
    /// Probe could not be completed (e.g. VM creation failed or unexpected OS error).
    Unknown,
}

impl ProbeSupport {
    /// Short lowercase display label for Markdown reports and diagnostics.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Unsupported => "unsupported",
            Self::NotApplicable => "not_applicable",
            Self::Unknown => "unknown",
        }
    }
}

/// Serializable snapshot of host KVM capabilities mirroring [`crate::hypervisor::kvm::KvmCaps`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvmProbeCaps {
    pub irqchip: bool,
    pub irqfd: bool,
    pub ioeventfd: bool,
    pub user_memory2: bool,
    pub adjust_clock: bool,
    pub halt_poll: bool,
    pub x86_smm: bool,
    pub multi_address_space: u32,
    pub max_vcpus: u32,
    pub max_memslots: u32,
    pub msi_devid: bool,
    pub device_ctrl: bool,
    pub arm_vm_ipa_size: u32,
    pub arm_psci_0_2: bool,
    pub arm_pmu_v3: bool,
    pub arm_sve: bool,
}

impl KvmProbeCaps {
    /// Whether the host supports full `x86_64` SMM (`x86_smm` + `multi_address_space >= 2`).
    #[inline]
    pub const fn supports_full_smm(&self) -> bool {
        self.x86_smm && self.multi_address_space >= 2
    }

    /// Effective ARM64 guest IPA width in bits (`0` maps to Linux KVM's legacy 40-bit default).
    #[inline]
    pub const fn effective_arm_ipa_bits(&self) -> u32 {
        if self.arm_vm_ipa_size == 0 { MIN_ARM64_IPA_BITS } else { self.arm_vm_ipa_size }
    }
}

#[cfg(target_os = "linux")]
impl From<crate::hypervisor::kvm::KvmCaps> for KvmProbeCaps {
    fn from(c: crate::hypervisor::kvm::KvmCaps) -> Self {
        Self {
            irqchip: c.irqchip,
            irqfd: c.irqfd,
            ioeventfd: c.ioeventfd,
            user_memory2: c.user_memory2,
            adjust_clock: c.adjust_clock,
            halt_poll: c.halt_poll,
            x86_smm: c.x86_smm,
            multi_address_space: c.multi_address_space,
            max_vcpus: c.max_vcpus,
            max_memslots: c.max_memslots,
            msi_devid: c.msi_devid,
            device_ctrl: c.device_ctrl,
            arm_vm_ipa_size: c.arm_vm_ipa_size,
            arm_psci_0_2: c.arm_psci_0_2,
            arm_pmu_v3: c.arm_pmu_v3,
            arm_sve: c.arm_sve,
        }
    }
}

/// ARM64 KVM in-kernel device and VM attribute probe results.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmKvmDeviceProbe {
    /// `KVM_DEV_TYPE_ARM_VGIC_V3` (`KVM_CREATE_DEVICE_TEST`).
    pub vgic_v3: ProbeSupport,
    /// `KVM_DEV_TYPE_ARM_VGIC_ITS` (`KVM_CREATE_DEVICE_TEST`).
    pub vgic_its: ProbeSupport,
    /// `KVM_ARM_VM_SMCCC_CTRL` / `KVM_ARM_VM_SMCCC_FILTER` (`KVM_HAS_DEVICE_ATTR`).
    pub smccc_ctrl: ProbeSupport,
}

impl ArmKvmDeviceProbe {
    /// Populate all ARM64 device probes with `status`.
    #[inline]
    pub const fn all(status: ProbeSupport) -> Self {
        Self { vgic_v3: status, vgic_its: status, smccc_ctrl: status }
    }

    /// All ARM64 device probes marked [`ProbeSupport::NotApplicable`] (e.g. on `x86_64`).
    #[inline]
    pub const fn not_applicable() -> Self {
        Self::all(ProbeSupport::NotApplicable)
    }

    /// All ARM64 device probes marked [`ProbeSupport::Unknown`].
    #[inline]
    pub const fn unknown() -> Self {
        Self::all(ProbeSupport::Unknown)
    }
}

/// Status of `/dev/kvm` availability, API version, capabilities, and ARM64 devices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvmProbeStatus {
    /// KVM device node path (`"/dev/kvm"`).
    pub device_path: String,
    /// Whether `/dev/kvm` could be opened and queried.
    pub available: bool,
    /// Error message when `/dev/kvm` or VM probing failed.
    pub error: Option<String>,
    /// Result of `KVM_GET_API_VERSION` when `/dev/kvm` was opened.
    pub api_version: Option<i32>,
    /// Probed KVM capabilities when `/dev/kvm` is available.
    pub caps: Option<KvmProbeCaps>,
    /// ARM64 KVM device and SMCCC filter probe results (`NotApplicable` on `x86_64`).
    pub arm_devices: Option<ArmKvmDeviceProbe>,
}

impl KvmProbeStatus {
    /// Build a [`KvmProbeStatus`] representing an unavailable `/dev/kvm` device.
    pub fn unavailable(error: impl Into<String>, arm_devices: Option<ArmKvmDeviceProbe>) -> Self {
        Self {
            device_path: KVM_DEVICE_PATH.to_string(),
            available: false,
            error: Some(error.into()),
            api_version: None,
            caps: None,
            arm_devices,
        }
    }
}

/// High-level host readiness verdict derived from a [`HostProbeReport`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeVerdict {
    /// Host is ready to run `guesthouse-vmm` on Linux `x86_64` KVM.
    pub x86_64_kvm_ready: bool,
    /// Host supports full `x86_64` SMM (`x86_smm` and `multi_address_space >= 2`).
    pub x86_64_smm_ready: bool,
    /// Host is ready to run `guesthouse-vmm` on Linux `aarch64` KVM (vGICv3, PSCI 0.2+, IPA >= 40).
    pub aarch64_kvm_ready: bool,
    /// Host supports ARM64 GICv3 ITS (`vgic_its == Supported` and `KVM_CAP_MSI_DEVID`).
    pub aarch64_its_ready: bool,
    /// Host supports ARM64 SMCCC hypercall filtering (`KVM_ARM_VM_SMCCC_CTRL`) for Hyper-V spike.
    pub aarch64_hyperv_spike_ready: bool,
    /// Actionable host readiness notes and warnings.
    pub notes: Vec<String>,
}

/// Complete host capability probe report for `--probe-kvm` / `--probe-kvm-json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProbeReport {
    /// Host CPU architecture (`std::env::consts::ARCH`).
    pub arch: String,
    /// Host operating system (`std::env::consts::OS`).
    pub os: String,
    /// Linux kernel release string from `/proc/sys/kernel/osrelease`, if readable.
    pub kernel_release: Option<String>,
    /// Runtime host virtual memory page size in bytes (`crate::os::host_page_size()`).
    pub host_page_size: usize,
    /// Host Linux Landlock ABI version (`Some(0)` if unavailable on Linux; `None` on non-Linux).
    pub landlock_abi: Option<u32>,
    /// Value of `/proc/sys/kernel/apparmor_restrict_unprivileged_userns` (`Some(true)` when `1`).
    pub apparmor_restrict_unprivileged_userns: Option<bool>,
    /// KVM device, capability, and ARM64 device probe results.
    pub kvm: KvmProbeStatus,
    /// Derived host readiness verdict and actionable notes.
    pub verdict: ProbeVerdict,
}

impl HostProbeReport {
    /// Construct a [`HostProbeReport`] from explicit host probe components and compute its verdict.
    pub fn from_parts(
        arch: impl Into<String>,
        os: impl Into<String>,
        kernel_release: Option<String>,
        host_page_size: usize,
        landlock_abi: Option<u32>,
        apparmor_restrict_unprivileged_userns: Option<bool>,
        kvm: KvmProbeStatus,
    ) -> Self {
        let mut report = Self {
            arch: arch.into(),
            os: os.into(),
            kernel_release,
            host_page_size,
            landlock_abi,
            apparmor_restrict_unprivileged_userns,
            kvm,
            verdict: ProbeVerdict::default(),
        };
        evaluate_verdict(&mut report);
        report
    }
}

/// Recompute [`HostProbeReport::verdict`] deterministically from the probed host fields.
pub fn evaluate_verdict(report: &mut HostProbeReport) {
    let mut verdict = ProbeVerdict::default();

    if report.os != "linux" {
        verdict.notes.push(format!(
            "Host OS '{}' is not Linux; KVM probing is only applicable on Linux hosts.",
            report.os
        ));
    } else if !report.kvm.available {
        let detail = report.kvm.error.as_deref().unwrap_or("unavailable");
        if report.arch == "aarch64" {
            verdict.notes.push(format!(
                "KVM device {} is unavailable on aarch64 ({detail}): host kernel likely booted at \
                 EL1 instead of EL2 (no VHE/nVHE HYP mode), kvm module is absent, or permissions \
                 deny access. Check UEFI virtualization settings and kernel EL2/HYP boot logs.",
                report.kvm.device_path
            ));
        } else {
            verdict.notes.push(format!(
                "KVM device {} is unavailable ({detail}): verify hardware virtualization \
                 (VT-x/AMD-V), loaded kvm kernel module, and device permissions.",
                report.kvm.device_path
            ));
        }
    } else if report.kvm.api_version != Some(KVM_API_VERSION_EXPECTED) {
        verdict.notes.push(format!(
            "Unexpected KVM API version {:?} (expected {KVM_API_VERSION_EXPECTED}).",
            report.kvm.api_version
        ));
    } else if let Some(err) = report.kvm.error.as_deref() {
        verdict.notes.push(format!(
            "KVM VM probe failed ({err}): cannot create a KVM VM on this host; marking target \
             NOT READY."
        ));
    } else if let Some(caps) = report.kvm.caps {
        match report.arch.as_str() {
            "x86_64" => evaluate_x86_64_verdict(&caps, &mut verdict),
            "aarch64" => evaluate_aarch64_verdict(&caps, report.kvm.arm_devices, &mut verdict),
            other => verdict.notes.push(format!(
                "Linux KVM host architecture '{other}' is not a supported guesthouse-vmm target."
            )),
        }
    } else {
        verdict.notes.push("KVM opened without capability snapshot; cannot confirm readiness.".into());
    }

    if report.host_page_size == 65536 {
        verdict.notes.push(
            "Host uses 64 KiB pages (65536 bytes): guest RAM memslots, BAR mappings, and DMA \
             allocations must remain 64 KiB-aligned for KVM stage-2 mapping compatibility."
                .into(),
        );
    } else if report.host_page_size != 4096 {
        verdict.notes.push(format!(
            "Non-4 KiB host page size ({}): ensure guest RAM memslots and shared buffers align \
             to the host page size.",
            format_page_size(report.host_page_size)
        ));
    }

    if let Some(abi) = report.landlock_abi {
        match abi {
            0 => verdict.notes.push(
                "Landlock is unavailable (ABI 0): strict VMM filesystem and network confinement \
                 cannot be enforced (enable Landlock in kernel config / lsm=)."
                    .into(),
            ),
            1..=3 => verdict.notes.push(format!(
                "Landlock ABI {abi} < 4: lacks TCP network confinement; --require-sandbox 1 \
                 requires Landlock ABI >= 4."
            )),
            4..=5 => verdict.notes.push(format!(
                "Landlock ABI {abi} < 6: lacks abstract Unix socket and signal scopes (ABI 6), \
                 Unix socket path resolution (ABI 9), and UDP port confinement (ABI 10)."
            )),
            6..=8 => verdict.notes.push(format!(
                "Landlock ABI {abi} < 9: lacks Unix socket path resolution (ABI 9) and UDP port \
                 confinement (ABI 10)."
            )),
            9 => verdict.notes.push("Landlock ABI 9 < 10: lacks UDP port confinement (ABI 10).".into()),
            _ => {}
        }
    }

    if report.apparmor_restrict_unprivileged_userns == Some(true) {
        verdict.notes.push(
            "kernel.apparmor_restrict_unprivileged_userns=1 is enabled (Ubuntu AppArmor policy): \
             unprivileged user namespace isolation is skipped for unconfined processes; Landlock \
             + vmm_strict seccomp confinement still enforces fail-closed."
                .into(),
        );
    }

    report.verdict = verdict;
}

fn evaluate_x86_64_verdict(caps: &KvmProbeCaps, verdict: &mut ProbeVerdict) {
    if !caps.irqchip {
        verdict.notes.push("Missing KVM_CAP_IRQCHIP (in-kernel LAPIC/IOAPIC/PIC required).".into());
    }
    if !caps.irqfd {
        verdict.notes.push("Missing KVM_CAP_IRQFD (eventfd interrupt delivery required).".into());
    }
    if !caps.ioeventfd {
        verdict.notes.push("Missing KVM_CAP_IOEVENTFD (eventfd MMIO/PIO doorbell required).".into());
    }
    verdict.x86_64_kvm_ready = caps.irqchip && caps.irqfd && caps.ioeventfd;
    verdict.x86_64_smm_ready = verdict.x86_64_kvm_ready && caps.supports_full_smm();
    if verdict.x86_64_kvm_ready && !verdict.x86_64_smm_ready {
        verdict.notes.push(format!(
            "x86_64 full SMM is unavailable (x86_smm={}, multi_address_space={}; requires \
             x86_smm=true and multi_address_space>=2 for OVMF Secure Boot).",
            caps.x86_smm, caps.multi_address_space
        ));
    }
}

fn evaluate_aarch64_verdict(
    caps: &KvmProbeCaps,
    arm_devices: Option<ArmKvmDeviceProbe>,
    verdict: &mut ProbeVerdict,
) {
    let devices = arm_devices.unwrap_or_else(ArmKvmDeviceProbe::unknown);
    let effective_ipa = caps.effective_arm_ipa_bits();

    if !caps.irqfd {
        verdict.notes.push("Missing KVM_CAP_IRQFD (eventfd interrupt delivery required).".into());
    }
    if !caps.ioeventfd {
        verdict.notes.push("Missing KVM_CAP_IOEVENTFD (eventfd MMIO doorbell required).".into());
    }
    if !caps.device_ctrl {
        verdict.notes.push("Missing KVM_CAP_DEVICE_CTRL (required for ARM64 vGICv3/ITS).".into());
    }
    if devices.vgic_v3 != ProbeSupport::Supported {
        verdict.notes.push(format!(
            "ARM64 KVM vGICv3 probe is '{}': in-kernel GICv3 is required for guesthouse-vmm aarch64.",
            devices.vgic_v3.as_str()
        ));
    }
    if !caps.arm_psci_0_2 {
        verdict.notes.push("Missing KVM_CAP_ARM_PSCI_0_2 (in-kernel PSCI 0.2+ required).".into());
    }
    if effective_ipa < MIN_ARM64_IPA_BITS {
        verdict.notes.push(format!(
            "ARM64 KVM IPA width is {effective_ipa}-bit (< {MIN_ARM64_IPA_BITS}-bit minimum)."
        ));
    } else if caps.arm_vm_ipa_size == 0 {
        verdict.notes.push(
            "KVM_CAP_ARM_VM_IPA_SIZE reported 0 (legacy fixed 40-bit / 1 TiB IPA space); \
             dynamic IPA sizing is unavailable."
                .into(),
        );
    } else if caps.arm_vm_ipa_size < 48 {
        verdict.notes.push(format!(
            "ARM64 KVM max IPA width is {}-bit (dynamic IPA enabled; high PCI MMIO window must \
             stay below {} GiB).",
            caps.arm_vm_ipa_size,
            1u64 << (caps.arm_vm_ipa_size - 30)
        ));
    }

    verdict.aarch64_kvm_ready = caps.irqfd
        && caps.ioeventfd
        && caps.device_ctrl
        && devices.vgic_v3 == ProbeSupport::Supported
        && caps.arm_psci_0_2
        && effective_ipa >= MIN_ARM64_IPA_BITS;

    verdict.aarch64_its_ready =
        verdict.aarch64_kvm_ready && devices.vgic_its == ProbeSupport::Supported && caps.msi_devid;
    if verdict.aarch64_kvm_ready && !verdict.aarch64_its_ready {
        verdict.notes.push(format!(
            "ARM64 GICv3 ITS MSI-X is unavailable (vgic_its={}, msi_devid={}): PCIe MSI-X \
             requires both KVM_DEV_TYPE_ARM_VGIC_ITS and KVM_CAP_MSI_DEVID.",
            devices.vgic_its.as_str(),
            caps.msi_devid
        ));
    }

    verdict.aarch64_hyperv_spike_ready =
        verdict.aarch64_kvm_ready && devices.smccc_ctrl == ProbeSupport::Supported;
    if verdict.aarch64_kvm_ready && !verdict.aarch64_hyperv_spike_ready {
        verdict.notes.push(format!(
            "ARM64 KVM SMCCC hypercall filter (KVM_ARM_VM_SMCCC_CTRL) is '{}': required for \
             userspace Hyper-V/SMCCC hypercall interception (M7 spike).",
            devices.smccc_ctrl.as_str()
        ));
    }
}

/// Format a [`HostProbeReport`] as pretty-printed JSON with a trailing newline.
pub fn format_json(report: &HostProbeReport) -> Result<String, String> {
    let mut out =
        serde_json::to_string_pretty(report).map_err(|err| format!("serialize host probe report: {err}"))?;
    out.push('\n');
    Ok(out)
}

/// Format a [`HostProbeReport`] as a deterministic Markdown capability table, verdict, and notes.
pub fn format_markdown(report: &HostProbeReport) -> String {
    let mut out = String::with_capacity(2048);

    let _ = writeln!(out, "# Guesthouse VMM Host KVM / EL2 Capability Probe\n");
    let _ = writeln!(out, "## Host Environment\n\n| Property | Value |\n| --- | --- |");
    let _ = writeln!(out, "| Architecture | `{}` |", report.arch);
    let _ = writeln!(out, "| Operating System | `{}` |", report.os);
    let kernel = report.kernel_release.as_deref().map_or_else(|| "n/a".into(), |r| format!("`{r}`"));
    let _ = writeln!(out, "| Kernel Release | {kernel} |");
    let _ = writeln!(out, "| Host Page Size | {} |", format_page_size(report.host_page_size));
    let landlock = match report.landlock_abi {
        Some(0) => "unavailable (`0`)".into(),
        Some(abi) => format!("`ABI {abi}`"),
        None => "n/a".into(),
    };
    let _ = writeln!(out, "| Landlock ABI | {landlock} |");
    let apparmor = match report.apparmor_restrict_unprivileged_userns {
        Some(true) => "enabled (`1`)",
        Some(false) => "disabled (`0`)",
        None => "n/a",
    };
    let _ = writeln!(out, "| AppArmor Restrict Unprivileged UserNS | {apparmor} |");

    let _ = writeln!(out, "\n## KVM Capabilities\n\n| Capability | Value |\n| --- | --- |");
    let _ = writeln!(out, "| Device Path | `{}` |", report.kvm.device_path);
    let _ = writeln!(out, "| `/dev/kvm` Available | {} |", yn(report.kvm.available));
    let api = report.kvm.api_version.map_or_else(|| "n/a".into(), |v| format!("`{v}`"));
    let _ = writeln!(out, "| KVM API Version | {api} |");
    if let Some(err) = report.kvm.error.as_deref() {
        let _ = writeln!(out, "| Probe Error | `{err}` |");
    }

    if let Some(caps) = report.kvm.caps {
        let ipa_display = if report.arch == "aarch64" {
            if caps.arm_vm_ipa_size == 0 {
                format!("`0` (effective `{}`-bit legacy)", caps.effective_arm_ipa_bits())
            } else {
                format!("`{}`-bit", caps.arm_vm_ipa_size)
            }
        } else {
            format!("`{}`", caps.arm_vm_ipa_size)
        };
        for (name, val) in [
            ("KVM_CAP_IRQCHIP", yn(caps.irqchip).to_string()),
            ("KVM_CAP_IRQFD", yn(caps.irqfd).to_string()),
            ("KVM_CAP_IOEVENTFD", yn(caps.ioeventfd).to_string()),
            ("KVM_CAP_USER_MEMORY2", yn(caps.user_memory2).to_string()),
            ("KVM_CAP_ADJUST_CLOCK", yn(caps.adjust_clock).to_string()),
            ("KVM_CAP_HALT_POLL", yn(caps.halt_poll).to_string()),
            ("KVM_CAP_X86_SMM", yn(caps.x86_smm).to_string()),
            ("KVM_CAP_MULTI_ADDRESS_SPACE", format!("`{}`", caps.multi_address_space)),
            ("KVM_CAP_MAX_VCPUS", format!("`{}`", caps.max_vcpus)),
            ("KVM_CAP_NR_MEMSLOTS", format!("`{}`", caps.max_memslots)),
            ("KVM_CAP_MSI_DEVID", yn(caps.msi_devid).to_string()),
            ("KVM_CAP_DEVICE_CTRL", yn(caps.device_ctrl).to_string()),
            ("KVM_CAP_ARM_VM_IPA_SIZE", ipa_display),
            ("KVM_CAP_ARM_PSCI_0_2", yn(caps.arm_psci_0_2).to_string()),
            ("KVM_CAP_ARM_PMU_V3", yn(caps.arm_pmu_v3).to_string()),
            ("KVM_CAP_ARM_SVE", yn(caps.arm_sve).to_string()),
        ] {
            let _ = writeln!(out, "| `{name}` | {val} |");
        }
    }

    if let Some(arm) = report.kvm.arm_devices {
        let _ = writeln!(out, "| `KVM_DEV_TYPE_ARM_VGIC_V3` | `{}` |", arm.vgic_v3.as_str());
        let _ = writeln!(out, "| `KVM_DEV_TYPE_ARM_VGIC_ITS` | `{}` |", arm.vgic_its.as_str());
        let _ = writeln!(out, "| `KVM_ARM_VM_SMCCC_CTRL` | `{}` |", arm.smccc_ctrl.as_str());
    }

    let _ = writeln!(out, "\n## Readiness Verdict\n\n| Target | Status |\n| --- | --- |");
    for (name, ready) in [
        ("x86_64_kvm_ready", report.verdict.x86_64_kvm_ready),
        ("x86_64_smm_ready", report.verdict.x86_64_smm_ready),
        ("aarch64_kvm_ready", report.verdict.aarch64_kvm_ready),
        ("aarch64_its_ready", report.verdict.aarch64_its_ready),
        ("aarch64_hyperv_spike_ready", report.verdict.aarch64_hyperv_spike_ready),
    ] {
        let _ = writeln!(out, "| `{name}` | {} |", ready_label(ready));
    }

    let _ = writeln!(out, "\n## Notes\n");
    if report.verdict.notes.is_empty() {
        let _ = writeln!(out, "- None (all probed host capabilities meet target requirements).");
    } else {
        for note in &report.verdict.notes {
            let _ = writeln!(out, "- {note}");
        }
    }
    out
}

const fn yn(val: bool) -> &'static str {
    if val { "yes" } else { "no" }
}

const fn ready_label(ready: bool) -> &'static str {
    if ready { "READY" } else { "NOT READY" }
}

fn format_page_size(bytes: usize) -> String {
    if bytes >= 1024 && bytes.is_multiple_of(1024) {
        format!("`{bytes}` bytes ({} KiB)", bytes / 1024)
    } else {
        format!("`{bytes}` bytes")
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_sysctl_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn read_trimmed_file(path: &str) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Probe the live host environment, confinement support, and `/dev/kvm` capabilities without
/// mutating persistent host state. Always returns a structured [`HostProbeReport`], even when
/// `/dev/kvm` is absent or inaccessible.
pub fn probe_host() -> HostProbeReport {
    #[cfg(target_os = "linux")]
    let kernel_release = read_trimmed_file("/proc/sys/kernel/osrelease");
    #[cfg(not(target_os = "linux"))]
    let kernel_release = None;

    #[cfg(target_os = "linux")]
    let landlock_abi = Some(guesthouse_jail::landlock::abi());
    #[cfg(not(target_os = "linux"))]
    let landlock_abi = None;

    #[cfg(target_os = "linux")]
    let apparmor = read_trimmed_file("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
        .as_deref()
        .and_then(parse_sysctl_bool);
    #[cfg(not(target_os = "linux"))]
    let apparmor = None;

    HostProbeReport::from_parts(
        std::env::consts::ARCH,
        std::env::consts::OS,
        kernel_release,
        crate::os::host_page_size(),
        landlock_abi,
        apparmor,
        probe_kvm(),
    )
}

#[cfg(target_os = "linux")]
fn probe_kvm() -> KvmProbeStatus {
    use std::io;

    use kvm_ioctls::Kvm;

    use crate::hypervisor::kvm::KvmCaps;

    #[cfg(target_arch = "aarch64")]
    let unavailable_arm_devices = None;
    #[cfg(not(target_arch = "aarch64"))]
    let unavailable_arm_devices = Some(ArmKvmDeviceProbe::not_applicable());

    let kvm = match Kvm::new() {
        Ok(kvm) => kvm,
        Err(err) => {
            return KvmProbeStatus::unavailable(
                io::Error::from_raw_os_error(err.errno()).to_string(),
                unavailable_arm_devices,
            );
        }
    };

    let api_version = kvm.get_api_version();
    if api_version < 0 {
        return KvmProbeStatus::unavailable(
            format!("KVM_GET_API_VERSION failed: {}", io::Error::last_os_error()),
            unavailable_arm_devices,
        );
    }

    let mut caps = KvmCaps::query(&kvm);

    #[cfg(target_arch = "aarch64")]
    let vm_res = if (32..=52).contains(&caps.arm_vm_ipa_size) {
        kvm.create_vm_with_type(u64::from(caps.arm_vm_ipa_size)).or_else(|_| kvm.create_vm())
    } else {
        kvm.create_vm()
    };
    #[cfg(not(target_arch = "aarch64"))]
    let vm_res = kvm.create_vm();

    let (error, arm_devices) = match vm_res {
        Ok(vm_fd) => {
            caps = KvmCaps::query_with_vm(&kvm, &vm_fd);
            #[cfg(target_arch = "aarch64")]
            let arm = {
                let arm = probe_arm_kvm_devices(&vm_fd, caps.device_ctrl);
                // Linux KVM only reports `KVM_CAP_MSI_DEVID` on aarch64 after an actual
                // `KVM_DEV_TYPE_ARM_VGIC_ITS` device is instantiated on the VM (`TEST` is not enough).
                if !caps.msi_devid && arm.vgic_its == ProbeSupport::Supported {
                    caps.msi_devid = probe_arm_its_msi_devid(&vm_fd);
                }
                Some(arm)
            };
            #[cfg(not(target_arch = "aarch64"))]
            let arm = Some(ArmKvmDeviceProbe::not_applicable());
            (None, arm)
        }
        Err(err) => {
            #[cfg(target_arch = "aarch64")]
            let arm = Some(ArmKvmDeviceProbe::unknown());
            #[cfg(not(target_arch = "aarch64"))]
            let arm = Some(ArmKvmDeviceProbe::not_applicable());
            (Some(format!("KVM_CREATE_VM failed: {}", io::Error::from_raw_os_error(err.errno()))), arm)
        }
    };

    KvmProbeStatus {
        device_path: KVM_DEVICE_PATH.to_string(),
        available: true,
        error,
        api_version: Some(api_version),
        caps: Some(KvmProbeCaps::from(caps)),
        arm_devices,
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_kvm() -> KvmProbeStatus {
    KvmProbeStatus::unavailable(
        format!("KVM is not available on {}", std::env::consts::OS),
        Some(ArmKvmDeviceProbe::not_applicable()),
    )
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const KVM_CREATE_DEVICE_IOCTL: libc::Ioctl =
    encode_kvm_iowr(0xe0, core::mem::size_of::<kvm_bindings::kvm_create_device>() as u32) as libc::Ioctl;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn probe_arm_kvm_devices(vm_fd: &kvm_ioctls::VmFd, device_ctrl: bool) -> ArmKvmDeviceProbe {
    let (vgic_v3, vgic_its) = if device_ctrl {
        (
            probe_kvm_device_test(vm_fd, KVM_DEV_TYPE_ARM_VGIC_V3),
            probe_kvm_device_test(vm_fd, KVM_DEV_TYPE_ARM_VGIC_ITS),
        )
    } else {
        (ProbeSupport::Unsupported, ProbeSupport::Unsupported)
    };
    ArmKvmDeviceProbe { vgic_v3, vgic_its, smccc_ctrl: probe_arm_smccc_ctrl(vm_fd) }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn probe_kvm_device_test(vm_fd: &kvm_ioctls::VmFd, dev_type: u32) -> ProbeSupport {
    use std::os::fd::AsRawFd;

    let mut dev = kvm_bindings::kvm_create_device { type_: dev_type, fd: 0, flags: KVM_CREATE_DEVICE_TEST };
    // SAFETY: `vm_fd` is a valid open KVM VM descriptor and `dev` has `KVM_CREATE_DEVICE_TEST`
    // set, so the kernel only checks support without creating any device or returning an fd.
    // Calling the ioctl directly avoids `VmFd::create_device` wrapping `dev.fd` (still 0) in a
    // `File`, which would close stdin (fd 0) on drop.
    let rc = unsafe { libc::ioctl(vm_fd.as_raw_fd(), KVM_CREATE_DEVICE_IOCTL, &raw mut dev) };
    if rc == 0 {
        ProbeSupport::Supported
    } else {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENODEV | libc::EINVAL | libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS) => {
                ProbeSupport::Unsupported
            }
            _ => ProbeSupport::Unknown,
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn probe_arm_its_msi_devid(vm_fd: &kvm_ioctls::VmFd) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    let mut dev =
        kvm_bindings::kvm_create_device { type_: KVM_DEV_TYPE_ARM_VGIC_ITS, fd: u32::MAX, flags: 0 };
    // SAFETY: `vm_fd` is a valid open KVM VM descriptor and `dev` is writable storage for
    // `KVM_CREATE_DEVICE`. On success (`rc == 0`), the kernel writes a fresh device descriptor
    // into `dev.fd`, which is wrapped in `OwnedFd` and closed on drop; on failure `dev.fd` is
    // untouched and never closed.
    let rc = unsafe { libc::ioctl(vm_fd.as_raw_fd(), KVM_CREATE_DEVICE_IOCTL, &raw mut dev) };
    if rc != 0 {
        return false;
    }
    let Ok(raw_fd) = RawFd::try_from(dev.fd) else {
        return false;
    };
    // SAFETY: `rc == 0` with `flags == 0` guarantees `raw_fd` (>= 0) is a newly created owned fd.
    let _its_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    vm_fd.check_extension(kvm_ioctls::Cap::MsiDevid)
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn probe_arm_smccc_ctrl(vm_fd: &kvm_ioctls::VmFd) -> ProbeSupport {
    let attr = kvm_bindings::kvm_device_attr {
        flags: 0,
        group: KVM_ARM_VM_SMCCC_CTRL,
        attr: KVM_ARM_VM_SMCCC_FILTER,
        addr: 0,
    };
    match vm_fd.has_device_attr(&attr) {
        Ok(()) => ProbeSupport::Supported,
        Err(err) => match err.errno() {
            libc::ENXIO | libc::ENODEV | libc::EINVAL | libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS => {
                ProbeSupport::Unsupported
            }
            _ => ProbeSupport::Unknown,
        },
    }
}

/// Execute `--probe-kvm` (Markdown) or `--probe-kvm-json` (JSON). Always succeeds cleanly even
/// when `/dev/kvm` is absent or inaccessible, failing only on serialization errors.
pub fn run_probe_cli(json: bool) -> Result<String, String> {
    let report = probe_host();
    if json { format_json(&report) } else { Ok(format_markdown(&report)) }
}

#[cfg(test)]
mod tests;
