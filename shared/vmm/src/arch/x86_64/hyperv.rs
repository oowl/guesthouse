// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! x86_64 Hyper-V enlightenment configuration and CPUID leaf construction (`0x4000_0000..=0x4000_000A`).

use super::cpuid::CpuidEntry;

/// Default Hyper-V spinlock retry threshold (`hv-spinlocks=0x1fff`).
pub const HYPERV_DEFAULT_SPINLOCKS: u32 = 0x1FFF;
/// Default Hyper-V CPUID vendor signature (`"Microsoft Hv"`).
pub const HYPERV_DEFAULT_VENDOR_ID: [u8; 12] = *b"Microsoft Hv";

/// Hyper-V enlightenment flags exposed to x86_64 Windows guests on KVM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HypervConfig {
    pub enabled: bool,
    pub relaxed: bool,
    pub vapic: bool,
    pub spinlocks: u32,
    pub vpindex: bool,
    pub runtime: bool,
    pub time: bool,
    pub synic: bool,
    pub stimer: bool,
    pub stimer_direct: bool,
    pub frequencies: bool,
    pub tlbflush: bool,
    pub ipi: bool,
    pub reset: bool,
    pub reenlightenment: bool,
    pub vendor_id: [u8; 12],
    /// Mask out nested virtualization CPUID bits (`VMX`/`SVM`) when TPM/Secure Boot is active.
    pub hide_nested_virt: bool,
}

impl HypervConfig {
    /// Disabled Hyper-V enlightenments (default for Linux guests).
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            relaxed: false,
            vapic: false,
            spinlocks: 0,
            vpindex: false,
            runtime: false,
            time: false,
            synic: false,
            stimer: false,
            stimer_direct: false,
            frequencies: false,
            tlbflush: false,
            ipi: false,
            reset: false,
            reenlightenment: false,
            vendor_id: HYPERV_DEFAULT_VENDOR_ID,
            hide_nested_virt: false,
        }
    }

    /// Standard Windows 11 + VMBus + GPU-PV Hyper-V enlightenment profile.
    pub const fn windows_default(hide_nested_virt: bool) -> Self {
        Self {
            enabled: true,
            relaxed: true,
            vapic: true,
            spinlocks: HYPERV_DEFAULT_SPINLOCKS,
            vpindex: true,
            runtime: true,
            time: true,
            synic: true,
            stimer: true,
            stimer_direct: true,
            frequencies: true,
            tlbflush: true,
            ipi: true,
            reset: true,
            reenlightenment: true,
            vendor_id: HYPERV_DEFAULT_VENDOR_ID,
            hide_nested_virt,
        }
    }
}

impl Default for HypervConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

const HV_BASE: u32 = 0x4000_0000;
const HV_INTERFACE: u32 = HV_BASE + 1;
const HV_FEATURES: u32 = HV_BASE + 3;
const HV_HINTS: u32 = HV_BASE + 4;
const HV_LIMITS: u32 = HV_BASE + 5;
const HV_POST_MESSAGES: u32 = 1 << 4;
const HV_SIGNAL_EVENTS: u32 = 1 << 5;

