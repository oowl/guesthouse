// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux KVM doorbell `ioeventfd` registry (`KVM_IOEVENTFD`) implementing [`IoeventRegistry`].
//!
//! The caller retains its original descriptor. A private duplicate keeps the same eventfd
//! available for retries even if the device has closed its descriptor during teardown.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

use kvm_bindings::{
    kvm_ioeventfd, kvm_ioeventfd_flag_nr_datamatch, kvm_ioeventfd_flag_nr_deassign, kvm_ioeventfd_flag_nr_pio,
};
use kvm_ioctls::VmFd;

use super::kvm_iow;
use crate::error::VmmError;
use crate::hypervisor::{IoeventAddr, IoeventDataMatch, IoeventRegistry};

/// Linux `KVM_IOEVENTFD = _IOW(KVMIO, 0x79, struct kvm_ioeventfd)`.
pub(crate) const KVM_IOEVENTFD_IOCTL: libc::Ioctl = kvm_iow::<kvm_ioeventfd>(0x79);

/// `KVM_IOEVENTFD_FLAG_DATAMATCH` (`1 << 0`).
pub const KVM_IOEVENTFD_FLAG_DATAMATCH: u32 = 1 << kvm_ioeventfd_flag_nr_datamatch;
/// `KVM_IOEVENTFD_FLAG_PIO` (`1 << 1`).
pub const KVM_IOEVENTFD_FLAG_PIO: u32 = 1 << kvm_ioeventfd_flag_nr_pio;
/// `KVM_IOEVENTFD_FLAG_DEASSIGN` (`1 << 2`).
pub const KVM_IOEVENTFD_FLAG_DEASSIGN: u32 = 1 << kvm_ioeventfd_flag_nr_deassign;

/// Tracked active `ioeventfd` registration.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct IoeventEntry {
    pub fd: RawFd,
    pub addr: IoeventAddr,
    pub datamatch: IoeventDataMatch,
}

impl IoeventEntry {
    /// Returns `true` if `self` and `other` collide under Linux KVM's `ioeventfd_check_collision`
    /// semantics (same address space and address, and either wildcard length or identical
    /// write width and datamatch value).
    pub const fn collides_with(&self, other: &Self) -> bool {
        if !addr_eq(self.addr, other.addr) {
            return false;
        }
        match (self.datamatch, other.datamatch) {
            (IoeventDataMatch::Any, _) | (_, IoeventDataMatch::Any) => true,
            (IoeventDataMatch::U32(a), IoeventDataMatch::U32(b)) => a == b,
            (IoeventDataMatch::U64(a), IoeventDataMatch::U64(b)) => a == b,
            (IoeventDataMatch::U32(_), IoeventDataMatch::U64(_))
            | (IoeventDataMatch::U64(_), IoeventDataMatch::U32(_)) => false,
        }
    }
}

#[inline]
const fn addr_eq(a: IoeventAddr, b: IoeventAddr) -> bool {
    match (a, b) {
        (IoeventAddr::Mmio(x), IoeventAddr::Mmio(y)) => x == y,
        (IoeventAddr::Pio(x), IoeventAddr::Pio(y)) => x == y,
        _ => false,
    }
}

/// Encode `(fd, addr, datamatch, deassign)` into a kernel [`kvm_ioeventfd`] structure.
pub fn build_kvm_ioeventfd(
    fd: RawFd,
    addr: IoeventAddr,
    datamatch: IoeventDataMatch,
    deassign: bool,
) -> Result<kvm_ioeventfd, VmmError> {
    if fd < 0 {
        return Err(VmmError::bad_argument(format!("invalid negative ioeventfd descriptor: {fd}")));
    }

    let mut flags = if deassign { KVM_IOEVENTFD_FLAG_DEASSIGN } else { 0 };
    let raw_addr = match addr {
        IoeventAddr::Mmio(mmio) => mmio,
        IoeventAddr::Pio(port) => {
            flags |= KVM_IOEVENTFD_FLAG_PIO;
            u64::from(port)
        }
    };

    let (len, match_val) = match datamatch {
        IoeventDataMatch::Any => (0u32, 0u64),
        IoeventDataMatch::U32(val) => {
            flags |= KVM_IOEVENTFD_FLAG_DATAMATCH;
            (4u32, u64::from(val))
        }
        IoeventDataMatch::U64(val) => {
            if matches!(addr, IoeventAddr::Pio(_)) {
                return Err(VmmError::bad_argument("x86 PIO ioeventfd does not support 64-bit datamatch"));
            }
            flags |= KVM_IOEVENTFD_FLAG_DATAMATCH;
            (8u32, val)
        }
    };

    Ok(kvm_ioeventfd { datamatch: match_val, addr: raw_addr, len, fd, flags, pad: [0; 36] })
}

/// Collision and membership tracker backing [`KvmIoeventRegistry`].
#[derive(Debug, Default)]
pub struct IoeventTracker {
    entries: Vec<IoeventEntry>,
    // Only live KVM registrations need a descriptor for eventual deassignment.
    descriptors: HashMap<IoeventEntry, OwnedFd>,
}

