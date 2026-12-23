// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux KVM hypervisor backend (`kvm-ioctls` / `kvm-bindings`).
//!
//! Exposes KVM implementations of the shared hypervisor resource traits:
//! - [`KvmVm`] & [`KvmCaps`] (`/dev/kvm` opening or inherited FD adoption, IRQCHIP, PIT2, halt-poll)
//! - [`KvmStage2Mapper`] & [`SlotTable`] (`Stage2Mapper`, `GuestMemory` split-span & ROM mapping)
//! - [`KvmIrqChip`] (`IrqChip`: `KVM_IRQ_LINE`, `KVM_SIGNAL_MSI`, non-owning `KVM_IRQFD`)
//! - [`KvmIoeventRegistry`] (`IoeventRegistry`: non-owning `KVM_IOEVENTFD` with collision tracking)
//! - [`KvmVmClock`] & [`ClockOffsetTracker`] (`VmClock`: `KVM_GET_CLOCK` / `KVM_SET_CLOCK`, vCPU TSC offsets)
//! - [`KvmVcpuManager`] (`#[cfg(target_arch = "x86_64")]`: flat `KVM_RUN` loop, pinning, `stop`/`cont`)

#![deny(unsafe_op_in_unsafe_fn)]

pub mod aarch64;
pub mod clock;
#[cfg(target_arch = "x86_64")]
pub mod hyperv;
pub mod hyperv_aarch64;
pub mod ioevent;
pub mod irq;
pub mod memory;
#[cfg(target_arch = "x86_64")]
pub mod reset;
#[cfg(target_arch = "x86_64")]
mod tsc;
#[cfg(target_arch = "x86_64")]
pub mod vcpu;
pub mod vm;

#[cfg(test)]
mod tests;

use std::io;

use crate::error::VmmError;

pub use clock::{ClockOffsetTracker, KvmVmClock};
#[cfg(target_arch = "x86_64")]
pub use hyperv::{KvmHypervCaps, KvmSynicBackend};
pub use ioevent::{
    IoeventEntry, IoeventTracker, KVM_IOEVENTFD_FLAG_DATAMATCH, KVM_IOEVENTFD_FLAG_DEASSIGN,
    KVM_IOEVENTFD_FLAG_PIO, KvmIoeventRegistry, build_kvm_ioeventfd,
};
pub use irq::{KvmIrqChip, build_kvm_irqfd, build_kvm_msi};
pub use memory::{
    AS_NORMAL, AS_SMM, KvmStage2Mapper, SlotEntry, SlotTable, build_user_memory_region,
    build_user_memory_region2, compute_normal_low_ram_spans,
};
#[cfg(target_arch = "x86_64")]
pub use vcpu::{
    CpuAffinity, KvmStartGate, KvmVcpuConfig, KvmVcpuInit, KvmVcpuManager, KvmVcpuStartGuard,
    KvmVmCoordinator, current_thread_affinity, pin_current_thread,
};
pub use vm::{KvmCaps, KvmVm, KvmVmConfig};

/// Convert a [`kvm_ioctls::Error`] (`vmm_sys_util::errno::Error`) into [`VmmError`].
#[inline]
pub(crate) fn kvm_err(err: kvm_ioctls::Error) -> VmmError {
    VmmError::from(io::Error::from_raw_os_error(err.errno()))
}

/// Encode a Linux `_IOW(KVMIO, nr, T)` ioctl request number (`asm-generic/ioctl.h`).
///
/// Both `x86_64` and `aarch64` Linux use the standard generic ioctl bit layout:
/// `dir = 1 (_IOC_WRITE)` at bits 30..32, `size` at bits 16..30, `type = KVMIO (0xAE)`
/// at bits 8..16, `nr` at bits 0..8.
#[inline]
pub(crate) const fn kvm_iow<T>(nr: u32) -> libc::Ioctl {
    const IOC_WRITE: u32 = 1;
    const IOC_DIRSHIFT: u32 = 30;
    const IOC_SIZESHIFT: u32 = 16;
    const IOC_TYPESHIFT: u32 = 8;
    let size = core::mem::size_of::<T>() as u32;
    let raw =
        (IOC_WRITE << IOC_DIRSHIFT) | (size << IOC_SIZESHIFT) | (kvm_bindings::KVMIO << IOC_TYPESHIFT) | nr;
    raw as libc::Ioctl
}