/// Build the Hyper-V leaves intersected with `KVM_GET_SUPPORTED_HV_CPUID`.
/// An empty table requests the configured profile without host filtering. In a
/// nonempty table a missing feature leaf grants no bits. Partition privileges
/// always require explicit host support.
pub fn build_hyperv_cpuid_entries(cfg: &HypervConfig, supported: &[CpuidEntry]) -> Vec<CpuidEntry> {
    if !cfg.enabled {
        return Vec::new();
    }

    // KVM reserves index and flags for this ioctl. Each function has a single leaf.
    let host = |function| {
        supported.iter().find(|e| e.function == function).map(|e| CpuidEntry { index: 0, flags: 0, ..*e })
    };
    let mask = |function| {
        host(function).unwrap_or_else(|| {
            let bits = if supported.is_empty() { u32::MAX } else { 0 };
            CpuidEntry { eax: bits, edx: bits, ..Default::default() }
        })
    };
    let features = mask(HV_FEATURES);
    let msrs = u32::from(cfg.runtime)
        | (u32::from(cfg.time) << 1)
        | (u32::from(cfg.synic) << 2)
        | (u32::from(cfg.stimer) << 3)
        | (u32::from(cfg.vapic) << 4)
        | (1 << 5) // Hypercall MSRs
        | (u32::from(cfg.vpindex) << 6)
        | (u32::from(cfg.reset) << 7)
        | (u32::from(cfg.time) << 9)
        | (u32::from(cfg.frequencies) << 11)
        | (u32::from(cfg.reenlightenment) << 13);
    let misc = (u32::from(cfg.frequencies) << 8) | (u32::from(cfg.stimer && cfg.stimer_direct) << 19);
    let hints = (u32::from(cfg.tlbflush) << 2)
        | (u32::from(cfg.vapic) << 3)
        | (u32::from(cfg.relaxed) << 5)
        | (u32::from(cfg.ipi) << 10)
        | (u32::from(cfg.tlbflush || cfg.ipi) << 11);
    // With KVM_CAP_HYPERV_ENFORCE_CPUID, KVM checks these two VMBus
    // hypercalls before forwarding them to userspace or an eventfd.
    let vmbus = (1 << 2) | (1 << 5);
    let privileges = if msrs & features.eax & vmbus == vmbus {
        features.ebx & (HV_POST_MESSAGES | HV_SIGNAL_EVENTS)
    } else {
        0
    };
    let (vendor, _) = cfg.vendor_id.as_chunks::<4>();
    let mut leaves = vec![
        CpuidEntry {
            function: HV_BASE,
            ebx: u32::from_le_bytes(vendor[0]),
            ecx: u32::from_le_bytes(vendor[1]),
            edx: u32::from_le_bytes(vendor[2]),
            ..Default::default()
        },
        CpuidEntry { function: HV_INTERFACE, eax: u32::from_le_bytes(*b"Hv#1"), ..Default::default() },
        host(HV_BASE + 2).unwrap_or(CpuidEntry {
            function: HV_BASE + 2,
            eax: 0x1db1,
            ebx: 0x0006_0001,
            ..Default::default()
        }),
        CpuidEntry {
            function: HV_FEATURES,
            eax: msrs & features.eax,
            ebx: privileges,
            edx: misc & features.edx,
            ..Default::default()
        },
        CpuidEntry {
            function: HV_HINTS,
            eax: hints & mask(HV_HINTS).eax,
            ebx: if cfg.spinlocks == 0 { u32::MAX } else { cfg.spinlocks },
            ..Default::default()
        },
        host(HV_LIMITS).unwrap_or(CpuidEntry { function: HV_LIMITS, eax: 64, ebx: 64, ..Default::default() }),
    ];
    // Leaves 9 and A describe nested hypervisors and their enlightenments.
    let last = if cfg.hide_nested_virt { 8 } else { 0xa };
    leaves.extend((HV_BASE + 6..=HV_BASE + last).filter_map(host));
    leaves[0].eax = leaves.last().unwrap().function;
    leaves
}