impl IoeventTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of currently active entries.
    pub fn entries(&self) -> &[IoeventEntry] {
        &self.entries
    }

    /// Check whether `entry` collides with any active registration (`Err(VmmError::Exists)`).
    pub fn check_insert(&self, entry: IoeventEntry) -> Result<(), VmmError> {
        if self.entries.iter().any(|existing| existing.collides_with(&entry)) {
            return Err(VmmError::Exists);
        }
        Ok(())
    }

    /// Record a validated, non-colliding entry.
    pub fn insert(&mut self, entry: IoeventEntry) -> Result<(), VmmError> {
        self.check_insert(entry)?;
        self.entries.push(entry);
        Ok(())
    }

    /// Verify `entry` is currently registered and return its index.
    pub fn find(&self, entry: IoeventEntry) -> Result<usize, VmmError> {
        self.entries
            .iter()
            .position(|existing| *existing == entry)
            .ok_or_else(|| VmmError::bad_argument("ioevent entry not registered"))
    }

    /// Remove an active entry matching `(fd, addr, datamatch)`.
    pub fn remove(&mut self, entry: IoeventEntry) -> Result<(), VmmError> {
        let pos = self.find(entry)?;
        self.entries.remove(pos);
        self.descriptors.remove(&entry);
        Ok(())
    }
}

/// Thread-safe Linux KVM [`IoeventRegistry`] backed by `KVM_IOEVENTFD`.
pub struct KvmIoeventRegistry {
    vm_fd: Arc<VmFd>,
    tracker: Mutex<IoeventTracker>,
}

impl KvmIoeventRegistry {
    /// Construct a new doorbell registry bound to `vm_fd`.
    pub fn new(vm_fd: Arc<VmFd>) -> Self {
        Self { vm_fd, tracker: Mutex::new(IoeventTracker::new()) }
    }

    /// Snapshot of currently registered `ioeventfd` entries.
    pub fn entries(&self) -> Vec<IoeventEntry> {
        self.tracker.lock().unwrap().entries().to_vec()
    }

    fn ioctl_ioeventfd(&self, req: &kvm_ioeventfd) -> Result<(), VmmError> {
        // SAFETY: `self.vm_fd` is a live KVM VM descriptor and `req` is a properly initialized
        // `kvm_ioeventfd` struct passed by const pointer; the kernel does not take ownership of or
        // close the caller's `RawFd`.
        let rc = unsafe { libc::ioctl(self.vm_fd.as_raw_fd(), KVM_IOEVENTFD_IOCTL, req) };
        if rc == 0 { Ok(()) } else { Err(VmmError::from(io::Error::last_os_error())) }
    }
}

impl IoeventRegistry for KvmIoeventRegistry {
    fn register_ioevent(
        &self,
        fd: RawFd,
        addr: IoeventAddr,
        datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError> {
        let mut req = build_kvm_ioeventfd(fd, addr, datamatch, false)?;
        let entry = IoeventEntry { fd, addr, datamatch };

        let mut tracker = self.tracker.lock().unwrap();
        tracker.check_insert(entry)?;
        // SAFETY: fcntl validates the caller's fd and returns a fresh descriptor on success.
        let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if raw < 0 {
            return Err(VmmError::from(io::Error::last_os_error()));
        }
        // SAFETY: only the duplicate is transferred into OwnedFd.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        req.fd = owned.as_raw_fd();
        self.ioctl_ioeventfd(&req)?;
        tracker.entries.push(entry);
        tracker.descriptors.insert(entry, owned);
        Ok(())
    }

    fn unregister_ioevent(
        &self,
        fd: RawFd,
        addr: IoeventAddr,
        datamatch: IoeventDataMatch,
    ) -> Result<(), VmmError> {
        let entry = IoeventEntry { fd, addr, datamatch };

        let mut tracker = self.tracker.lock().unwrap();
        let owned = tracker
            .descriptors
            .get(&entry)
            .ok_or_else(|| VmmError::bad_argument("ioevent entry not registered"))?;
        let req = build_kvm_ioeventfd(owned.as_raw_fd(), addr, datamatch, true)?;
        // Keep both the collision record and descriptor on failure for the next BAR unmap.
        self.ioctl_ioeventfd(&req)?;
        tracker.remove(entry)
    }
}

impl Drop for KvmIoeventRegistry {
    fn drop(&mut self) {
        let tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        for (entry, owned) in &tracker.descriptors {
            let result = build_kvm_ioeventfd(owned.as_raw_fd(), entry.addr, entry.datamatch, true)
                .and_then(|req| self.ioctl_ioeventfd(&req));
            if let Err(err) = result {
                eprintln!("guesthouse-vmm: KVM ioeventfd cleanup at {:?} failed: {err}", entry.addr);
            }
        }
    }
}
