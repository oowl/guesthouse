// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Warm reset of the KVM side of an x86_64 machine: in-kernel PIC, IOAPIC and PIT, and every
//! piece of vCPU state that outlives the general and segment registers.
//!
//! KVM offers no reset ioctl. Both halves therefore keep what KVM reported before the guest
//! first ran and write it back. That covers registers this code has never heard of, as long as
//! the host kernel lists them in `KVM_GET_MSR_INDEX_LIST`.

use kvm_bindings::{
    KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_MAX_MSR_ENTRIES, Msrs,
    kvm_debugregs, kvm_irqchip, kvm_lapic_state, kvm_msr_entry, kvm_pit_state2, kvm_vcpu_events, kvm_xcrs,
    kvm_xsave,
};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};

use super::kvm_err;
use crate::error::VmmError;

/// Who asked for the reset, for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResetCause {
    /// Chipset reset register: `0xCF9` (also the ACPI reset register) or 8042 command `0xFE`.
    GuestPort,
    /// `KVM_SYSTEM_EVENT_RESET`, raised by the Hyper-V reset MSR.
    GuestHypervisor,
    /// The CPU's shutdown cycle, which a PC chipset turns into a reset.
    TripleFault(String),
    /// `{"op":"reset"}` on the control socket.
    Host,
}

impl std::fmt::Display for ResetCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GuestPort => f.write_str("guest reset, chipset reset port"),
            Self::GuestHypervisor => f.write_str("guest reset, Hyper-V reset MSR"),
            Self::TripleFault(detail) => write!(f, "guest reset, {detail}"),
            Self::Host => f.write_str("reset requested on the control socket"),
        }
    }
}

/// Power-on state of the in-kernel interrupt controllers and timer.
pub struct KvmChipState {
    irqchips: [kvm_irqchip; 3],
    pit: kvm_pit_state2,
}

impl KvmChipState {
    /// Call after creating the irqchip and PIT, before the first `KVM_RUN`.
    pub fn capture(vm: &VmFd) -> Result<Self, VmmError> {
        let mut irqchips = [KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_IRQCHIP_IOAPIC]
            .map(|chip_id| kvm_irqchip { chip_id, ..Default::default() });
        for chip in &mut irqchips {
            vm.get_irqchip(chip).map_err(kvm_err)?;
        }
        Ok(Self { irqchips, pit: vm.get_pit2().map_err(kvm_err)? })
    }

    /// Call with every vCPU parked, after the devices have lowered their interrupt lines. KVM
    /// tracks line levels apart from this state, and would deliver a line that is still high.
    pub fn restore(&self, vm: &VmFd) -> Result<(), VmmError> {
        // Silence the timer first, so it cannot latch an interrupt in a fresh controller.
        vm.set_pit2(&self.pit).map_err(kvm_err)?;
        for chip in &self.irqchips {
            vm.set_irqchip(chip).map_err(kvm_err)?;
        }
        Ok(())
    }
}

/// `KVM_GET_MSRS` and `KVM_SET_MSRS` fail with `E2BIG` on a full 256-entry list.
const MSR_BATCH: usize = KVM_MAX_MSR_ENTRIES - 1;

const MSR_IA32_TSC: u32 = 0x10;
const MSR_KVM_WALL_CLOCK: u32 = 0x11;
const MSR_KVM_SYSTEM_TIME: u32 = 0x12;
const MSR_IA32_FEAT_CTL: u32 = 0x3a;
const MSR_IA32_TSC_ADJUST: u32 = 0x3b;
const MSR_IA32_SMBASE: u32 = 0x9e;
const MSR_IA32_MPERF: u32 = 0xe7;
const MSR_IA32_APERF: u32 = 0xe8;
const MSR_IA32_TSC_DEADLINE: u32 = 0x6e0;
const MSR_KVM_PV: std::ops::RangeInclusive<u32> = 0x4b56_4d00..=0x4b56_4dff;

