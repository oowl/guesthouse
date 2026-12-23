// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Opt-in ARM64 KVM Hyper-V spike. Only the filter installation and IRQ ioctl
//! require ARM hardware. The dispatcher takes a captured X0..X17 frame.

use super::aarch64::{Arm64HypercallHandler, encode_arm64_kvm_irq_line};
use crate::arch::aarch64::hyperv::*;
use crate::devices::vmbus::{
    HV_EVENT_FLAGS_BYTE_COUNT, HV_MESSAGE_SIZE, HV_MESSAGE_TYPE_NONE, HV_STATUS_ACCESS_DENIED,
    HV_STATUS_INVALID_ALIGNMENT, HV_STATUS_INVALID_HYPERCALL_CODE, HV_STATUS_INVALID_HYPERCALL_INPUT,
    HV_STATUS_INVALID_PARAMETER, HV_STATUS_SUCCESS, HV_SYNIC_MAX_MSG_PAYLOAD, HV_SYNIC_SINT_COUNT,
    HV_X64_MSR_SCONTROL, HV_X64_MSR_SIEFP, HV_X64_MSR_SIMP, HV_X64_MSR_SINT0, HV_X64_MSR_SINT15,
    HVCALL_POST_MESSAGE, HVCALL_SIGNAL_EVENT, HypercallInfo, SynicBackend, SynicMsrUpdate, VmbusExitHandler,
};
use crate::error::VmmError;
use crate::isv0::VcpuRegAccess;
use crate::mem::GuestMemory;
pub use crate::probe::{KVM_ARM_VM_SMCCC_CTRL, KVM_ARM_VM_SMCCC_FILTER};
#[cfg(target_arch = "aarch64")]
use kvm_ioctls::VmFd;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const KVM_SMCCC_FILTER_FWD_TO_USER: u8 = 2;

/// Linux arch/arm64/include/uapi/asm/kvm.h, available here for host-side tests too.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmSmcccFilter {
    pub base: u32,
    pub nr_functions: u32,
    pub action: u8,
    pub pad: [u8; 15],
}

impl KvmSmcccFilter {
    const fn forward(base: u32, nr_functions: u32) -> Self {
        Self { base, nr_functions, action: KVM_SMCCC_FILTER_FWD_TO_USER, pad: [0; 15] }
    }
}

pub const HYPERV_SMCCC_FILTERS: [KvmSmcccFilter; 3] = [
    KvmSmcccFilter::forward(SMCCC_VENDOR_HYP_CALL_COUNT, 0x100),
    KvmSmcccFilter::forward(HV_FUNC_ID, 1),
    KvmSmcccFilter::forward(HV_FUNC_ID_FAST, 1),
];

// KVM matches W0, irrespective of the HVC immediate. Catch only the
// supported legacy control words as well, so HVC #1 can be observed.
const LEGACY_FILTERS: [KvmSmcccFilter; 3] = [
    KvmSmcccFilter::forward(HV_HYPERCALL_FAST_BIT as u32 | HVCALL_GET_VP_REGISTERS as u32, 2),
    KvmSmcccFilter::forward(HVCALL_POST_MESSAGE as u32, 2),
    KvmSmcccFilter::forward(HV_HYPERCALL_FAST_BIT as u32 | HVCALL_SIGNAL_EVENT as u32, 1),
];

