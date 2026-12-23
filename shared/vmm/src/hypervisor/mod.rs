// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Hypervisor resource traits (`IrqChip`, `Stage2Mapper`, `IoeventRegistry`, `VmClock`) and
//! backend implementations (`hvf` on macOS Apple Silicon; `kvm` on Linux).
//!
//! Per architecture design, only shared hypervisor resources sit behind traits; inner vCPU
//! run loops remain flat and direct per `(hypervisor, arch)` to avoid dynamic dispatch on
//! the VM-exit hot path.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hvf;
#[cfg(target_os = "linux")]
pub mod kvm;

use std::os::fd::RawFd;
use std::sync::Mutex;

use crate::error::VmmError;
use crate::layout::GICM_DOORBELL_IPA;

/// Full PCIe Message Signaled Interrupt routing tuple `(devid, address, data)`.
///
/// - On ARM64 HVF (GICv2m): `data` selects the SPI INTID at the fixed doorbell.
/// - On ARM64 KVM (GICv3 ITS): `devid` (PCI BDF Requester ID) + `address` + `data` route via ITS.
/// - On x86_64 KVM (LAPIC/IOAPIC): `address` + `data` encode the LAPIC MSI destination/vector.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct MsiMessage {
    /// PCI Requester ID (`(bus << 8) | (dev << 3) | func`), `0` when unspecified.
    pub devid: u32,
    /// 64-bit guest MSI target doorbell address.
    pub address: u64,
    /// 32-bit MSI message data payload.
    pub data: u32,
}

impl MsiMessage {
    #[inline]
    pub const fn new(devid: u32, address: u64, data: u32) -> Self {
        Self { devid, address, data }
    }
}

/// Thread-safe interrupt delivery controller targeting the VM's interrupt chip
/// (GICv3/GICv2m on HVF, LAPIC/IOAPIC or GICv3+ITS on KVM).
pub trait IrqChip: Send + Sync {
    /// Assert (`level = true`) or deassert (`level = false`) an interrupt line
    /// (GIC SPI INTID `>= 32` on aarch64, GSI on x86_64).
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError>;

    /// Deliver an edge-triggered Message-Signaled Interrupt with full `(devid, address, data)`
    /// routing metadata.
    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError>;

    /// Pulse an interrupt line high then low.
    fn pulse_irq_line(&self, irq: u32) -> Result<(), VmmError> {
        self.set_irq_line(irq, true)?;
        self.set_irq_line(irq, false)
    }

    /// Assert or deassert an ARM GIC Shared Peripheral Interrupt (`intid >= 32`).
    #[inline]
    fn set_spi(&self, intid: u32, level: bool) -> Result<(), VmmError> {
        self.set_irq_line(intid, level)
    }

    /// Pulse an ARM GIC Shared Peripheral Interrupt line high then low.
    #[inline]
    fn pulse_spi(&self, intid: u32) -> Result<(), VmmError> {
        self.pulse_irq_line(intid)
    }

    /// Deliver a GICv2m-style MSI carrying `intid` to the default doorbell IPA.
    #[inline]
    fn send_msi(&self, intid: u32) -> Result<(), VmmError> {
        self.send_msi_message(MsiMessage::new(0, GICM_DOORBELL_IPA, intid))
    }

    /// Bind a kernel `eventfd` (`fd`) to inject GSI `gsi` directly from out-of-process workers
    /// without exiting to the VMM main loop (KVM `KVM_IRQFD`).
    fn register_irqfd(&self, _fd: RawFd, _gsi: u32) -> Result<(), VmmError> {
        Err(VmmError::unsupported("irqfd is not supported by this interrupt controller"))
    }

    /// Unbind a previously registered kernel `irqfd`.
    fn unregister_irqfd(&self, _fd: RawFd, _gsi: u32) -> Result<(), VmmError> {
        Err(VmmError::unsupported("irqfd is not supported by this interrupt controller"))
    }
}

/// Thread-safe Stage-2 / EPT guest physical memory mapper used for dynamic PCIe BARs
/// (such as Kosm-Bus BAR 4 shared memory, BAR 2 hostmem apertures, and GPU windows).
pub trait Stage2Mapper: Send + Sync {
    /// Map page-aligned host virtual memory `[host_ptr, host_ptr + size)` at guest physical
    /// address `ipa`.
    ///
    /// Backends that require an explicit owner (KVM) reject this legacy operation. For other
    /// backends, keep the allocation alive until unmap succeeds or the VM is destroyed.
    fn map(&self, host_ptr: *mut u8, ipa: u64, size: usize, writable: bool) -> Result<(), VmmError>;

    /// Map a shared BAR slice with a reference to its backing allocation. KVM retains this
    /// reference in the slot table. The default implementation borrows the device's mapping.
    ///
    /// # Safety
    /// `owner` must keep the page-aligned range `[host_ptr, host_ptr + size)` mapped and
    /// accessible to the guest with the specified permissions. Concurrent host accesses must
    /// tolerate guest access. For borrowing backends the device must also hold its own reference
    /// until successful unmap or VM destruction.
    unsafe fn map_shared_slice(
        &self,
        host_ptr: *mut u8,
        ipa: u64,
        size: usize,
        writable: bool,
        _owner: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    ) -> Result<(), VmmError> {
        self.map(host_ptr, ipa, size, writable)
    }

    /// Unmap `[ipa, ipa + size)` from guest physical address space.
    fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError>;
}

