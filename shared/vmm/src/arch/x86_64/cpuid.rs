// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! CPUID policy for a single socket with one thread per core.

const KVM_SIGNATURE: u32 = 0x4000_0000;
const KVM_FEATURES: u32 = 0x4000_0001;
// NOP_IO_DELAY, CLOCKSOURCE2, PV_EOI, PV_UNHALT and CLOCKSOURCE_STABLE_BIT.
// In particular, ASYNC_PF needs a guest/host protocol we do not configure.
const KVM_PV_MASK: u32 = (1 << 1) | (1 << 3) | (1 << 6) | (1 << 7) | (1 << 24);
const SIGNIFICANT_INDEX: u32 = 1;

/// Host-independent counterpart of kvm_cpuid_entry2, including its indexing flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuidEntry {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

fn ensure_leaf(entries: &mut Vec<CpuidEntry>, function: u32, index: u32) {
    if !entries.iter().any(|e| (e.function, e.index) == (function, index)) {
        entries.push(CpuidEntry { function, index, ..Default::default() });
    }
}

/// Whether the list is an AMD or Hygon CPU's, which has leaves of its own for its cores.
fn is_amd(entries: &[CpuidEntry]) -> bool {
    entries.iter().any(|e| {
        let vendor = [e.ebx, e.edx, e.ecx].map(u32::to_le_bytes);
        e.function == 0 && matches!(vendor.as_flattened(), b"AuthenticAMD" | b"HygonGenuine")
    })
}

/// Brings AMD's own leaves in line with leaf 1 and 0xb. KVM hands out the host's thread count and
/// caches in them but no core's ID, and Windows stops at CPUs that contradict themselves
/// (MULTIPROCESSOR_CONFIGURATION_NOT_SUPPORTED).
fn describe_amd_cores(e: &mut CpuidEntry, count: u32) {
    match e.function {
        0x8000_0001 => {
            e.ecx &= !(1 << 22); // TopologyExtensions, and with it leaves 0x8000_001d and 0x8000_001e.
            if count == 1 {
                e.ecx &= !(1 << 1); // CmpLegacy: more than one core.
            }
        }
        0x8000_0008 => {
            let id_bits = u32::BITS - (count - 1).leading_zeros();
            e.ecx = (e.ecx & !0xf0ff) | (id_bits << 12) | (count - 1).min(255);
        }
        0x8000_001d | 0x8000_001e => (e.eax, e.ebx, e.ecx, e.edx) = (0, 0, 0, 0),
        _ => {}
    }
}

/// Filter a fresh copy of the supported CPUID list for a particular vCPU.
/// Capability bits are intersected with KVM's result, never synthesized.
pub fn filter_cpuid_entries(
    entries: &mut Vec<CpuidEntry>,
    vcpu_idx: u32,
    num_vcpus: u32,
    tsc_khz: Option<u32>,
) {
    let count = num_vcpus.max(1);
    let frequency = tsc_khz.filter(|khz| *khz != 0);
    let has_v2 = entries.iter().any(|e| e.function == 0x1f);
    let amd = is_amd(entries);
    for function in [0x0b, 0x1f] {
        if function == 0x0b || has_v2 {
            // KVM can supply just a placeholder. Include a terminating invalid level.
            for index in 0..=2 {
                ensure_leaf(entries, function, index);
            }
        }
    }
    if frequency.is_some() {
        ensure_leaf(entries, 0x15, 0);
    }
    ensure_leaf(entries, KVM_SIGNATURE, 0);
    ensure_leaf(entries, KVM_FEATURES, 0);

    for e in entries {
        if amd {
            describe_amd_cores(e, count);
        }
        match e.function {
            0 => {
                let max = if has_v2 {
                    0x1f
                } else if frequency.is_some() {
                    0x15
                } else {
                    0x0b
                };
                e.eax = e.eax.max(max);
            }
            1 => {
                e.ebx = (e.ebx & 0xffff) | (count.min(255) << 16) | (vcpu_idx << 24);
                e.ecx = (e.ecx | (1 << 31)) & !((1 << 5) | (1 << 3)); // No VMX or MONITOR.
                e.edx = (e.edx & !(1 << 28)) | (u32::from(count > 1) << 28);
            }
            0x0b | 0x1f => {
                e.flags |= SIGNIFICANT_INDEX;
                e.edx = vcpu_idx;
                let (shift, logical, level) = match e.index {
                    0 => (0, 1, 1), // SMT
                    1 => (u32::BITS - (count - 1).leading_zeros(), count, 2),
                    _ => (0, 0, 0),
                };
                e.eax = shift;
                e.ebx = logical;
                e.ecx = (level << 8) | (e.index & 0xff);
            }
            0x15 => {
                if let Some(khz) = frequency
                    && (e.eax == 0 || e.ebx == 0 || e.ecx == 0)
                {
                    // TSC Hz = 1 MHz * kHz / 1000, without overflowing a 32-bit Hz field.
                    e.eax = 1000;
                    e.ebx = khz;
                    e.ecx = 1_000_000;
                    e.edx = 0;
                }
            }
            KVM_SIGNATURE => {
                e.eax = KVM_FEATURES;
                e.ebx = u32::from_le_bytes(*b"KVMK");
                e.ecx = u32::from_le_bytes(*b"VMKV");
                e.edx = u32::from_le_bytes(*b"M\0\0\0");
            }
            KVM_FEATURES => {
                e.eax &= KVM_PV_MASK;
                e.ebx = 0;
                e.ecx = 0;
                e.edx = 0;
            }
            0x8000_0001 => e.ecx &= !(1 << 2), // SVM
            5 | 0x8000_000a => {
                // Hide the corresponding MONITOR and SVM capability leaves as well.
                e.eax = 0;
                e.ebx = 0;
                e.ecx = 0;
                e.edx = 0;
            }
            _ => {}
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn cpuid_from_kvm(cpuid: &kvm_bindings::CpuId) -> Vec<CpuidEntry> {
    cpuid
        .as_slice()
        .iter()
        .map(|e| CpuidEntry {
            function: e.function,
            index: e.index,
            flags: e.flags,
            eax: e.eax,
            ebx: e.ebx,
            ecx: e.ecx,
            edx: e.edx,
        })
        .collect()
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn cpuid_to_kvm(entries: &[CpuidEntry]) -> Result<kvm_bindings::CpuId, String> {
    let mut cpuid = kvm_bindings::CpuId::new(entries.len())
        .map_err(|e| format!("cannot allocate {} KVM CPUID entries: {e}", entries.len()))?;
    for (dest, e) in cpuid.as_mut_slice().iter_mut().zip(entries) {
        *dest = kvm_bindings::kvm_cpuid_entry2 {
            function: e.function,
            index: e.index,
            flags: e.flags,
            eax: e.eax,
            ebx: e.ebx,
            ecx: e.ecx,
            edx: e.edx,
            ..Default::default()
        };
    }
    Ok(cpuid)
}