/// Install once before KVM_RUN. Discard the VM on partial failure, since
/// installed filter ranges cannot be overwritten.
#[cfg(target_arch = "aarch64")]
pub fn install_hyperv_smccc_filter(vm_fd: &VmFd) -> Result<(), VmmError> {
    for filter in HYPERV_SMCCC_FILTERS.iter().chain(&LEGACY_FILTERS) {
        let attr = kvm_bindings::kvm_device_attr {
            flags: 0,
            group: KVM_ARM_VM_SMCCC_CTRL,
            attr: KVM_ARM_VM_SMCCC_FILTER,
            addr: std::ptr::from_ref(filter) as u64,
        };
        vm_fd.set_device_attr(&attr).map_err(super::kvm_err)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm64SynicIrqMode {
    Ppi { intid: u32 },
    Spi { intid: u32 },
}

impl Arm64SynicIrqMode {
    pub fn kvm_irq(self, vp: u32) -> Result<u32, VmmError> {
        match self {
            Self::Ppi { intid: intid @ 16..=31 } => encode_arm64_kvm_irq_line(intid, vp),
            Self::Spi { .. } if vp != 0 => {
                Err(VmmError::bad_argument("SynIC SPI delivery requires a single VP (VP 0)"))
            }
            Self::Spi { intid: intid @ 32..=1019 } => encode_arm64_kvm_irq_line(intid, 0),
            _ => Err(VmmError::bad_argument("SynIC INTID does not match PPI/SPI mode")),
        }
    }
}

/// Receives the complete KVM_IRQ_LINE irq field, including the VP for PPIs.
pub trait Arm64IrqInjector: Send + Sync {
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError>;
}

#[cfg(target_arch = "aarch64")]
impl Arm64IrqInjector for VmFd {
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        VmFd::set_irq_line(self, irq, level).map_err(super::kvm_err)
    }
}

struct SynicVp {
    pages: SynicMsrUpdate,
    sints: [u64; HV_SYNIC_SINT_COUNT],
}

impl SynicVp {
    fn new(vcpu_idx: u32) -> Self {
        Self {
            pages: SynicMsrUpdate { vcpu_idx, ..Default::default() },
            sints: [HV_SYNIC_SINT_MASKED; HV_SYNIC_SINT_COUNT],
        }
    }

    fn read(&self, reg: u32) -> Option<u64> {
        Some(match reg {
            HV_REGISTER_VP_INDEX => u64::from(self.pages.vcpu_idx),
            HV_REGISTER_SVERSION => 1,
            HV_REGISTER_SCONTROL => self.pages.control,
            HV_REGISTER_SIEFP => self.pages.evt_page,
            HV_REGISTER_SIMP => self.pages.msg_page,
            HV_REGISTER_EOM => 0,
            HV_REGISTER_SINT0..=HV_REGISTER_SINT15 => self.sints[(reg - HV_REGISTER_SINT0) as usize],
            _ => return None,
        })
    }
}

#[derive(Clone, Copy)]
enum Page {
    Messages,
    Events,
}

const _: () = assert!(HV_MESSAGE_SIZE == HV_EVENT_FLAGS_BYTE_COUNT);

pub struct Arm64UserspaceSynic {
    mem: Arc<GuestMemory>,
    mode: Arm64SynicIrqMode,
    irq: Arc<dyn Arm64IrqInjector>,
    // Serialize all producers, including VPs that alias guest-selected pages.
    vps: Mutex<Vec<SynicVp>>,
    num_vcpus: u32,
    // Preserve the caller's fd for unregistration and hold an independent reference for kicks.
    eventfds: Mutex<HashMap<u32, (RawFd, File)>>,
}

impl Arm64UserspaceSynic {
    pub fn new(
        mem: Arc<GuestMemory>,
        num_vcpus: u32,
        mode: Arm64SynicIrqMode,
        irq: Arc<dyn Arm64IrqInjector>,
    ) -> Result<Arc<Self>, VmmError> {
        if !(1..=256).contains(&num_vcpus) {
            return Err(VmmError::bad_argument("ARM64 VMBus requires 1..=256 vCPUs"));
        }
        // Check the highest target up front. KVM_IRQ_LINE cannot direct an SPI to a VP.
        mode.kvm_irq(num_vcpus - 1)?;
        Ok(Arc::new(Self {
            mem,
            mode,
            irq,
            num_vcpus,
            vps: Mutex::new((0..num_vcpus).map(SynicVp::new).collect()),
            eventfds: Mutex::default(),
        }))
    }

    /// The closure returns whether this publication needs a new interrupt.
    fn publish(
        &self,
        vp: u32,
        sint: u8,
        page: Page,
        write: impl FnOnce(u64) -> Result<bool, VmmError>,
    ) -> Result<(), VmmError> {
        let vps = self.vps.lock().unwrap();
        let state = vps.get(vp as usize).ok_or_else(|| VmmError::bad_argument("invalid SynIC VP"))?;
        let source =
            state.sints.get(usize::from(sint)).ok_or_else(|| VmmError::bad_argument("invalid SINT"))?;
        let masked = source & HV_SYNIC_SINT_MASKED != 0;
        // Polling allows delivery even when masked, but never pulses the GIC.
        let polling = source & HV_SINT_POLLING != 0;
        let descriptor = match page {
            Page::Messages => state.pages.msg_page,
            Page::Events if masked && !polling => return Err(VmmError::NoDevice),
            Page::Events => state.pages.evt_page,
        };
        if state.pages.control & 1 == 0 || descriptor & 1 == 0 {
            return Err(VmmError::NoDevice);
        }
        if descriptor & 0xffe != 0 {
            return Err(VmmError::bad_argument("unaligned SynIC page"));
        }
        let gpa = (descriptor & !0xfff) + u64::from(sint) * HV_MESSAGE_SIZE as u64;
        let notify = {
            // Validate the whole slot before the first write and keep the transfer
            // in flight across the individual GuestMemory accesses.
            let _dma = self.mem.begin_dma();
            self.mem.checked_offset(gpa, HV_MESSAGE_SIZE).ok_or(VmmError::Denied)?;
            write(gpa)?
        };
        if notify && !masked && !polling {
            let irq = self.mode.kvm_irq(vp)?;
            self.irq.set_irq_line(irq, true)?;
            self.irq.set_irq_line(irq, false)?;
        }
        Ok(())
    }

    fn kick_eventfd(&self, connection: u32) -> io::Result<bool> {
        let mut active = self.eventfds.lock().unwrap();
        let Some((_, event)) = active.get_mut(&connection) else {
            return Ok(false);
        };
        event.write_all(&1u64.to_ne_bytes())?;
        Ok(true)
    }
}

impl SynicBackend for Arm64UserspaceSynic {
    fn num_vcpus(&self) -> Option<u32> {
        Some(self.num_vcpus)
    }

    fn post_message(&self, vp: u32, sint: u8, msg_type: u32, payload: &[u8]) -> Result<(), VmmError> {
        if msg_type == HV_MESSAGE_TYPE_NONE || payload.len() > HV_SYNIC_MAX_MSG_PAYLOAD {
            return Err(VmmError::bad_argument("invalid SynIC message"));
        }
        self.publish(vp, sint, Page::Messages, |gpa| {
            if self.mem.read_u32_le(gpa).ok_or(VmmError::Denied)? != HV_MESSAGE_TYPE_NONE {
                // MessagePending is bit 0 of byte 5. Recheck ownership in case
                // the guest freed the slot without seeing the request for EOM.
                let header = self.mem.read_u32_le(gpa + 4).ok_or(VmmError::Denied)?;
                self.mem.write_u32_le(gpa + 4, header | (1 << 8)).ok_or(VmmError::Denied)?;
                fence(Ordering::SeqCst);
                if self.mem.read_u32_le(gpa).ok_or(VmmError::Denied)? != HV_MESSAGE_TYPE_NONE {
                    return Err(VmmError::Busy);
                }
            }
            fence(Ordering::Acquire);
            let mut slot = [0; HV_MESSAGE_SIZE];
            slot[4] = payload.len() as u8;
            slot[8..16].copy_from_slice(&u64::from(vp).to_le_bytes());
            slot[16..16 + payload.len()].copy_from_slice(payload);
            self.mem.write_bytes(gpa + 4, &slot[4..]).ok_or(VmmError::Denied)?;
            // Release the slot to the guest only after the header and payload are complete.
            fence(Ordering::Release);
            self.mem.write_u32_le(gpa, msg_type).ok_or(VmmError::Denied)?;
            Ok(true)
        })
    }

    fn signal_event_flag(&self, vp: u32, sint: u8, flag: u16) -> Result<(), VmmError> {
        if usize::from(flag) >= HV_EVENT_FLAGS_BYTE_COUNT * 8 {
            return Err(VmmError::bad_argument("invalid SynIC event flag"));
        }
        self.publish(vp, sint, Page::Events, |gpa| {
            let addr = gpa + u64::from(flag / 32) * 4;
            let bit = 1u32 << (flag % 32);
            let flags = self.mem.read_u32_le(addr).ok_or(VmmError::Denied)?;
            if flags & bit != 0 {
                return Ok(false);
            }
            fence(Ordering::Release);
            self.mem.write_u32_le(addr, flags | bit).ok_or(VmmError::Denied)?;
            Ok(true)
        })
    }

    fn register_eventfd(&self, conn_id: u32, fd: RawFd) -> Result<(), VmmError> {
        if fd < 0 || conn_id > 0x00ff_ffff {
            return Err(VmmError::bad_argument("invalid VMBus eventfd or connection ID"));
        }
        let mut active = self.eventfds.lock().unwrap();
        if active.contains_key(&conn_id) {
            return Err(VmmError::Exists);
        }
        // SAFETY: this operation takes an integer fd and returns a fresh descriptor on success.
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: the successful duplication transferred ownership to this registration.
        let event = unsafe { File::from_raw_fd(dup) };
        active.insert(conn_id, (fd, event));
        Ok(())
    }

    fn unregister_eventfd(&self, conn_id: u32, fd: RawFd) -> Result<(), VmmError> {
        let mut active = self.eventfds.lock().unwrap();
        if active.get(&conn_id).is_none_or(|(registered, _)| *registered != fd) {
            return Err(VmmError::bad_argument("stale VMBus eventfd registration"));
        }
        active.remove(&conn_id);
        Ok(())
    }

    fn on_synic_msr(&self, update: SynicMsrUpdate) {
        let mut vps = self.vps.lock().unwrap();
        let Some(vp) = vps.get_mut(update.vcpu_idx as usize) else { return };
        match update.msr {
            HV_X64_MSR_SCONTROL | HV_X64_MSR_SIMP | HV_X64_MSR_SIEFP => vp.pages = update,
            HV_X64_MSR_SINT0..=HV_X64_MSR_SINT15 => {
                vp.sints[(update.msr - HV_X64_MSR_SINT0) as usize] = update.control;
            }
            _ => {} // EOM is consumed by VmbusBridge after this callback.
        }
    }
}

/// Dispatch one captured HVC at a time per VP. As on x86, the exit handler
/// must forward SynIC notifications to the same backend (as VmbusBridge does).
pub struct Arm64HypervSpikeDispatcher {
    synic: Arc<Arm64UserspaceSynic>,
    handler: Arc<dyn VmbusExitHandler>,
    guest_os_id: AtomicU64,
    pub telemetry: Arm64HvcTelemetry,
}

impl Arm64HypervSpikeDispatcher {
    pub fn new(synic: Arc<Arm64UserspaceSynic>, handler: Arc<dyn VmbusExitHandler>) -> Self {
        Self { synic, handler, guest_os_id: AtomicU64::new(0), telemetry: Arm64HvcTelemetry::default() }
    }

    /// Write results back to the ABI registers, also returning X0 to the caller.
    pub fn dispatch_hvc(&self, vcpu_idx: u32, frame: &mut Arm64HypercallFrame) -> u64 {
        let start = Instant::now();
        let call = decode_arm64_hypercall(frame);
        let result = self.dispatch(vcpu_idx, call, &mut frame.regs).unwrap_or_else(u64::from);
        frame.regs[0] = result;
        self.telemetry.record(call, start.elapsed().as_nanos() as u64);
        result
    }

    fn dispatch(&self, vp: u32, call: DecodedArm64Call, regs: &mut [u64; 18]) -> Result<u64, u16> {
        use Arm64CallKind as Kind;
        if vp >= self.synic.num_vcpus {
            return Err(HV_STATUS_INVALID_PARAMETER);
        }
        match call.kind {
            // The spike accepts two SMCCC64 entry points and reports service revision 1.0.
            Kind::CallCount => Ok(2),
            Kind::CallUid => {
                regs[..4].copy_from_slice(&HYPERV_ARM64_UID.map(u64::from));
                Ok(regs[0])
            }
            Kind::Revision => {
                regs[1] = 0;
                Ok(1)
            }
            Kind::GetVpRegisters | Kind::SetVpRegisters => self.vp_register(vp, call, regs),
            Kind::PostMessage | Kind::SignalEvent => {
                if self.guest_os_id.load(Ordering::Acquire) == 0 {
                    return Err(HV_STATUS_ACCESS_DENIED);
                }
                let first = call.first_input();
                let mut info = HypercallInfo {
                    vcpu_idx: vp,
                    input: call.control,
                    params: [regs[first], regs[first + 1]],
                    longmode: true,
                    signal_event_inlined: false,
                };
                if call.kind == Kind::SignalEvent {
                    if call.control >> 17 != 0 {
                        return Err(HV_STATUS_INVALID_HYPERCALL_INPUT);
                    }
                    if call.control & HV_HYPERCALL_FAST_BIT == 0 {
                        let gpa = info.params[0];
                        if !gpa.is_multiple_of(8) {
                            return Err(HV_STATUS_INVALID_ALIGNMENT);
                        }
                        // Snapshot slow input once, including on the fallback path.
                        info.params[0] =
                            self.synic.mem.read_u64_le(gpa).ok_or(HV_STATUS_INVALID_PARAMETER)?;
                        info.signal_event_inlined = true;
                    }
                    // VMBus eventfds are dedicated to flag zero. Defer other
                    // flags and unbound connections to the bridge for validation.
                    if let Ok(id) = u32::try_from(info.params[0])
                        && self.synic.kick_eventfd(id).map_err(|_| HV_STATUS_INVALID_PARAMETER)?
                    {
                        return Ok(u64::from(HV_STATUS_SUCCESS));
                    }
                }
                Ok(self.handler.on_hypercall(info))
            }
            Kind::Unknown if call.abi == Arm64HypercallAbi::Unknown => Ok(u64::MAX), // SMCCC_NOT_SUPPORTED
            Kind::RetargetDeviceInterrupt | Kind::Unknown => Err(HV_STATUS_INVALID_HYPERCALL_CODE),
        }
    }

    /// Single-repetition register-fast form used by Linux arm64/hyperv/hv_core.c.
    /// The input contains a 16-byte VP header followed by the register name.
    /// For Set, the 128-bit register value starts at byte 32.
    fn vp_register(&self, vp: u32, call: DecodedArm64Call, regs: &mut [u64; 18]) -> Result<u64, u16> {
        if call.control & !0xffff != (HV_HYPERCALL_FAST_BIT | HV_HYPERCALL_REP_ONE) {
            return Err(HV_STATUS_INVALID_HYPERCALL_INPUT);
        }
        let first = call.first_input();
        let input = &regs[first..];
        if input[0] != HV_PARTITION_ID_SELF
            || (input[1] != u64::from(HV_VP_INDEX_SELF) && input[1] != u64::from(vp))
        {
            return Err(HV_STATUS_ACCESS_DENIED);
        }
        let register = input[2] as u32;
        let discovery = arm64_discovery_register(register);
        if call.kind == Arm64CallKind::GetVpRegisters {
            let value = if let Some(value) = discovery {
                value
            } else if register == HV_REGISTER_GUEST_OS_ID {
                [self.guest_os_id.load(Ordering::Acquire), 0]
            } else {
                let lo = self.synic.vps.lock().unwrap()[vp as usize]
                    .read(register)
                    .ok_or(HV_STATUS_INVALID_PARAMETER)?;
                [lo, 0]
            };
            let output = call.vp_output();
            regs[output..output + 2].copy_from_slice(&value);
        } else {
            if discovery.is_some() {
                return Err(HV_STATUS_ACCESS_DENIED);
            }
            let value = input[4];
            match register {
                HV_REGISTER_GUEST_OS_ID => {
                    // TLFS requires the boot VP to write this partition-wide register.
                    if vp != 0 {
                        return Err(HV_STATUS_ACCESS_DENIED);
                    }
                    self.guest_os_id.store(value, Ordering::Release);
                }
                HV_REGISTER_VP_INDEX | HV_REGISTER_SVERSION => return Err(HV_STATUS_ACCESS_DENIED),
                HV_REGISTER_SIMP | HV_REGISTER_SIEFP if value & 0xffe != 0 => {
                    return Err(HV_STATUS_INVALID_PARAMETER);
                }
                _ => {
                    // Release the state lock before the bridge calls back into
                    // the SynIC, particularly when EOM drains pending offers.
                    let snapshot = self.synic.vps.lock().unwrap()[vp as usize].pages;
                    let update =
                        synic_msr_update(snapshot, register, value).ok_or(HV_STATUS_INVALID_PARAMETER)?;
                    self.handler.on_synic_msr(update);
                }
            }
        }
        Ok(HV_HYPERCALL_REP_ONE) // Success, one repetition completed.
    }
}

/// KVM_EXIT_HYPERCALL reports W0 and an SMC flag, but omits imm16. On this
/// path the legacy ABI is inferred from the narrowly filtered W0 values.
/// Time the register ioctls as well as dispatch, without fetching unused GPRs.
impl Arm64HypercallHandler for Arm64HypervSpikeDispatcher {
    fn handle(
        &self,
        vcpu_index: u32,
        function: u32,
        smc: bool,
        regs: &mut dyn VcpuRegAccess,
    ) -> Result<(), VmmError> {
        use Arm64CallKind as Kind;
        let start = Instant::now();
        let mut frame = Arm64HypercallFrame::default();
        frame.regs[0] = u64::from(function);
        if !smc && matches!(function, HV_FUNC_ID | HV_FUNC_ID_FAST) {
            frame.regs[1] = regs.read_gpr(1)?;
        } else if !smc && LEGACY_FILTERS.iter().any(|f| (f.base..f.base + f.nr_functions).contains(&function))
        {
            frame.imm = 1;
            frame.regs[0] = regs.read_gpr(0)?; // Includes RepCount and RepStart.
        } else if !(SMCCC_VENDOR_HYP_CALL_COUNT..=0x8600_ffff).contains(&function) {
            return regs.write_gpr(0, u64::MAX);
        }
        let call = decode_arm64_hypercall(&frame);
        let count = match call.kind {
            Kind::PostMessage | Kind::SignalEvent => 2,
            Kind::GetVpRegisters => 3,
            Kind::SetVpRegisters => 5,
            _ => 0,
        };
        let first = call.first_input();
        for (i, value) in frame.regs.iter_mut().enumerate().skip(first).take(count) {
            *value = regs.read_gpr(i as u8)?;
        }
        let result = self.dispatch(vcpu_index, call, &mut frame.regs).unwrap_or_else(u64::from);
        let outputs = match call.kind {
            Kind::CallUid => 1..4,
            Kind::Revision => 1..2,
            Kind::GetVpRegisters if result == HV_HYPERCALL_REP_ONE => call.vp_output()..call.vp_output() + 2,
            _ => 0..0,
        };
        for i in outputs {
            regs.write_gpr(i as u8, frame.regs[i])?;
        }
        regs.write_gpr(0, result)?;
        self.telemetry.record(call, start.elapsed().as_nanos() as u64);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
