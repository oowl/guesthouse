// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 Hyper-V discovery, HVC decoding and userspace dispatch measurements.
//! No KVM dependency, so both calling conventions can be exercised on the host.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::devices::vmbus::{
    HV_X64_MSR_EOM, HV_X64_MSR_SCONTROL, HV_X64_MSR_SIEFP, HV_X64_MSR_SIMP, HV_X64_MSR_SINT0,
    HV_X64_MSR_SVERSION, HVCALL_POST_MESSAGE, HVCALL_SIGNAL_EVENT, SynicMsrUpdate,
};

pub const HYPERV_ARM64_VENDOR_ID: [u8; 8] = *b"MsHyperV";

// Arm DEN 0028, Vendor Specific Hypervisor Service discovery (SMCCC32).
pub const SMCCC_VENDOR_HYP_CALL_COUNT: u32 = 0x8600_ff00;
pub const SMCCC_VENDOR_HYP_CALL_UID: u32 = 0x8600_ff01;
pub const SMCCC_VENDOR_HYP_REVISION: u32 = 0x8600_ff03;
/// TLFS "Feature and Interface Discovery", in W0..W3 return order.
pub const HYPERV_ARM64_UID: [u32; 4] = [0x4d32_ba58, 0xcd24_4764, 0x8eef_6c75, 0x1659_7024];

pub const HV_SMCCC_FUNC_NUMBER: u32 = 1;
/// The TLFS uses a yielding SMCCC64 call even for Hyper-V register-fast input.
pub const HV_FUNC_ID: u32 = 0x4600_0000 | HV_SMCCC_FUNC_NUMBER;
/// Also intercept the fast SMCCC64 variant for the ABI experiment.
pub const HV_FUNC_ID_FAST: u32 = 0xc600_0000 | HV_SMCCC_FUNC_NUMBER;

pub const HVCALL_GET_VP_REGISTERS: u16 = 0x0050;
pub const HVCALL_SET_VP_REGISTERS: u16 = 0x0051;
pub const HVCALL_RETARGET_DEVICE_INTERRUPT: u16 = 0x007e;
pub const HV_HYPERCALL_FAST_BIT: u64 = 1 << 16;
pub const HV_HYPERCALL_REP_ONE: u64 = 1 << 32;
pub const HV_PARTITION_ID_SELF: u64 = u64::MAX;
pub const HV_VP_INDEX_SELF: u32 = u32::MAX - 1;

// TLFS HV_REGISTER_NAME and Linux include/hyperv/hvgdk_mini.h. SINTs
// precede SCONTROL here, unlike the x86 synthetic MSR numbering.
pub const HV_REGISTER_HYPERVISOR_VERSION: u32 = 0x0000_0100;
pub const HV_REGISTER_FEATURES: u32 = 0x0000_0200;
pub const HV_REGISTER_ENLIGHTENMENTS: u32 = 0x0000_0201;
pub const HV_REGISTER_IMPLEMENTATION_LIMITS: u32 = 0x0000_0202;
pub const HV_REGISTER_GUEST_OS_ID: u32 = 0x0009_0002;
pub const HV_REGISTER_VP_INDEX: u32 = 0x0009_0003;
pub const HV_REGISTER_SINT0: u32 = 0x000a_0000;
pub const HV_REGISTER_SINT1: u32 = HV_REGISTER_SINT0 + 1;
pub const HV_REGISTER_SINT2: u32 = HV_REGISTER_SINT0 + 2;
pub const HV_REGISTER_SINT3: u32 = HV_REGISTER_SINT0 + 3;
pub const HV_REGISTER_SINT4: u32 = HV_REGISTER_SINT0 + 4;
pub const HV_REGISTER_SINT5: u32 = HV_REGISTER_SINT0 + 5;
pub const HV_REGISTER_SINT6: u32 = HV_REGISTER_SINT0 + 6;
pub const HV_REGISTER_SINT7: u32 = HV_REGISTER_SINT0 + 7;
pub const HV_REGISTER_SINT8: u32 = HV_REGISTER_SINT0 + 8;
pub const HV_REGISTER_SINT9: u32 = HV_REGISTER_SINT0 + 9;
pub const HV_REGISTER_SINT10: u32 = HV_REGISTER_SINT0 + 10;
pub const HV_REGISTER_SINT11: u32 = HV_REGISTER_SINT0 + 11;
pub const HV_REGISTER_SINT12: u32 = HV_REGISTER_SINT0 + 12;
pub const HV_REGISTER_SINT13: u32 = HV_REGISTER_SINT0 + 13;
pub const HV_REGISTER_SINT14: u32 = HV_REGISTER_SINT0 + 14;
pub const HV_REGISTER_SINT15: u32 = HV_REGISTER_SINT0 + 15;
pub const HV_REGISTER_SCONTROL: u32 = 0x000a_0010;
pub const HV_REGISTER_SVERSION: u32 = 0x000a_0011;
pub const HV_REGISTER_SIEFP: u32 = 0x000a_0012;
pub const HV_REGISTER_SIMP: u32 = 0x000a_0013;
pub const HV_REGISTER_EOM: u32 = 0x000a_0014;
pub const HV_SYNIC_SINT_MASKED: u64 = 1 << 16;
pub const HV_SINT_POLLING: u64 = 1 << 18;
/// The vector is a field in each SINT register. The spike routes to the configured GIC INTID.
pub const HV_SYNIC_SINT_VECTOR_MASK: u64 = 0xff;