const HV_MSRS: std::ops::RangeInclusive<u32> = 0x4000_0000..=0x4000_01ff;
const HV_GUEST_OS_ID: u32 = 0x4000_0000;
const HV_HYPERCALL: u32 = 0x4000_0001;
const HV_RESET: u32 = 0x4000_0003;
const HV_VP_RUNTIME: u32 = 0x4000_0010;
const HV_TIME_REF_COUNT: u32 = 0x4000_0020;
const HV_REFERENCE_TSC: u32 = 0x4000_0021;
const HV_VP_ASSIST_PAGE: u32 = 0x4000_0073;
const HV_SCONTROL: u32 = 0x4000_0080;
const HV_SIEFP: u32 = 0x4000_0082;
const HV_SIMP: u32 = 0x4000_0083;
const HV_SINT0: u32 = 0x4000_0090;
const HV_STIMER0_CONFIG: u32 = 0x4000_00b0;

/// Clocks keep running over a warm reset, and all vCPUs must keep agreeing on them. The
/// deadline belongs to the LAPIC timer, which the LAPIC state restores.
fn keeps_running(msr: u32) -> bool {
    matches!(
        msr,
        MSR_IA32_TSC
            | MSR_IA32_TSC_ADJUST
            | MSR_IA32_TSC_DEADLINE
            | MSR_IA32_MPERF
            | MSR_IA32_APERF
            | HV_RESET
            | HV_VP_RUNTIME
            | HV_TIME_REF_COUNT
    )
}

/// Registers that make KVM itself write to guest memory, gate VMX, or say where SMM saves and
/// starts. The next guest cannot run with a leftover value, so failing to clear one is fatal.
fn must_restore(msr: u32) -> bool {
    HV_MSRS.contains(&msr)
        || MSR_KVM_PV.contains(&msr)
        || matches!(msr, MSR_KVM_WALL_CLOCK | MSR_KVM_SYSTEM_TIME | MSR_IA32_FEAT_CTL | MSR_IA32_SMBASE)
}

/// MSRs to carry over a reset, in restore order.
///
/// KVM's index list omits the MTRRs and machine check banks, and names only `SCONTROL` and
/// `STIMER0_CONFIG` for all of SynIC. `hyperv` must be false when the guest does not see
/// Hyper-V: merely reading such an MSR allocates KVM's emulation state for the vCPU.
fn reset_msr_indices(listed: &[u32], hyperv: bool) -> Vec<u32> {
    let mut all = Vec::with_capacity(listed.len() + 128);
    // Leaving VMX operation comes first. CR4.VMXE cannot be cleared before.
    all.push(MSR_IA32_FEAT_CTL);
    if hyperv {
        // KVM ignores a hypercall page write once the OS ID is zero.
        all.extend([HV_HYPERCALL, HV_GUEST_OS_ID, HV_REFERENCE_TSC, HV_VP_ASSIST_PAGE]);
        // Disabling a timer (even offset) before its count (odd) keeps it from firing once more.
        all.extend(HV_STIMER0_CONFIG..HV_STIMER0_CONFIG + 8);
        all.extend(HV_SINT0..HV_SINT0 + 16);
        all.extend([HV_SIMP, HV_SIEFP, HV_SCONTROL]);
    }
    all.extend_from_slice(listed);
    all.extend(0x200..0x210); // Variable MTRR pairs
    all.extend([0x250, 0x258, 0x259]);
    all.extend(0x268..0x270); // Fixed MTRRs
    all.push(0x2ff); // MTRRdefType
    all.extend(0x400..0x480); // MCi_CTL/STATUS/ADDR/MISC
    let mut seen = std::collections::HashSet::new();
    all.retain(|&msr| !keeps_running(msr) && (hyperv || !HV_MSRS.contains(&msr)) && seen.insert(msr));
    all
}

/// Run a KVM MSR list ioctl over `entries`. It stops at the first index it rejects and returns
/// how many it processed. Report that entry to `rejected` and go on behind it.
fn for_each_msr_batch(
    entries: &[kvm_msr_entry],
    mut ioctl: impl FnMut(&mut Msrs) -> Result<usize, VmmError>,
    mut done: impl FnMut(&[kvm_msr_entry]),
    mut rejected: impl FnMut(&kvm_msr_entry),
) -> Result<(), VmmError> {
    let mut rest = entries;
    while !rest.is_empty() {
        let batch = &rest[..rest.len().min(MSR_BATCH)];
        let mut msrs = Msrs::from_entries(batch).map_err(|_| VmmError::NoResources)?;
        let n = ioctl(&mut msrs)?.min(batch.len());
        done(&msrs.as_slice()[..n]);
        if n < batch.len() {
            rejected(&batch[n]);
            rest = &rest[n + 1..];
        } else {
            rest = &rest[n..];
        }
    }
    Ok(())
}

