// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 KVM register ABI, instruction emulation, virtual timer and vGICv3.

mod vcpu;
mod vgic;

pub use vcpu::*;
pub use vgic::*;

use std::sync::{Arc, Mutex};

use super::KvmCaps;
use crate::error::VmmError;
use crate::hypervisor::VmClock;
use crate::isv0::{
    AddrMode, DecodedInsn, EmulError, FaultContext, Stage1MmuState, VcpuRegAccess, decode_insn, emulate_isv0,
    translate_va_to_ipa,
};
use crate::mem::GuestPhysReader;
use crate::mmio::MmioRouter;
use crate::os::host_counter_ticks;

/// ARM64 KVM_GET_ONE_REG / KVM_SET_ONE_REG IDs. The core register offset is
/// offsetof(struct kvm_regs, field) / sizeof(__u32), including FPSIMD padding.
pub struct Arm64RegId;

impl Arm64RegId {
    const ARM64: u64 = 0x6000_0000_0000_0000;
    const U64: u64 = 3 << 52;
    const U128: u64 = 4 << 52;
    const CORE: u64 = Self::ARM64 | (0x10 << 16);
    const SYS: u64 = Self::ARM64 | Self::U64 | (0x13 << 16);

    pub const X0: u64 = Self::CORE | Self::U64;
    pub const SP_EL0: u64 = Self::X0 + 62;
    pub const PC: u64 = Self::X0 + 64;
    pub const PSTATE: u64 = Self::X0 + 66;
    pub const SP_EL1: u64 = Self::X0 + 68;
    pub const V0: u64 = Self::CORE | Self::U128 | (336 / 4);

    pub const fn gpr(index: u8) -> Option<u64> {
        if index < 31 { Some(Self::X0 + 2 * index as u64) } else { None }
    }

    pub const fn simd(index: u8) -> Option<u64> {
        if index < 32 { Some(Self::V0 + 4 * index as u64) } else { None }
    }

    /// First slice of an SVE Z-register (for guests with the FPSIMD bank hidden).
    pub const fn sve_zreg(index: u8) -> u64 {
        Self::ARM64 | (8 << 52) | (0x15 << 16) | (((index & 31) as u64) << 5)
    }

    pub const fn sysreg(op0: u64, op1: u64, crn: u64, crm: u64, op2: u64) -> u64 {
        Self::SYS | ((op0 & 3) << 14) | ((op1 & 7) << 11) | ((crn & 15) << 7) | ((crm & 15) << 3) | (op2 & 7)
    }

    pub const SCTLR_EL1: u64 = Self::sysreg(3, 0, 1, 0, 0);
    pub const TCR_EL1: u64 = Self::sysreg(3, 0, 2, 0, 2);
    pub const TTBR0_EL1: u64 = Self::sysreg(3, 0, 2, 0, 0);
    pub const TTBR1_EL1: u64 = Self::sysreg(3, 0, 2, 0, 1);
    pub const MPIDR_EL1: u64 = Self::sysreg(3, 0, 0, 0, 5);
    pub const CNTFRQ_EL0: u64 = Self::sysreg(3, 3, 14, 0, 0);
    pub const CNTVCT_EL0: u64 = Self::sysreg(3, 3, 14, 0, 2);
    pub const CNTV_CVAL_EL0: u64 = Self::sysreg(3, 3, 14, 3, 2);
    pub const CNTV_CTL_EL0: u64 = Self::sysreg(3, 3, 14, 3, 1);
    // Linux UAPI asm/kvm.h deliberately preserves the original CNT/CVAL swap.
    pub const KVM_REG_ARM_TIMER_CNT: u64 = Self::CNTV_CVAL_EL0;
    pub const KVM_REG_ARM_TIMER_CVAL: u64 = Self::CNTVCT_EL0;
    pub const KVM_REG_ARM_TIMER_CTL: u64 = Self::CNTV_CTL_EL0;
}

const POWER_OFF: u32 = 1;
const PSCI_0_2: u32 = 1 << 2;
const PMU_V3: u32 = 1 << 3;
const SVE: u32 = 1 << 4;