/// Target address space for kernel `ioeventfd` doorbell notifications.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum IoeventAddr {
    /// Guest physical MMIO address.
    Mmio(u64),
    /// x86 I/O port address.
    Pio(u16),
}

/// Optional write-value filter for kernel `ioeventfd` doorbell notifications.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum IoeventDataMatch {
    /// Trigger on any write size/value to the registered address.
    Any,
    /// Trigger only on 4-byte writes matching `val`.
    U32(u32),
    /// Trigger only on 8-byte writes matching `val`.
    U64(u64),
}

/// Registry for kernel-accelerated `ioeventfd` doorbell triggers (KVM `KVM_IOEVENTFD`).
pub trait IoeventRegistry: Send + Sync {
    /// Register `fd` (an `eventfd`) to be signaled whenever the guest writes to `addr`
    /// matching `datamatch`.
    fn register_ioevent(
        &self,
        fd: RawFd,
        addr: IoeventAddr,
        datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError>;

    /// Unregister a previously registered `ioeventfd`.
    fn unregister_ioevent(
        &self,
        fd: RawFd,
        addr: IoeventAddr,
        datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError>;
}

/// No-op [`IoeventRegistry`] for backends without kernel `ioeventfd` (e.g. Apple HVF).
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopIoeventRegistry;

impl IoeventRegistry for NoopIoeventRegistry {
    fn register_ioevent(
        &self,
        _fd: RawFd,
        _addr: IoeventAddr,
        _datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError> {
        Err(VmmError::unsupported("ioeventfd is not supported by this hypervisor"))
    }

    fn unregister_ioevent(
        &self,
        _fd: RawFd,
        _addr: IoeventAddr,
        _datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError> {
        Err(VmmError::unsupported("ioeventfd is not supported by this hypervisor"))
    }
}

/// Recorded `ioeventfd` registration used in unit tests.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FakeIoeventEntry {
    pub fd: RawFd,
    pub addr: IoeventAddr,
    pub datamatch: IoeventDataMatch,
}

/// In-memory [`IoeventRegistry`] test double recording active doorbell bindings.
#[derive(Default)]
pub struct FakeIoeventRegistry {
    entries: Mutex<Vec<FakeIoeventEntry>>,
}

impl FakeIoeventRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> Vec<FakeIoeventEntry> {
        self.entries.lock().unwrap().clone()
    }
}

impl IoeventRegistry for FakeIoeventRegistry {
    fn register_ioevent(
        &self,
        fd: RawFd,
        addr: IoeventAddr,
        datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError> {
        let entry = FakeIoeventEntry { fd, addr, datamatch };
        let mut guard = self.entries.lock().unwrap();
        if guard.contains(&entry) {
            return Err(VmmError::Exists);
        }
        guard.push(entry);
        Ok(())
    }

    fn unregister_ioevent(
        &self,
        fd: RawFd,
        addr: IoeventAddr,
        datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError> {
        let entry = FakeIoeventEntry { fd, addr, datamatch };
        let mut guard = self.entries.lock().unwrap();
        let pos = guard
            .iter()
            .position(|e| *e == entry)
            .ok_or_else(|| VmmError::bad_argument("ioevent entry not registered"))?;
        guard.remove(pos);
        Ok(())
    }
}

/// Guest clock freeze/resume abstraction used across live `stop` / `cont` transitions
/// (`vtimer_offset` on HVF / ARM64 KVM; `KVM_GET_CLOCK` / `KVM_SET_CLOCK` on x86_64 KVM).
pub trait VmClock: Send + Sync {
    /// Capture guest clock state when pausing all vCPUs synchronously.
    fn pause_clock(&self) -> Result<u64, VmmError>;

    /// Advance/restore guest clock state when resuming vCPUs from `paused_at`.
    fn resume_clock(&self, paused_at: u64) -> Result<(), VmmError>;

    /// Current guest-visible clock offset (used by Kosm-Bus and PV devices for clock sync).
    fn clock_offset(&self) -> u64;

    /// Current monotonic guest virtual time in nanoseconds (used by Hyper-V TimeSync v4).
    ///
    /// Backends without an explicit virtual clock query default to `clock_offset()`.
    fn guest_time_ns(&self) -> u64 {
        self.clock_offset()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_ioevent_registry_tracks_and_rejects_duplicates() {
        let reg = FakeIoeventRegistry::new();
        reg.register_ioevent(7, IoeventAddr::Mmio(0x1000_0000), IoeventDataMatch::U32(1)).unwrap();
        assert_eq!(
            reg.register_ioevent(7, IoeventAddr::Mmio(0x1000_0000), IoeventDataMatch::U32(1)),
            Err(VmmError::Exists)
        );
        assert_eq!(reg.entries().len(), 1);
        reg.unregister_ioevent(7, IoeventAddr::Mmio(0x1000_0000), IoeventDataMatch::U32(1)).unwrap();
        assert!(reg.entries().is_empty());
        assert!(reg.unregister_ioevent(7, IoeventAddr::Mmio(0x1000_0000), IoeventDataMatch::U32(1)).is_err());
    }

    #[test]
    fn noop_ioevent_registry_returns_unsupported() {
        let reg = NoopIoeventRegistry;
        assert!(matches!(
            reg.register_ioevent(3, IoeventAddr::Pio(0x64), IoeventDataMatch::Any),
            Err(VmmError::Unsupported(_))
        ));
    }
}