fn read_msrs(vcpu: &VcpuFd, indices: impl Iterator<Item = u32>) -> Result<Vec<kvm_msr_entry>, VmmError> {
    let wanted: Vec<_> = indices.map(|index| kvm_msr_entry { index, ..Default::default() }).collect();
    let mut found = Vec::with_capacity(wanted.len());
    for_each_msr_batch(
        &wanted,
        |msrs| vcpu.get_msrs(msrs).map_err(kvm_err),
        |read| found.extend_from_slice(read),
        |_| {}, // Not implemented for this CPU model.
    )?;
    Ok(found)
}

/// Entries of `initial` whose current value differs, keeping their order. Writing only those
/// leaves read-only and write-sensitive registers alone.
fn changed_msrs(initial: &[kvm_msr_entry], current: &[kvm_msr_entry]) -> Vec<kvm_msr_entry> {
    let current: std::collections::HashMap<u32, u64> = current.iter().map(|e| (e.index, e.data)).collect();
    initial.iter().filter(|e| current.get(&e.index) != Some(&e.data)).copied().collect()
}

/// Query the MSRs a vCPU reset must cover, before the process is confined.
pub fn query_reset_msrs(kvm: &Kvm, hyperv: bool) -> Result<Vec<u32>, VmmError> {
    let list = kvm.get_msr_index_list().map_err(kvm_err)?;
    Ok(reset_msr_indices(list.as_slice(), hyperv))
}

/// Everything about one vCPU, besides its general and segment registers, as KVM reported it
/// before the guest first ran.
pub struct VcpuBaseline {
    msrs: Vec<kvm_msr_entry>,
    lapic: kvm_lapic_state,
    events: kvm_vcpu_events,
    debug: kvm_debugregs,
    /// `None` on a host CPU without XSAVE.
    xcrs: Option<kvm_xcrs>,
    xsave: Box<kvm_xsave>,
}

impl VcpuBaseline {
    /// Call on the owning thread at the end of vCPU initialization.
    pub fn capture(vcpu: &VcpuFd, msr_indices: &[u32]) -> Result<Self, VmmError> {
        Ok(Self {
            msrs: read_msrs(vcpu, msr_indices.iter().copied())?,
            lapic: vcpu.get_lapic().map_err(kvm_err)?,
            events: vcpu.get_vcpu_events().map_err(kvm_err)?,
            debug: vcpu.get_debug_regs().map_err(kvm_err)?,
            xcrs: vcpu.get_xcrs().ok(),
            xsave: Box::new(vcpu.get_xsave().map_err(kvm_err)?),
        })
    }

    /// First half of a reset. The caller loads its `sregs` and `regs` next, then calls
    /// [`Self::restore_lapic`]: KVM rejects a LAPIC page in the wrong x2APIC mode.
    ///
    /// The vCPU must have completed its last exit (returned `EINTR` from `KVM_RUN`), or KVM
    /// would finish the old instruction on top of the new state.
    pub fn restore_before_regs(&self, vcpu_idx: u32, vcpu: &VcpuFd) -> Result<(), VmmError> {
        // Leaves SMM and any nested guest, and drops pending exceptions, NMIs and a latched INIT.
        vcpu.set_vcpu_events(&self.events).map_err(kvm_err)?;

        let current = read_msrs(vcpu, self.msrs.iter().map(|e| e.index))?;
        let mut failed = Vec::new();
        for_each_msr_batch(
            &changed_msrs(&self.msrs, &current),
            |msrs| vcpu.set_msrs(msrs).map_err(kvm_err),
            |_| {},
            |entry| failed.push(entry.index),
        )?;
        if let Some(msr) = failed.iter().find(|&&msr| must_restore(msr)) {
            return Err(VmmError::hypervisor(format!(
                "vCPU {vcpu_idx} MSR {msr:#x} rejected its reset value"
            )));
        }
        if !failed.is_empty() {
            eprintln!("guesthouse-vmm: vCPU {vcpu_idx} kept MSRs {failed:#x?} over the reset");
        }

        vcpu.set_debug_regs(&self.debug).map_err(kvm_err)?;
        if let Some(xcrs) = &self.xcrs {
            vcpu.set_xcrs(xcrs).map_err(kvm_err)?;
        }
        // SAFETY: KVM reads as many bytes as KVM_CAP_XSAVE2 reports. That exceeds this struct
        // only after a process opted into dynamic XSTATE features through arch_prctl, which
        // the VMM never does.
        unsafe { vcpu.set_xsave(&self.xsave) }.map_err(kvm_err)
    }