/// Merge Hyper-V leaves (`0x4000_0000..=0x4000_000A`) into `base`, replacing conflicting
/// hypervisor leaves and masking VMX/SVM bits when `cfg.hide_nested_virt` is set.
pub fn merge_hyperv_cpuid(
    base: &[CpuidEntry],
    cfg: &HypervConfig,
    hv_supported: &[CpuidEntry],
) -> Vec<CpuidEntry> {
    let mut out = base.to_vec();
    if cfg.enabled {
        // Move only an actual KVM signature and its PV features. Re-merging
        // an existing Hyper-V table must not turn it into a second signature.
        let kvm = base.iter().any(|e| {
            e.function == HV_BASE
                && e.ebx == u32::from_le_bytes(*b"KVMK")
                && e.ecx == u32::from_le_bytes(*b"VMKV")
                && e.edx == u32::from_le_bytes(*b"M\0\0\0")
        });
        let has_features = base.iter().any(|e| e.function == HV_INTERFACE);
        out.retain_mut(|e| {
            if !(HV_BASE..HV_BASE + 0x100).contains(&e.function) {
                return true;
            }
            if !kvm || e.function > HV_INTERFACE {
                return false;
            }
            if e.function == HV_BASE {
                e.eax = HV_BASE + 0x100 + u32::from(has_features);
            }
            e.function += 0x100;
            true
        });
        if !out.iter().any(|e| (e.function, e.index) == (1, 0)) {
            out.push(CpuidEntry { function: 1, ..Default::default() });
        }
        out.extend(build_hyperv_cpuid_entries(cfg, hv_supported));
        out.sort_by_key(|e| (e.function, e.index));
        out.dedup_by_key(|e| (e.function, e.index));
    }
    for e in &mut out {
        if cfg.enabled && e.function == 1 {
            e.ecx |= 1 << 31;
        }
        if cfg.hide_nested_virt {
            match e.function {
                1 => e.ecx &= !(1 << 5),           // VMX
                0x8000_0001 => e.ecx &= !(1 << 2), // SVM
                _ => {}
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(entries: &[CpuidEntry], function: u32) -> CpuidEntry {
        *entries.iter().find(|e| e.function == function).unwrap()
    }

    #[test]
    fn disabled_preserves_order_and_leaves_unless_nested_virt_is_hidden() {
        let base = [
            CpuidEntry { function: 0x8000_0001, ecx: 0b110, ..Default::default() },
            CpuidEntry { function: HV_BASE, eax: 99, ..Default::default() },
            CpuidEntry { function: 1, ecx: 0x21, ..Default::default() },
        ];
        let mut cfg = HypervConfig::disabled();
        assert!(build_hyperv_cpuid_entries(&cfg, &base).is_empty());
        assert_eq!(merge_hyperv_cpuid(&base, &cfg, &[]), base);
        cfg.hide_nested_virt = true;
        let hidden = merge_hyperv_cpuid(&base, &cfg, &[]);
        assert_eq!(hidden[0].ecx, 2);
        assert_eq!(hidden[1], base[1]);
        assert_eq!(hidden[2].ecx, 1);
    }

    #[test]
    fn windows_profile_without_host_table_has_tlfs_identity_features_and_limits() {
        let entries = build_hyperv_cpuid_entries(&HypervConfig::windows_default(false), &[]);
        assert_eq!(entries.len(), 6);
        for (i, e) in entries.iter().enumerate() {
            assert_eq!((e.function, e.index, e.flags), (HV_BASE + i as u32, 0, 0));
        }
        let vendor = entries[0];
        assert_eq!(vendor.eax, HV_LIMITS);
        assert_eq!(vendor.ebx.to_le_bytes(), *b"Micr");
        assert_eq!(vendor.ecx.to_le_bytes(), *b"osof");
        assert_eq!(vendor.edx.to_le_bytes(), *b"t Hv");
        assert_eq!(entries[1], CpuidEntry { function: HV_INTERFACE, eax: 0x3123_7648, ..Default::default() });
        assert_eq!((entries[2].eax, entries[2].ebx), (0x1db1, 0x0006_0001));
        assert_eq!(
            entries[3],
            CpuidEntry { function: HV_FEATURES, eax: 0x2aff, edx: 0x80100, ..Default::default() }
        );
        assert_eq!((entries[4].eax, entries[4].ebx), (0xc2c, HYPERV_DEFAULT_SPINLOCKS));
        assert_eq!((entries[5].eax, entries[5].ebx), (64, 64));
    }

    #[test]
    fn supported_masks_features_and_hints_including_missing_leaves() {
        let mut cfg = HypervConfig::windows_default(false);
        let supported = [
            CpuidEntry {
                function: HV_FEATURES,
                eax: 0x8000_0064,
                ebx: 0xffff,
                ecx: 8,
                edx: 0x101,
                ..Default::default()
            },
            CpuidEntry { function: HV_HINTS, eax: 0x8000_0008, ebx: 0xfff, ..Default::default() },
        ];
        let leaves = build_hyperv_cpuid_entries(&cfg, &supported);
        assert_eq!(
            leaves[3],
            CpuidEntry { function: HV_FEATURES, eax: 0x64, ebx: 0x30, edx: 0x100, ..Default::default() }
        );
        assert_eq!((leaves[4].eax, leaves[4].ebx), (8, HYPERV_DEFAULT_SPINLOCKS));
        assert_eq!(build_hyperv_cpuid_entries(&cfg, &supported[..1])[4].eax, 0);
        assert_eq!(
            build_hyperv_cpuid_entries(&cfg, &supported[1..])[3],
            CpuidEntry { function: HV_FEATURES, ..Default::default() }
        );
        cfg.synic = false;
        cfg.vpindex = false;
        cfg.vapic = false;
        cfg.frequencies = false;
        cfg.stimer = false;
        cfg.spinlocks = 0;
        let leaves = build_hyperv_cpuid_entries(&cfg, &supported);
        assert_eq!(leaves[3], CpuidEntry { function: HV_FEATURES, eax: 1 << 5, ..Default::default() });
        assert_eq!((leaves[4].eax, leaves[4].ebx), (0, u32::MAX));
        assert_eq!(build_hyperv_cpuid_entries(&cfg, &[])[3].edx, 0);
    }

    #[test]
    fn optional_leaves_follow_host_and_nested_policy() {
        let mut cfg = HypervConfig::windows_default(false);
        cfg.vendor_id = *b"ABCDefgh1234";
        let supported = [
            CpuidEntry { function: HV_BASE + 10, eax: 1, ..Default::default() },
            CpuidEntry { function: HV_BASE + 2, eax: 123, ebx: 456, edx: 4, ..Default::default() },
            CpuidEntry { function: HV_LIMITS, eax: 512, ebx: 32, ecx: 5, ..Default::default() },
            CpuidEntry { function: HV_BASE + 6, eax: 3, ..Default::default() },
            CpuidEntry { function: HV_BASE + 0x80, ..Default::default() },
        ];
        let leaves = build_hyperv_cpuid_entries(&cfg, &supported);
        assert_eq!(leaves[0].eax, HV_BASE + 10);
        assert_eq!(leaves[0].ebx.to_le_bytes(), *b"ABCD");
        assert_eq!(leaves[0].ecx.to_le_bytes(), *b"efgh");
        assert_eq!(leaves[0].edx.to_le_bytes(), *b"1234");
        assert_eq!(leaves[2], supported[1]);
        assert_eq!(leaves[5..], [supported[2], supported[3], supported[0]]);
        cfg.hide_nested_virt = true;
        let hidden = build_hyperv_cpuid_entries(&cfg, &supported);
        assert_eq!(hidden[0].eax, HV_BASE + 6);
        assert_eq!(hidden[5..], [supported[2], supported[3]]);
    }

    #[test]
    fn merge_relocates_kvm_sorts_deduplicates_and_is_idempotent() {
        let base = [
            CpuidEntry { function: 0x8000_0001, ecx: 7, ..Default::default() },
            CpuidEntry { function: HV_INTERFACE, eax: 0x1234, ..Default::default() },
            CpuidEntry { function: 7, index: 1, ..Default::default() },
            CpuidEntry { function: 7, ..Default::default() },
            CpuidEntry { function: 1, ecx: 0x21, ..Default::default() },
            CpuidEntry { function: HV_BASE + 0xff, ..Default::default() },
            CpuidEntry {
                function: HV_BASE,
                eax: HV_INTERFACE,
                ebx: u32::from_le_bytes(*b"KVMK"),
                ecx: u32::from_le_bytes(*b"VMKV"),
                edx: u32::from_le_bytes(*b"M\0\0\0"),
                ..Default::default()
            },
            CpuidEntry { function: 7, ..Default::default() },
        ];
        let cfg = HypervConfig::windows_default(true);
        let merged = merge_hyperv_cpuid(&base, &cfg, &[]);
        assert!(merged.windows(2).all(|p| (p[0].function, p[0].index) < (p[1].function, p[1].index)));
        assert_eq!(merged.iter().filter(|e| e.function == 7).count(), 2);
        assert!(!merged.iter().any(|e| e.function == HV_BASE + 0xff));
        assert_eq!(leaf(&merged, 1).ecx, (1 << 31) | 1);
        assert_eq!(leaf(&merged, 0x8000_0001).ecx, 3);
        assert_eq!(leaf(&merged, HV_INTERFACE).eax, 0x3123_7648);
        assert_eq!(leaf(&merged, HV_BASE + 0x100).eax, HV_BASE + 0x101);
        assert_eq!(leaf(&merged, HV_BASE + 0x101).eax, 0x1234);
        assert_eq!(merge_hyperv_cpuid(&merged, &cfg, &[]), merged);
        let visible = merge_hyperv_cpuid(&base, &HypervConfig::windows_default(false), &[]);
        assert_eq!(leaf(&visible, 1).ecx, (1 << 31) | 0x21);
        assert_eq!(leaf(&visible, 0x8000_0001).ecx, 7);
        assert_eq!(leaf(&merge_hyperv_cpuid(&[], &cfg, &[]), 1).ecx, 1 << 31);
    }
}
