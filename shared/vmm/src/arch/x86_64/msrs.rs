// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Initial x86 processor state. EFER is programmed with CR0/CR4 via KVM_SET_SREGS
//! so applying the common MSRs cannot take a direct-boot vCPU out of long mode.

use super::layout::X86_LAPIC_BASE;

pub const MSR_IA32_TSC: u32 = 0x10;
pub const MSR_IA32_APICBASE: u32 = 0x1b;
pub const MSR_IA32_SYSENTER_CS: u32 = 0x174;
pub const MSR_IA32_SYSENTER_ESP: u32 = 0x175;
pub const MSR_IA32_SYSENTER_EIP: u32 = 0x176;
pub const MSR_IA32_MISC_ENABLE: u32 = 0x1a0;
pub const MSR_IA32_PAT: u32 = 0x277;
pub const MSR_IA32_EFER: u32 = 0xc000_0080;
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_CSTAR: u32 = 0xc000_0083;
pub const MSR_SYSCALL_MASK: u32 = 0xc000_0084;
pub const MSR_IA32_TSC_AUX: u32 = 0xc000_0103;

fn apic_base(vcpu_idx: u32) -> u64 {
    X86_LAPIC_BASE | (1 << 11) | (u64::from(vcpu_idx == 0) << 8)
}

/// Leave the TSC itself on KVM's common clock, independent of vCPU creation order.
pub fn default_boot_msrs(vcpu_idx: u32) -> Vec<(u32, u64)> {
    vec![
        (MSR_IA32_SYSENTER_CS, 0),
        (MSR_IA32_SYSENTER_ESP, 0),
        (MSR_IA32_SYSENTER_EIP, 0),
        (MSR_STAR, 0),
        (MSR_LSTAR, 0),
        (MSR_CSTAR, 0),
        (MSR_SYSCALL_MASK, 0),
        (MSR_IA32_MISC_ENABLE, 1),
        (MSR_IA32_PAT, 0x0007_0406_0007_0406),
        (MSR_IA32_TSC_AUX, u64::from(vcpu_idx)),
        (MSR_IA32_APICBASE, apic_base(vcpu_idx)),
    ]
}

// Linux boot protocol __BOOT_CS = 0x10 and __BOOT_DS = 0x18. Keep the
// descriptor cache in linux_long_mode_vcpu_state consistent with these entries.
pub(super) const BOOT_GDT: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use kvm::{linux_long_mode_vcpu_state, ovmf_reset_vcpu_state};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod kvm {
    use kvm_bindings::{kvm_dtable, kvm_regs, kvm_segment, kvm_sregs};

    use super::{BOOT_GDT, apic_base};

    /// Reset at physical 0xfffffff0. APs also need KVM's uninitialized MP state
    /// until firmware starts them with INIT/SIPI.
    pub fn ovmf_reset_vcpu_state(vcpu_idx: u32) -> (kvm_regs, kvm_sregs) {
        let regs = kvm_regs { rip: 0xfff0, rflags: 2, ..Default::default() };
        let data = kvm_segment { limit: 0xffff, type_: 3, present: 1, s: 1, ..Default::default() };
        let table = kvm_dtable { limit: 0xffff, ..Default::default() };
        let sregs = kvm_sregs {
            cs: kvm_segment { base: 0xffff_0000, selector: 0xf000, type_: 0xb, ..data },
            ds: data,
            es: data,
            fs: data,
            gs: data,
            ss: data,
            tr: kvm_segment { s: 0, type_: 0xb, ..data },
            ldt: kvm_segment { s: 0, type_: 2, ..data },
            gdt: table,
            idt: table,
            cr0: 0x6000_0010,
            apic_base: apic_base(vcpu_idx),
            ..Default::default()
        };
        (regs, sregs)
    }

    /// BSP entry into the compressed kernel's startup_64, with interrupts disabled.
    pub fn linux_long_mode_vcpu_state(
        entry_rip: u64,
        boot_params_gpa: u64,
        page_table_gpa: u64,
        gdt_gpa: u64,
    ) -> (kvm_regs, kvm_sregs) {
        let regs = kvm_regs { rip: entry_rip, rsi: boot_params_gpa, rflags: 2, ..Default::default() };
        let (_, reset) = ovmf_reset_vcpu_state(0);
        let data = kvm_segment {
            limit: u32::MAX,
            selector: 0x18,
            type_: 3,
            present: 1,
            db: 1,
            s: 1,
            g: 1,
            ..Default::default()
        };
        let sregs = kvm_sregs {
            cs: kvm_segment { selector: 0x10, type_: 0xb, db: 0, l: 1, ..data },
            ds: data,
            es: data,
            fs: data,
            gs: data,
            ss: data,
            gdt: kvm_dtable {
                base: gdt_gpa,
                limit: (size_of_val(&BOOT_GDT) - 1) as u16,
                ..Default::default()
            },
            cr0: (1 << 31) | (1 << 4) | 1, // PG, ET, PE
            cr3: page_table_gpa,
            cr4: (1 << 5) | (1 << 9) | (1 << 10), // PAE, OSFXSR, OSXMMEXCPT
            efer: (1 << 8) | (1 << 10),           // LME, LMA
            ..reset
        };
        (regs, sregs)
    }
}