    /// Second half of a reset. Clears IRR, ISR and the timer along with the registers.
    pub fn restore_lapic(&self, vcpu: &VcpuFd) -> Result<(), VmmError> {
        vcpu.set_lapic(&self.lapic).map_err(kvm_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: u32, data: u64) -> kvm_msr_entry {
        kvm_msr_entry { index, data, ..Default::default() }
    }

    #[test]
    fn reset_msrs_leave_clocks_alone_and_hyperv_untouched_unless_enabled() {
        let listed =
            [MSR_IA32_TSC, 0x174, HV_GUEST_OS_ID, HV_SCONTROL, HV_TIME_REF_COUNT, 0x174, 0x4b56_4d01];
        let plain = reset_msr_indices(&listed, false);
        assert!(plain.iter().all(|msr| !HV_MSRS.contains(msr)));
        assert_eq!(plain.iter().filter(|&&msr| msr == 0x174).count(), 1);
        assert_eq!(plain[0], MSR_IA32_FEAT_CTL);
        assert!(plain.contains(&0x4b56_4d01) && plain.contains(&0x2ff));

        let hv = reset_msr_indices(&listed, true);
        let pos = |msr| hv.iter().position(|&m| m == msr).unwrap();
        assert!(pos(HV_HYPERCALL) < pos(HV_GUEST_OS_ID));
        assert!((0..16).all(|i| pos(HV_SINT0 + i) < pos(HV_SCONTROL)));
        assert!((0..4).all(|i| pos(HV_STIMER0_CONFIG + 2 * i) < pos(HV_STIMER0_CONFIG + 2 * i + 1)));
        for clock in [MSR_IA32_TSC, MSR_IA32_TSC_ADJUST, HV_TIME_REF_COUNT, HV_VP_RUNTIME] {
            assert!(!hv.contains(&clock), "{clock:#x} must keep running");
        }
    }

    #[test]
    fn msr_batches_continue_behind_every_rejected_index() {
        let entries: Vec<_> = (0..600).map(|i| entry(i, u64::from(i))).collect();
        let bad = [0, 254, 255, 256, 599];
        let (mut done, mut rejected) = (Vec::new(), Vec::new());
        for_each_msr_batch(
            &entries,
            |msrs| {
                assert!(msrs.as_slice().len() < 256, "KVM refuses a full list");
                let n = msrs.as_slice().iter().position(|e| bad.contains(&e.index));
                Ok(n.unwrap_or(msrs.as_slice().len()))
            },
            |batch| done.extend(batch.iter().map(|e| e.index)),
            |e| rejected.push(e.index),
        )
        .unwrap();
        assert_eq!(rejected, bad);
        assert_eq!(done, (0..600).filter(|i| !bad.contains(i)).collect::<Vec<_>>());
        assert!(for_each_msr_batch(&entries, |_| Err(VmmError::Busy), |_| {}, |_| {}).is_err());
    }

    #[test]
    fn only_msrs_the_guest_changed_are_written_back_in_order() {
        let initial = [entry(3, 0), entry(1, 5), entry(2, 7), entry(4, 9)];
        // MSR 4 became unreadable, so its state is unknown and must be written as well.
        let current = [entry(1, 5), entry(2, 8), entry(3, 1)];
        let changed: Vec<_> = changed_msrs(&initial, &current).iter().map(|e| (e.index, e.data)).collect();
        assert_eq!(changed, [(3, 0), (2, 7), (4, 9)]);
        assert!(must_restore(HV_SIMP) && must_restore(0x4b56_4d01) && !must_restore(0x174));
        assert!(must_restore(MSR_IA32_SMBASE), "the next guest's first SMI would enter the old one's SMRAM");
    }
}
