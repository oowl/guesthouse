// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Hyper-V Synthetic Interrupt Controller (SynIC) contract & protocol constants shared between
//! KVM Hyper-V bindings (`hypervisor/kvm/hyperv.rs`) and the VMBus bridge (`devices/vmbus`).

use std::os::fd::RawFd;

use crate::error::VmmError;

#[cfg(target_os = "linux")]
pub(crate) fn new_eventfd() -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;

    // SAFETY: eventfd takes no pointers and returns a fresh descriptor.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: take sole ownership of the new eventfd.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

pub const HV_SYNIC_SINT_COUNT: usize = 16;
pub const HV_SYNIC_MAX_MSG_PAYLOAD: usize = 240;
pub const HV_MESSAGE_TYPE_NONE: u32 = 0;
pub const HV_MESSAGE_TYPE_VMBUS: u32 = 1;
pub const HV_MESSAGE_SIZE: usize = 256;
pub const HV_EVENT_FLAGS_BYTE_COUNT: usize = 256;

pub const HV_STATUS_SUCCESS: u16 = 0x0000;
pub const HV_STATUS_INVALID_HYPERCALL_CODE: u16 = 0x0002;
pub const HV_STATUS_INVALID_HYPERCALL_INPUT: u16 = 0x0003;
pub const HV_STATUS_INVALID_ALIGNMENT: u16 = 0x0004;
pub const HV_STATUS_INVALID_PARAMETER: u16 = 0x0005;
pub const HV_STATUS_ACCESS_DENIED: u16 = 0x0006;
pub const HV_STATUS_INVALID_CONNECTION_ID: u16 = 0x0012;
pub const HV_STATUS_INSUFFICIENT_BUFFERS: u16 = 0x0013;

pub const HVCALL_POST_MESSAGE: u16 = 0x005C;
pub const HVCALL_SIGNAL_EVENT: u16 = 0x005D;

pub const HV_X64_MSR_SCONTROL: u32 = 0x4000_0080;
pub const HV_X64_MSR_SVERSION: u32 = 0x4000_0081;
pub const HV_X64_MSR_SIEFP: u32 = 0x4000_0082;
pub const HV_X64_MSR_SIMP: u32 = 0x4000_0083;
pub const HV_X64_MSR_EOM: u32 = 0x4000_0084;
pub const HV_X64_MSR_SINT0: u32 = 0x4000_0090;
pub const HV_X64_MSR_SINT15: u32 = 0x4000_009F;

pub const VMBUS_MESSAGE_SINT: u8 = 2;
pub const VMBUS_MESSAGE_CONNECTION_ID: u32 = 1;
pub const VMBUS_MESSAGE_CONNECTION_ID_4: u32 = 4;
pub const VMBUS_EVENT_CONNECTION_ID: u32 = 2;

/// SynIC MSR update forwarded from `KVM_EXIT_HYPERV_SYNIC`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SynicMsrUpdate {
    pub vcpu_idx: u32,
    pub msr: u32,
    pub control: u64,
    pub evt_page: u64,
    pub msg_page: u64,
}

/// Guest Hyper-V hypercall forwarded from `KVM_EXIT_HYPERV_HCALL`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HypercallInfo {
    pub vcpu_idx: u32,
    pub input: u64,
    pub params: [u64; 2],
    pub longmode: bool,
    /// True when the hypervisor (Linux KVM) has already dereferenced slow `HvSignalEvent`
    /// input from guest memory and placed `(flag_number << 32) | connection_id` in `params[0]`.
    pub signal_event_inlined: bool,
}

/// Hypervisor-backed SynIC delivery interface consumed by [`super::VmbusBridge`].
pub trait SynicBackend: Send + Sync {
    /// VM topology, if available. Otherwise the bridge accepts targets up to
    /// the highest VP observed on a hypervisor exit.
    fn num_vcpus(&self) -> Option<u32> {
        None
    }

    /// Post a Hyper-V SynIC message into `vp_index`'s SIMP slot `sint` and raise its SINT IRQ.
    /// Set message_pending before returning [`VmmError::Busy`] for an occupied
    /// slot so the guest will issue EOM and the bridge can retry delivery.
    fn post_message(&self, vp_index: u32, sint: u8, msg_type: u32, payload: &[u8]) -> Result<(), VmmError>;

    /// Atomically set bit `flag` (`0..2048`) in `vp_index`'s SIEFP page for `sint` and raise SINT.
    fn signal_event_flag(&self, vp_index: u32, sint: u8, flag: u16) -> Result<(), VmmError>;

    /// Register a kernel `eventfd` for fast `HvSignalEvent(conn_id)` delivery (`KVM_HYPERV_EVENTFD`).
    fn register_eventfd(&self, conn_id: u32, fd: RawFd) -> Result<(), VmmError>;

    /// Unregister a previously bound `KVM_HYPERV_EVENTFD` connection ID.
    fn unregister_eventfd(&self, conn_id: u32, fd: RawFd) -> Result<(), VmmError>;

    /// Record a guest SynIC MSR write (`SCONTROL`, `SIMP`, `SIEFP`, `SINTx`, `EOM`) for `vcpu_idx`.
    fn on_synic_msr(&self, update: SynicMsrUpdate);

    /// Forget the message and event pages of every VP on a guest reset. The MSRs behind them
    /// are cleared by the hypervisor without a notification.
    fn reset(&self) {}

    /// Optional `(vp_index, RawFd)` eventfds signaled by KVM (`KVM_IRQFD_FLAG_RESAMPLE`) when
    /// the guest acknowledges a message SINT via `HV_X64_MSR_EOM`. The backend keeps these
    /// nonblocking descriptors open for its lifetime.
    fn eom_resample_fds(&self) -> Vec<(u32, RawFd)> {
        Vec::new()
    }
}

/// Exit handler invoked by KVM vCPU threads on `VcpuExit::Hyperv`.
pub trait VmbusExitHandler: Send + Sync {
    /// Handle `KVM_EXIT_HYPERV_SYNIC` MSR notifications (including `EOM` message drain kicks).
    fn on_synic_msr(&self, update: SynicMsrUpdate);

    /// Handle `KVM_EXIT_HYPERV_HCALL` (`HvPostMessage`, `HvSignalEvent`) and return Hyper-V status.
    fn on_hypercall(&self, call: HypercallInfo) -> u64;
}

/// No-op SynIC backend used when Hyper-V SynIC is disabled or in unit tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopSynicBackend;

impl SynicBackend for NoopSynicBackend {
    fn post_message(
        &self,
        _vp_index: u32,
        _sint: u8,
        _msg_type: u32,
        _payload: &[u8],
    ) -> Result<(), VmmError> {
        Err(VmmError::unsupported("Hyper-V SynIC is not enabled"))
    }

    fn signal_event_flag(&self, _vp_index: u32, _sint: u8, _flag: u16) -> Result<(), VmmError> {
        Err(VmmError::unsupported("Hyper-V SynIC is not enabled"))
    }

    fn register_eventfd(&self, _conn_id: u32, _fd: RawFd) -> Result<(), VmmError> {
        Err(VmmError::unsupported("Hyper-V eventfd is not enabled"))
    }

    fn unregister_eventfd(&self, _conn_id: u32, _fd: RawFd) -> Result<(), VmmError> {
        Err(VmmError::unsupported("Hyper-V eventfd is not enabled"))
    }

    fn on_synic_msr(&self, _update: SynicMsrUpdate) {}
}