pub fn build_vcpu_feature_mask(vcpu_idx: u32, caps: &KvmCaps, enable_pmu: bool, enable_sve: bool) -> u32 {
    let mut mask = PSCI_0_2;
    if vcpu_idx != 0 {
        mask |= POWER_OFF;
    }
    if enable_pmu && caps.arm_pmu_v3 {
        mask |= PMU_V3;
    }
    if enable_sve && caps.arm_sve {
        mask |= SVE;
    }
    mask
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64VcpuInitPlan {
    pub index: u32,
    pub features: u32,
    pub entry_pc: u64,
    pub boot_x0: u64,
}

impl Arm64VcpuInitPlan {
    pub fn new(
        index: u32,
        caps: &KvmCaps,
        enable_pmu: bool,
        enable_sve: bool,
        entry_pc: u64,
        boot_x0: u64,
    ) -> Result<Self, VmmError> {
        if !caps.arm_psci_0_2 {
            return Err(VmmError::unsupported("KVM_CAP_ARM_PSCI_0_2 is required"));
        }
        if index >= 256 || (caps.max_vcpus > 0 && index >= caps.max_vcpus) || !entry_pc.is_multiple_of(4) {
            return Err(VmmError::bad_argument("invalid ARM64 vCPU index or entry PC"));
        }
        Ok(Self {
            index,
            features: build_vcpu_feature_mask(index, caps, enable_pmu, enable_sve),
            entry_pc,
            boot_x0,
        })
    }
}

/// The shared emulator intentionally leaves instruction fetch and PC updates to its caller.
pub trait Arm64RegAccess: VcpuRegAccess {
    fn read_pc(&self) -> Result<u64, VmmError>;
    fn write_pc(&mut self, value: u64) -> Result<(), VmmError>;
}

/// KVM passes the IPA but no FAR_EL2. Reconstruct the starting VA from the
/// instruction, verify it through stage 1 and let isv0 enforce the page boundary.
fn access_va(regs: &dyn VcpuRegAccess, rn: u8, addr: AddrMode) -> Result<u64, VmmError> {
    let base = regs.read_base(rn)?;
    Ok(match addr {
        AddrMode::Offset(off) | AddrMode::PreIndex(off) => base.wrapping_add_signed(off),
        AddrMode::PostIndex(_) => base,
        AddrMode::RegOffset { rm, option, shift } => {
            let raw = regs.read_gpr(rm)?;
            let index = match option {
                2 => raw as u32 as u64,
                3 | 7 => raw,
                6 => raw as i32 as i64 as u64,
                _ => return Err(VmmError::IllegalGuestState),
            };
            base.wrapping_add(index.wrapping_shl(u32::from(shift)))
        }
    })
}

pub fn emulate_kvm_arm_nisv(
    esr_iss: u64,
    fault_ipa: u64,
    mmu: &Stage1MmuState,
    phys: &dyn GuestPhysReader,
    mmio: &MmioRouter,
    regs: &mut dyn Arm64RegAccess,
) -> Result<(), VmmError> {
    let pc = regs.read_pc()?;
    let insn_ipa = translate_va_to_ipa(mmu, pc, phys).ok_or(VmmError::IllegalGuestState)?;
    let mut bytes = [0; 4];
    if !pc.is_multiple_of(4) || !phys.read_phys(insn_ipa, &mut bytes) {
        return Err(VmmError::IllegalGuestState);
    }
    let insn = u32::from_le_bytes(bytes);
    let access = match decode_insn(insn).ok_or(VmmError::IllegalGuestState)? {
        DecodedInsn::Nop => None,
        DecodedInsn::GprSingle { rn, addr, size, .. } | DecodedInsn::SimdSingle { rn, addr, size, .. } => {
            Some((rn, addr, size))
        }
        DecodedInsn::GprPair { rn, addr, elem_size, .. }
        | DecodedInsn::SimdPair { rn, addr, elem_size, .. } => Some((rn, addr, elem_size * 2)),
    };
    let mut fault = FaultContext { fault_va: fault_ipa, fault_ipa, is_write: esr_iss & (1 << 6) != 0 };
    if let Some((rn, addr, size)) = access {
        fault.fault_va = access_va(regs, rn, addr)?;
        let start = translate_va_to_ipa(mmu, fault.fault_va, phys).ok_or(VmmError::IllegalGuestState)?;
        // A pair can fault on either element. Accept only the actual transfer on the reported page.
        if start >> 12 != fault_ipa >> 12
            || fault_ipa.wrapping_sub(start) >= size as u64
            || mmio.lookup(start, size).is_none()
        {
            return Err(VmmError::IllegalGuestState);
        }
    }
    emulate_isv0(insn, fault, regs, mmio).map_err(|e| match e {
        EmulError::Hv(err) => err,
        _ => VmmError::IllegalGuestState,
    })?;
    regs.write_pc(pc.wrapping_add(4))
}

/// Accessed only with all vCPUs quiesced. Reads and writes are in raw counter ticks.
pub trait Arm64VirtualCounter: Send + Sync {
    fn read_ticks(&self) -> Result<u64, VmmError>;
    fn restore_ticks(&self, ticks: u64) -> Result<(), VmmError>;
}

struct TimerState {
    paused: Option<u64>,
    offset_ns: u64,
}

/// Preserve the exact raw counter across stop/cont. Linux Kosm-Bus expects
/// CLOCK_MONOTONIC nanoseconds for the offset, independent of CNTFRQ_EL0.
pub struct Arm64VtimerTracker {
    counter: Arc<dyn Arm64VirtualCounter>,
    cntfrq_hz: u64,
    state: Mutex<TimerState>,
}

impl Arm64VtimerTracker {
    pub fn new(cntfrq_hz: u64, counter: Arc<dyn Arm64VirtualCounter>) -> Result<Self, VmmError> {
        if cntfrq_hz == 0 {
            return Err(VmmError::bad_argument("CNTFRQ_EL0 must be nonzero"));
        }
        let ticks = counter.read_ticks()?;
        let mut tracker =
            Self { counter, cntfrq_hz, state: Mutex::new(TimerState { paused: None, offset_ns: 0 }) };
        let offset = host_counter_ticks().saturating_sub(tracker.ticks_to_ns(ticks));
        tracker.state.get_mut().unwrap().offset_ns = offset;
        Ok(tracker)
    }

    pub fn ticks_to_ns(&self, ticks: u64) -> u64 {
        let ns = u128::from(ticks) * 1_000_000_000 / u128::from(self.cntfrq_hz);
        u64::try_from(ns).unwrap_or(u64::MAX)
    }

    pub fn is_paused(&self) -> bool {
        self.state.lock().unwrap().paused.is_some()
    }
}

impl VmClock for Arm64VtimerTracker {
    fn pause_clock(&self) -> Result<u64, VmmError> {
        let mut state = self.state.lock().unwrap();
        if let Some(ticks) = state.paused {
            return Ok(ticks);
        }
        let ticks = self.counter.read_ticks()?;
        state.paused = Some(ticks);
        Ok(ticks)
    }

    fn resume_clock(&self, paused_at: u64) -> Result<(), VmmError> {
        let mut state = self.state.lock().unwrap();
        if state.paused != Some(paused_at) {
            return Err(VmmError::bad_argument("stale ARM virtual counter snapshot"));
        }
        self.counter.restore_ticks(paused_at)?;
        state.offset_ns = host_counter_ticks().saturating_sub(self.ticks_to_ns(paused_at));
        state.paused = None;
        Ok(())
    }

    fn clock_offset(&self) -> u64 {
        self.state.lock().unwrap().offset_ns
    }

    fn guest_time_ns(&self) -> u64 {
        let state = self.state.lock().unwrap();
        match state.paused {
            Some(ticks) => self.ticks_to_ns(ticks),
            None => host_counter_ticks().saturating_sub(state.offset_ns),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GuestMemory, MmioDevice, layout::RAM_BASE};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn register_ids_match_arm64_uapi() {
        use Arm64RegId as R;
        assert_eq!(R::gpr(0), Some(0x6030_0000_0010_0000));
        assert_eq!(R::gpr(30), Some(0x6030_0000_0010_003c));
        assert_eq!(R::gpr(31), None);
        assert_eq!(R::SP_EL0, 0x6030_0000_0010_003e);
        assert_eq!(R::PC, 0x6030_0000_0010_0040);
        assert_eq!(R::PSTATE, 0x6030_0000_0010_0042);
        assert_eq!(R::SP_EL1, 0x6030_0000_0010_0044);
        assert_eq!(R::simd(0), Some(0x6040_0000_0010_0054));
        assert_eq!(R::simd(31), Some(0x6040_0000_0010_00d0));
        assert_eq!(R::simd(32), None);
        assert_eq!(R::SCTLR_EL1, 0x6030_0000_0013_c080);
        assert_eq!(R::TCR_EL1, 0x6030_0000_0013_c102);
        assert_eq!(R::TTBR0_EL1, 0x6030_0000_0013_c100);
        assert_eq!(R::TTBR1_EL1, 0x6030_0000_0013_c101);
        assert_eq!(R::MPIDR_EL1, 0x6030_0000_0013_c005);
        assert_eq!(R::CNTFRQ_EL0, 0x6030_0000_0013_df00);
        assert_eq!(R::CNTVCT_EL0, 0x6030_0000_0013_df02);
        assert_eq!(R::KVM_REG_ARM_TIMER_CNT, 0x6030_0000_0013_df1a);
        assert_eq!(R::KVM_REG_ARM_TIMER_CTL, 0x6030_0000_0013_df19);
        assert_eq!(R::KVM_REG_ARM_TIMER_CVAL, R::CNTVCT_EL0);
    }

    #[test]
    fn init_plans_require_psci_and_gate_optional_features() {
        let mut caps = KvmCaps::default();
        assert!(Arm64VcpuInitPlan::new(0, &caps, false, false, 0, 0).is_err());
        assert_eq!(build_vcpu_feature_mask(0, &caps, true, true), 4);
        caps.arm_psci_0_2 = true;
        caps.arm_sve = true;
        assert_eq!(build_vcpu_feature_mask(1, &caps, true, true), 0x15);
        caps.arm_pmu_v3 = true;
        assert_eq!(build_vcpu_feature_mask(0, &caps, true, false), 0xc);
        assert_eq!(build_vcpu_feature_mask(0, &caps, false, false), 4);
        let plan = Arm64VcpuInitPlan::new(3, &caps, true, true, 0, RAM_BASE).unwrap();
        assert_eq!(plan.features, 0x1d);
    }

    #[derive(Default)]
    struct Regs {
        x: [u64; 32],
        v: [[u8; 16]; 32],
        pc: u64,
    }

    impl VcpuRegAccess for Regs {
        fn read_gpr(&self, i: u8) -> Result<u64, VmmError> {
            Ok(if i == 31 { 0 } else { self.x[i as usize] })
        }
        fn write_gpr(&mut self, i: u8, v: u64) -> Result<(), VmmError> {
            if i != 31 {
                self.x[i as usize] = v;
            }
            Ok(())
        }
        fn read_base(&self, i: u8) -> Result<u64, VmmError> {
            Ok(self.x[i as usize])
        }
        fn write_base(&mut self, i: u8, v: u64) -> Result<(), VmmError> {
            self.x[i as usize] = v;
            Ok(())
        }
        fn read_simd(&self, i: u8) -> Result<[u8; 16], VmmError> {
            Ok(self.v[i as usize])
        }
        fn write_simd(&mut self, i: u8, v: [u8; 16]) -> Result<(), VmmError> {
            self.v[i as usize] = v;
            Ok(())
        }
    }
    impl Arm64RegAccess for Regs {
        fn read_pc(&self) -> Result<u64, VmmError> {
            Ok(self.pc)
        }
        fn write_pc(&mut self, pc: u64) -> Result<(), VmmError> {
            self.pc = pc;
            Ok(())
        }
    }

    #[derive(Default)]
    struct Pair([AtomicU64; 2]);
    impl MmioDevice for Pair {
        fn name(&self) -> &'static str {
            "test pair"
        }
        fn read(&self, off: u64, _: usize) -> u64 {
            self.0[off as usize / 8].load(Ordering::Relaxed)
        }
        fn write(&self, off: u64, _: usize, val: u64) {
            self.0[off as usize / 8].store(val, Ordering::Relaxed);
        }
    }

    const IO: u64 = 0x0900_0000;
    fn fixture() -> (GuestMemory, MmioRouter, Regs) {
        let mem = GuestMemory::new(65536).unwrap();
        let mut builder = MmioRouter::builder();
        builder.register(IO, 16, Arc::new(Pair::default()));
        let mut regs = Regs { pc: RAM_BASE, ..Default::default() };
        regs.x[2] = IO;
        (mem, builder.build().unwrap(), regs)
    }

    #[test]
    fn nisv_executes_ldr_str_ldp_stp_and_simd_without_replaying() {
        let (mem, bus, mut regs) = fixture();
        for (i, word) in [
            0xf900_0040, // str x0, [x2]
            0xf940_0043, // ldr x3, [x2]
            0xa900_0440, // stp x0, x1, [x2]
            0xa940_1444, // ldp x4, x5, [x2]
            0x3d80_0040, // str q0, [x2]
            0x3dc0_0041, // ldr q1, [x2]
        ]
        .into_iter()
        .enumerate()
        {
            mem.write_u32_le(RAM_BASE + 4 * i as u64, word).unwrap();
        }
        regs.x[0] = 0xfeed_0123_cafe_7890;
        regs.x[1] = 0xdead_beef;
        regs.v[0] = [0xba; 16];
        for (i, iss) in [64, 0, 64, 0, 64, 0].into_iter().enumerate() {
            emulate_kvm_arm_nisv(iss, IO, &Stage1MmuState::default(), &mem, &bus, &mut regs).unwrap();
            assert_eq!(regs.pc, RAM_BASE + 4 * (i as u64 + 1));
        }
        assert_eq!(regs.x[3], regs.x[0]);
        assert_eq!(&regs.x[4..6], &regs.x[0..2]);
        assert_eq!(regs.v[1], regs.v[0]);
    }

    #[test]
    fn nisv_mismatch_does_not_change_pc_or_device() {
        let (mem, bus, mut regs) = fixture();
        regs.x[0] = 42;
        mem.write_u32_le(RAM_BASE, 0xf900_0040).unwrap();
        for (iss, ipa) in [(0, IO), (64, IO + 8), (64, IO + 4096)] {
            assert!(
                emulate_kvm_arm_nisv(iss, ipa, &Stage1MmuState::default(), &mem, &bus, &mut regs).is_err()
            );
        }
        mem.write_u32_le(RAM_BASE, 0).unwrap();
        assert!(emulate_kvm_arm_nisv(64, IO, &Stage1MmuState::default(), &mem, &bus, &mut regs).is_err());
        assert_eq!(regs.pc, RAM_BASE);
        assert_eq!(bus.read(IO, 8), Some(0));
    }

    #[test]
    fn nisv_walks_both_pc_and_non_identity_mmio_va() {
        let (mem, bus, mut regs) = fixture();
        let table = RAM_BASE + 4096;
        // T0SZ=25, 4 KiB granule, two level-1 block mappings.
        mem.write_u64_le(table, RAM_BASE | 1).unwrap();
        mem.write_u64_le(table + 8, 1).unwrap();
        regs.pc = 0;
        regs.x[2] = RAM_BASE + IO;
        regs.x[0] = 123;
        mem.write_u32_le(RAM_BASE, 0xf900_0040).unwrap();
        let mmu = Stage1MmuState { sctlr_el1: 1, tcr_el1: 25, ttbr0_el1: table, ttbr1_el1: 0 };
        emulate_kvm_arm_nisv(64, IO, &mmu, &mem, &bus, &mut regs).unwrap();
        assert_eq!(bus.read(IO, 8), Some(123));
        assert_eq!(regs.pc, 4);
    }

    struct Counters([AtomicU64; 4]);
    impl Arm64VirtualCounter for Counters {
        fn read_ticks(&self) -> Result<u64, VmmError> {
            Ok(self.0[0].load(Ordering::Relaxed))
        }
        fn restore_ticks(&self, ticks: u64) -> Result<(), VmmError> {
            for c in &self.0 {
                c.store(ticks, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    #[test]
    fn stop_cont_preserves_raw_ticks_across_cpus_and_long_uptimes() {
        let counters = Arc::new(Counters(Default::default()));
        assert!(Arm64VtimerTracker::new(0, counters.clone()).is_err());
        let clock = Arm64VtimerTracker::new(24_000_000, counters.clone()).unwrap();
        assert_eq!(clock.ticks_to_ns(24_000_000), 1_000_000_000);
        assert_eq!(clock.ticks_to_ns(24_000_000_000_000), 1_000_000_000_000_000);
        assert_eq!(clock.ticks_to_ns(u64::MAX), u64::MAX);
        let mut last = 0;
        for ticks in [24_001, 48_002, 72_003] {
            counters.restore_ticks(ticks).unwrap();
            let frozen = clock.pause_clock().unwrap();
            assert_eq!(frozen, ticks);
            counters.restore_ticks(ticks + 2_400_000_000).unwrap();
            assert_eq!(clock.pause_clock().unwrap(), frozen);
            assert_eq!(clock.guest_time_ns(), clock.ticks_to_ns(ticks));
            assert!(clock.guest_time_ns() > last);
            last = clock.guest_time_ns();
            assert!(clock.resume_clock(frozen + 1).is_err());
            assert!(clock.is_paused());
            clock.resume_clock(frozen).unwrap();
            assert!(!clock.is_paused());
            for c in &counters.0 {
                assert_eq!(c.load(Ordering::Relaxed), ticks);
            }
        }
    }
}