/// Read-only ARM64 discovery registers, packed as two 64-bit halves.
/// Linux reads features, privileges and miscellaneous features from words 0..3 of 0x200.
pub fn arm64_discovery_register(register: u32) -> Option<[u64; 2]> {
    // HV_PARTITION_PRIVILEGE_MASK, low and high words.
    const HV_MSR_SYNIC_AVAILABLE: u32 = 1 << 2;
    const HV_MSR_SYNTIMER_AVAILABLE: u32 = 1 << 3;
    const HV_MSR_HYPERCALL_AVAILABLE: u32 = 1 << 5;
    const HV_MSR_VP_INDEX_AVAILABLE: u32 = 1 << 6;
    const HV_POST_MESSAGES: u32 = 1 << 4;
    const HV_SIGNAL_EVENTS: u32 = 1 << 5;
    const HV_ACCESS_VP_REGISTERS: u32 = 1 << 17;
    // ARM64 HvRegisterPrivilegesAndFeaturesInfo bit 76.
    const HV_SINT_POLLING_AVAILABLE: u32 = 1 << 12;

    let [a, b, c, d] = match register {
        HV_REGISTER_HYPERVISOR_VERSION => [20_348, 10 << 16, 0, 0], // 10.0.20348
        HV_REGISTER_FEATURES => [
            HV_MSR_SYNIC_AVAILABLE
                | HV_MSR_SYNTIMER_AVAILABLE
                | HV_MSR_HYPERCALL_AVAILABLE
                | HV_MSR_VP_INDEX_AVAILABLE,
            HV_POST_MESSAGES | HV_SIGNAL_EVENTS | HV_ACCESS_VP_REGISTERS,
            HV_SINT_POLLING_AVAILABLE,
            0,
        ],
        HV_REGISTER_ENLIGHTENMENTS => [0; 4],
        HV_REGISTER_IMPLEMENTATION_LIMITS => [64, 64, 0, 0],
        _ => return None,
    };
    Some([u64::from(a) | (u64::from(b) << 32), u64::from(c) | (u64::from(d) << 32)])
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arm64HypercallFrame {
    pub regs: [u64; 18],
    pub imm: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm64HypercallAbi {
    SmcccHvc0,
    LegacyHvc1,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm64CallKind {
    CallCount,
    CallUid,
    Revision,
    GetVpRegisters,
    SetVpRegisters,
    PostMessage,
    SignalEvent,
    RetargetDeviceInterrupt,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedArm64Call {
    pub abi: Arm64HypercallAbi,
    pub kind: Arm64CallKind,
    pub control: u64,
}

impl DecodedArm64Call {
    /// Index of the first parameter following the Hyper-V control word.
    pub fn first_input(self) -> usize {
        1 + usize::from(self.abi == Arm64HypercallAbi::SmcccHvc0)
    }

    /// One fast GetVpRegisters result follows the two input pairs for SMCCC.
    /// Legacy HVC #1 places outputs at the end of X1..X16 (OpenVMM Arm64RegisterIo).
    pub fn vp_output(self) -> usize {
        if self.abi == Arm64HypercallAbi::SmcccHvc0 { 6 } else { 15 }
    }
}

/// Decode the instruction immediate before interpreting X0. Discovery calls
/// must not contribute to the count of guests selecting either Hyper-V ABI.
pub fn decode_arm64_hypercall(frame: &Arm64HypercallFrame) -> DecodedArm64Call {
    use Arm64CallKind as Kind;
    use Arm64HypercallAbi as Abi;

    let (abi, control) = match (frame.imm, frame.regs[0] as u32) {
        (0, HV_FUNC_ID | HV_FUNC_ID_FAST) => (Abi::SmcccHvc0, frame.regs[1]),
        (1, _) => (Abi::LegacyHvc1, frame.regs[0]),
        (imm, fid) => {
            let kind = match (imm, fid) {
                (0, SMCCC_VENDOR_HYP_CALL_COUNT) => Kind::CallCount,
                (0, SMCCC_VENDOR_HYP_CALL_UID) => Kind::CallUid,
                (0, SMCCC_VENDOR_HYP_REVISION) => Kind::Revision,
                _ => Kind::Unknown,
            };
            return DecodedArm64Call { abi: Abi::Unknown, kind, control: 0 };
        }
    };
    let kind = match control as u16 {
        HVCALL_GET_VP_REGISTERS => Kind::GetVpRegisters,
        HVCALL_SET_VP_REGISTERS => Kind::SetVpRegisters,
        HVCALL_POST_MESSAGE => Kind::PostMessage,
        HVCALL_SIGNAL_EVENT => Kind::SignalEvent,
        HVCALL_RETARGET_DEVICE_INTERRUPT => Kind::RetargetDeviceInterrupt,
        _ => Kind::Unknown,
    };
    DecodedArm64Call { abi, kind, control }
}

pub fn synic_msr(register: u32) -> Option<u32> {
    Some(match register {
        HV_REGISTER_SCONTROL => HV_X64_MSR_SCONTROL,
        HV_REGISTER_SVERSION => HV_X64_MSR_SVERSION,
        HV_REGISTER_SIEFP => HV_X64_MSR_SIEFP,
        HV_REGISTER_SIMP => HV_X64_MSR_SIMP,
        HV_REGISTER_EOM => HV_X64_MSR_EOM,
        HV_REGISTER_SINT0..=HV_REGISTER_SINT15 => HV_X64_MSR_SINT0 + (register - HV_REGISTER_SINT0),
        _ => return None,
    })
}

/// Translate a write using the calling VP's prior SCONTROL/SIEFP/SIMP snapshot.
/// SINT notifications carry the SINT value in the bridge's control field.
pub fn synic_msr_update(mut snapshot: SynicMsrUpdate, register: u32, value: u64) -> Option<SynicMsrUpdate> {
    snapshot.msr = synic_msr(register)?;
    match register {
        HV_REGISTER_SCONTROL | HV_REGISTER_SINT0..=HV_REGISTER_SINT15 => snapshot.control = value,
        HV_REGISTER_SIEFP => snapshot.evt_page = value,
        HV_REGISTER_SIMP => snapshot.msg_page = value,
        HV_REGISTER_EOM => {}
        _ => return None, // SVERSION is read-only.
    }
    Some(snapshot)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arm64CallStats {
    pub count: u64,
    pub min_ns: u64,
    pub max_ns: u64,
    pub mean_ns: u64,
}

struct Latency {
    count: AtomicU64,
    total: AtomicU64,
    min: AtomicU64,
    max: AtomicU64,
}

impl Default for Latency {
    fn default() -> Self {
        Self {
            count: AtomicU64::new(0),
            total: AtomicU64::new(0),
            min: AtomicU64::new(u64::MAX),
            max: AtomicU64::new(0),
        }
    }
}

impl Latency {
    fn record(&self, ns: u64) {
        self.total.fetch_add(ns, Ordering::Relaxed);
        self.min.fetch_min(ns, Ordering::Relaxed);
        self.max.fetch_max(ns, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Release);
    }

    fn snapshot(&self) -> Arm64CallStats {
        let count = self.count.load(Ordering::Acquire);
        if count == 0 {
            return Arm64CallStats::default();
        }
        Arm64CallStats {
            count,
            min_ns: self.min.load(Ordering::Relaxed),
            max_ns: self.max.load(Ordering::Relaxed),
            mean_ns: self.total.load(Ordering::Relaxed) / count,
        }
    }
}

/// Userspace dispatch times, excluding KVM exit/re-entry and asynchronous device work.
#[derive(Default)]
pub struct Arm64HvcTelemetry {
    smccc_hvc0: AtomicU64,
    legacy_hvc1: AtomicU64,
    all: Latency,
    get_vp_registers: Latency,
    set_vp_registers: Latency,
    post_message: Latency,
    signal_event: Latency,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arm64HvcSnapshot {
    pub smccc_hvc0: u64,
    pub legacy_hvc1: u64,
    pub all: Arm64CallStats,
    pub get_vp_registers: Arm64CallStats,
    pub set_vp_registers: Arm64CallStats,
    pub post_message: Arm64CallStats,
    pub signal_event: Arm64CallStats,
}

impl Arm64HvcTelemetry {
    pub fn record(&self, call: DecodedArm64Call, elapsed_ns: u64) {
        self.all.record(elapsed_ns);
        let counter = match call.abi {
            Arm64HypercallAbi::SmcccHvc0 => &self.smccc_hvc0,
            Arm64HypercallAbi::LegacyHvc1 => &self.legacy_hvc1,
            Arm64HypercallAbi::Unknown => return,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        match call.kind {
            Arm64CallKind::GetVpRegisters => self.get_vp_registers.record(elapsed_ns),
            Arm64CallKind::SetVpRegisters => self.set_vp_registers.record(elapsed_ns),
            Arm64CallKind::PostMessage => self.post_message.record(elapsed_ns),
            Arm64CallKind::SignalEvent => self.signal_event.record(elapsed_ns),
            _ => {}
        }
    }

    /// Exact after the vCPU threads quiesce. Live readers can see concurrent samples.
    pub fn snapshot(&self) -> Arm64HvcSnapshot {
        Arm64HvcSnapshot {
            smccc_hvc0: self.smccc_hvc0.load(Ordering::Relaxed),
            legacy_hvc1: self.legacy_hvc1.load(Ordering::Relaxed),
            all: self.all.snapshot(),
            get_vp_registers: self.get_vp_registers.snapshot(),
            set_vp_registers: self.set_vp_registers.snapshot(),
            post_message: self.post_message.snapshot(),
            signal_event: self.signal_event.snapshot(),
        }
    }
}
