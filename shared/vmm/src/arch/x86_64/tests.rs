// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Platform-level tests run without /dev/kvm, firmware or a kernel image.

mod acpi;
mod chipset;
mod clocks;
mod direct_linux;
mod pflash;
mod uart;

use super::msrs::*;
use super::*;
use crate::acpi::{AcpiBlobs, aml, loader::*};
use crate::devices::FwCfg;
use crate::devices::pl011::MAX_SERIAL_CLIENTS;
use crate::pci::{PciBdf, PciBus, PciDevice};
use crate::traits::MmioDevice;
use crate::{GuestMemory, IrqChip, MsiMessage, PioDevice, PioRouter, VmmError};
use acpi::{check_acpi, e820_records};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Lines(Mutex<Vec<(u32, bool)>>);

impl IrqChip for Lines {
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        self.0.lock().unwrap().push((irq, level));
        Ok(())
    }

    fn send_msi_message(&self, _msg: MsiMessage) -> Result<(), VmmError> {
        panic!("unexpected MSI")
    }
}

impl Lines {
    fn take(&self) -> Vec<(u32, bool)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn counter() -> (Arc<AtomicU32>, Arc<dyn Fn() + Send + Sync>) {
    let count = Arc::new(AtomicU32::new(0));
    let seen = count.clone();
    (
        count,
        Arc::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
        }),
    )
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(3), "device timed out");
        std::thread::yield_now();
    }
}

#[test]
fn pc_memory_windows_and_flash_are_disjoint() {
    let (code, vars) = ovmf_flash_layout(0x0038_0000, 0x0008_0000).unwrap();
    assert_eq!((code, vars), (0xffc8_0000, 0xffc0_0000));
    let windows = [
        (X86_LOW_RAM_BASE, X86_LOW_RAM_MAX),
        (X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE),
        (X86_PCIE_ECAM_BASE, X86_PCIE_ECAM_SIZE),
        (X86_IOAPIC_BASE, 4096),
        (X86_ACPI_GED_BASE, X86_ACPI_GED_SIZE),
        (X86_TPM_CRB_BASE, X86_TPM_CRB_SIZE),
        (X86_TPM_PPI_BASE, X86_TPM_PPI_SIZE),
        (X86_LAPIC_BASE, 4096),
        (vars, 0x0008_0000),
        (code, 0x0038_0000),
        (X86_HIGH_RAM_BASE, 1 << 30),
    ];
    for pair in windows.windows(2) {
        assert!(pair[0].0 + pair[0].1 <= pair[1].0);
    }
    assert_eq!(x86_pcie_mmio64_window(1 << 32), (256 << 30, 512 << 30));
    assert_eq!(x86_pcie_mmio64_window((300 << 30) + 1), (301 << 30, 512 << 30));
    for (code, vars) in [(0, 4096), (4096, 0), (1, 4096), (32 << 20, 4096), (1 << 33, 4096)] {
        assert!(ovmf_flash_layout(code, vars).is_err());
    }
}

fn leaf(function: u32) -> CpuidEntry {
    CpuidEntry { function, ..Default::default() }
}

#[test]
fn cpuid_describes_one_socket_and_masks_unconfigured_features() {
    let mut list = vec![
        leaf(0),
        CpuidEntry { ebx: 0xffff_1234, ecx: u32::MAX, ..leaf(1) },
        leaf(0x1f),
        CpuidEntry { eax: u32::MAX, edx: 42, ..leaf(0x4000_0001) },
        CpuidEntry { ecx: 5, ..leaf(0x8000_0001) },
    ];
    filter_cpuid_entries(&mut list, 4, 5, Some(3_200_123));
    let get = |func, idx| *list.iter().find(|e| (e.function, e.index) == (func, idx)).unwrap();
    assert_eq!(get(0, 0).eax, 0x1f);
    assert_eq!(get(1, 0).ebx, 0x0405_1234);
    assert_eq!(get(1, 0).ecx & 0x8000_0028, 1 << 31);
    assert_ne!(get(1, 0).edx & (1 << 28), 0);
    assert_eq!(get(0x8000_0001, 0).ecx, 1);
    for function in [11, 0x1f] {
        let smt = get(function, 0);
        let core = get(function, 1);
        assert_eq!((smt.eax, smt.ebx, smt.ecx, smt.edx), (0, 1, 0x100, 4));
        assert_eq!((core.eax, core.ebx, core.ecx, core.edx), (3, 5, 0x201, 4));
        assert_eq!(core.flags & 1, 1);
        assert_eq!(get(function, 2).ebx, 0);
    }
    let clock = get(0x15, 0);
    assert_eq!(u64::from(clock.ecx) * u64::from(clock.ebx) / u64::from(clock.eax), 3_200_123_000);
    let id = get(0x4000_0000, 0);
    assert_eq!(id.eax, 0x4000_0001);
    assert_eq!([id.ebx, id.ecx, id.edx].map(u32::to_le_bytes).concat(), b"KVMKVMKVM\0\0\0");
    assert_eq!(get(0x4000_0001, 0), CpuidEntry { eax: 0x0100_00ca, ..leaf(0x4000_0001) });
}

/// What KVM hands out on a Ryzen 9 9950X3D, where Windows stopped with 0x3E.
#[test]
fn an_amd_cpu_s_own_leaves_say_the_same_cores_as_the_rest() {
    let vendor = |name: &[u8; 12]| {
        let word = |at: usize| u32::from_le_bytes(name[at..at + 4].try_into().unwrap());
        CpuidEntry { ebx: word(0), edx: word(4), ecx: word(8), ..leaf(0) }
    };
    let list = |name| {
        vec![
            vendor(name),
            CpuidEntry { ecx: 0x00c0_03f7, ..leaf(0x8000_0001) },
            CpuidEntry { eax: 0x0030_3030, ecx: 0x501f, ..leaf(0x8000_0008) },
            CpuidEntry { eax: 0x4121, ebx: 0x02c0_003f, ecx: 0x3f, ..leaf(0x8000_001d) },
            leaf(0x8000_001e),
        ]
    };
    let ecx = |list: &[CpuidEntry], function| list.iter().find(|e| e.function == function).unwrap().ecx;
    for (count, features, cores) in [(8, 0x0080_03f3, 0x3007), (5, 0x0080_03f3, 0x3004), (1, 0x0080_03f1, 0)]
    {
        let mut amd = list(b"AuthenticAMD");
        filter_cpuid_entries(&mut amd, 0, count, None);
        assert_eq!((ecx(&amd, 0x8000_0001), ecx(&amd, 0x8000_0008)), (features, cores), "{count}");
        assert_eq!(amd[2].eax, 0x0030_3030, "the address widths stay");
        assert_eq!((amd[3], amd[4]), (leaf(0x8000_001d), leaf(0x8000_001e)));
    }
    let mut other = list(b"GenuineIntel");
    filter_cpuid_entries(&mut other, 0, 8, None);
    assert_eq!((ecx(&other, 0x8000_0001), ecx(&other, 0x8000_0008)), (0x00c0_03f3, 0x501f));
}

#[test]
fn cpuid_preserves_valid_clock_and_does_not_invent_pv_capabilities() {
    let clock = CpuidEntry { eax: 2, ebx: 250, ecx: 24_000_000, ..leaf(0x15) };
    let mut list = vec![CpuidEntry { edx: u32::MAX, ..leaf(1) }, clock, leaf(7)];
    filter_cpuid_entries(&mut list, 0, 1, Some(1000));
    assert_eq!(list[0].edx & (1 << 28), 0);
    assert_eq!(list[1], clock);
    assert_eq!(list[2], leaf(7));
    assert!(list.contains(&leaf(0x4000_0001)));
    assert!(!list.iter().any(|e| e.function == 0x1f));
    let original = list.clone();
    filter_cpuid_entries(&mut list, 0, 1, None);
    assert_eq!(list, original);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn kvm_cpuid_round_trip_preserves_subleaves() {
    let mut list = vec![leaf(1), leaf(11)];
    filter_cpuid_entries(&mut list, 1, 2, None);
    let cpuid = cpuid_to_kvm(&list).unwrap();
    assert!(cpuid.as_slice().iter().all(|e| e.padding == [0; 3]));
    assert_eq!(cpuid_from_kvm(&cpuid), list);
}

#[test]
fn msrs_are_unique_and_bsp_is_distinct() {
    for cpu in [0, 7] {
        let entries = default_boot_msrs(cpu);
        let map: BTreeMap<_, _> = entries.iter().copied().collect();
        assert_eq!(map.len(), entries.len());
        assert_eq!(map[&MSR_IA32_MISC_ENABLE], 1);
        assert_eq!(map[&MSR_IA32_PAT], 0x0007_0406_0007_0406);
        assert_eq!(map[&MSR_IA32_TSC_AUX], u64::from(cpu));
        assert_eq!(map[&MSR_IA32_APICBASE], if cpu == 0 { 0xfee0_0900 } else { 0xfee0_0800 });
        for id in [
            MSR_STAR,
            MSR_LSTAR,
            MSR_CSTAR,
            MSR_SYSCALL_MASK,
            MSR_IA32_SYSENTER_CS,
            MSR_IA32_SYSENTER_ESP,
            MSR_IA32_SYSENTER_EIP,
        ] {
            assert_eq!(map[&id], 0);
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn reset_vector_and_startup_64_registers() {
    let (r, s) = ovmf_reset_vcpu_state(0);
    assert_eq!((r.rip, r.rflags, s.cr0, s.efer), (0xfff0, 2, 0x6000_0010, 0));
    assert_eq!(r.rip + s.cs.base, 0xffff_fff0);
    assert_eq!((s.cs.selector, s.cs.limit, s.cs.type_, s.cs.present, s.cs.s), (0xf000, 0xffff, 11, 1, 1));
    assert_eq!(ovmf_reset_vcpu_state(1).1.apic_base & 0x100, 0);
    let (r, s) = linux_long_mode_vcpu_state(0x10_0200, 0x7000, 0x9000, 0xf000);
    assert_eq!((r.rip, r.rsi, r.rflags), (0x10_0200, 0x7000, 2));
    assert_eq!((s.cr0, s.cr3, s.cr4, s.efer), (0x8000_0011, 0x9000, 0x620, 0x500));
    assert_eq!((s.gdt.base, s.gdt.limit), (0xf000, 31));
    assert_eq!((s.cs.selector, s.cs.l, s.cs.db, s.cs.type_), (16, 1, 0, 11));
    for seg in [s.ds, s.es, s.fs, s.gs, s.ss] {
        assert_eq!((seg.selector, seg.base, seg.limit, seg.l, seg.db, seg.type_), (24, 0, u32::MAX, 0, 1, 3));
    }
}

fn dword(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn qword(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn sum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}
