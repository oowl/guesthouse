// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux KVM in-kernel interrupt controller (`KVM_IRQ_LINE`, `KVM_SIGNAL_MSI`, `KVM_IRQFD`)
//! implementing [`IrqChip`].

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;

#[cfg(target_arch = "x86_64")]
use kvm_bindings::{
    KVM_IRQ_ROUTING_HV_SINT, KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER,
    KVM_IRQCHIP_PIC_SLAVE, KvmIrqRouting, kvm_irq_routing_entry, kvm_irq_routing_hv_sint,
    kvm_irq_routing_irqchip,
};
use kvm_bindings::{
    KVM_IRQFD_FLAG_DEASSIGN, KVM_IRQFD_FLAG_RESAMPLE, KVM_MSI_VALID_DEVID, kvm_irqfd, kvm_msi,
};
use kvm_ioctls::VmFd;

use super::{kvm_err, kvm_iow};
use crate::error::VmmError;
use crate::hypervisor::{IrqChip, MsiMessage};

/// Linux `KVM_IRQFD = _IOW(KVMIO, 0x76, struct kvm_irqfd)`.
pub(crate) const KVM_IRQFD_IOCTL: libc::Ioctl = kvm_iow::<kvm_irqfd>(0x76);

#[cfg(target_arch = "x86_64")]
pub(super) const FIRST_SINT_GSI: u32 = 24;
#[cfg(target_arch = "x86_64")]
pub(super) const LEGACY_ROUTES: usize = 23 + 15;

/// KVM_SET_GSI_ROUTING replaces the entire table, including when enabling SynIC.
/// The PIT source drives both PIC IRQ0 and the IOAPIC pin advertised in the MADT.
/// Leave the PIC cascade (IRQ2) unrouted so pin 2 has just one source for EOI.
#[cfg(target_arch = "x86_64")]
pub(super) fn build_x86_irq_routing(sint_routes: &[(u32, u32, u8)]) -> Result<KvmIrqRouting, VmmError> {
    use crate::arch::x86_64::GSI_PIT;

    let mut entries = Vec::with_capacity(LEGACY_ROUTES + sint_routes.len());
    let mut add_pin = |gsi, irqchip, pin| {
        let mut entry = kvm_irq_routing_entry { gsi, type_: KVM_IRQ_ROUTING_IRQCHIP, ..Default::default() };
        entry.u.irqchip = kvm_irq_routing_irqchip { irqchip, pin };
        entries.push(entry);
    };
    for gsi in 0..FIRST_SINT_GSI {
        if gsi == 2 {
            continue;
        }
        add_pin(gsi, KVM_IRQCHIP_IOAPIC, if gsi == 0 { GSI_PIT } else { gsi });
        if gsi < 16 {
            let chip = if gsi < 8 { KVM_IRQCHIP_PIC_MASTER } else { KVM_IRQCHIP_PIC_SLAVE };
            add_pin(gsi, chip, gsi % 8);
        }
    }
    for &(gsi, vcpu, sint) in sint_routes {
        let mut entry = kvm_irq_routing_entry { gsi, type_: KVM_IRQ_ROUTING_HV_SINT, ..Default::default() };
        entry.u.hv_sint = kvm_irq_routing_hv_sint { vcpu, sint: u32::from(sint) };
        entries.push(entry);
    }
    KvmIrqRouting::from_entries(&entries).map_err(|_| VmmError::NoResources)
}

/// Encode a [`MsiMessage`] into a kernel [`kvm_msi`] struct, setting `KVM_MSI_VALID_DEVID`
/// only when `msg.devid != 0` and the host KVM advertises `KVM_CAP_MSI_DEVID`.
#[inline]
pub fn build_kvm_msi(msg: MsiMessage, supports_devid: bool) -> kvm_msi {
    let use_devid = msg.devid != 0 && supports_devid;
    kvm_msi {
        address_lo: msg.address as u32,
        address_hi: (msg.address >> 32) as u32,
        data: msg.data,
        flags: if use_devid { KVM_MSI_VALID_DEVID } else { 0 },
        devid: if use_devid { msg.devid } else { 0 },
        pad: [0; 12],
    }
}

/// Encode a `kvm_irqfd` registration / deassignment request without taking ownership of `fd`.
pub fn build_kvm_irqfd(
    fd: RawFd,
    gsi: u32,
    deassign: bool,
    resample_fd: Option<RawFd>,
) -> Result<kvm_irqfd, VmmError> {
    if fd < 0 {
        return Err(VmmError::bad_argument(format!("invalid negative irqfd descriptor: {fd}")));
    }
    let mut flags = 0u32;
    if deassign {
        flags |= KVM_IRQFD_FLAG_DEASSIGN;
    }
    let resamplefd = match resample_fd {
        Some(rfd) => {
            if rfd < 0 {
                return Err(VmmError::bad_argument(format!("invalid negative resamplefd descriptor: {rfd}")));
            }
            flags |= KVM_IRQFD_FLAG_RESAMPLE;
            rfd as u32
        }
        None => 0,
    };
    Ok(kvm_irqfd { fd: fd as u32, gsi, flags, resamplefd, pad: [0; 16] })
}

/// Thread-safe Linux KVM [`IrqChip`] backed by `KVM_IRQ_LINE`, `KVM_SIGNAL_MSI`, and `KVM_IRQFD`.
pub struct KvmIrqChip {
    vm_fd: Arc<VmFd>,
    msi_devid: bool,
}

impl KvmIrqChip {
    /// Construct an interrupt controller wrapper for `vm_fd`.
    pub fn new(vm_fd: Arc<VmFd>, msi_devid: bool) -> Self {
        Self { vm_fd, msi_devid }
    }

    /// Whether `KVM_MSI_VALID_DEVID` will be set for MSIs with non-zero `devid`.
    #[inline]
    pub const fn supports_msi_devid(&self) -> bool {
        self.msi_devid
    }

    /// Register a level-triggered `irqfd` paired with a `resamplefd` (caller retains ownership of
    /// both file descriptors).
    pub fn register_irqfd_with_resample(
        &self,
        fd: RawFd,
        resample_fd: RawFd,
        gsi: u32,
    ) -> Result<(), VmmError> {
        let req = build_kvm_irqfd(fd, gsi, false, Some(resample_fd))?;
        self.ioctl_irqfd(&req)
    }

    fn ioctl_irqfd(&self, req: &kvm_irqfd) -> Result<(), VmmError> {
        // SAFETY: `self.vm_fd` is a live KVM VM descriptor and `req` is a properly initialized
        // `kvm_irqfd` struct passed by const pointer; the kernel does not take ownership of or
        // close the caller's `RawFd`.
        let rc = unsafe { libc::ioctl(self.vm_fd.as_raw_fd(), KVM_IRQFD_IOCTL, req) };
        if rc == 0 { Ok(()) } else { Err(VmmError::from(io::Error::last_os_error())) }
    }
}

impl IrqChip for KvmIrqChip {
    #[inline]
    fn set_irq_line(&self, gsi: u32, level: bool) -> Result<(), VmmError> {
        self.vm_fd.set_irq_line(gsi, level).map_err(kvm_err)
    }

    #[inline]
    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        let msi = build_kvm_msi(msg, self.msi_devid);
        self.vm_fd.signal_msi(msi).map(|_| ()).map_err(kvm_err)
    }

    fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        let req = build_kvm_irqfd(fd, gsi, false, None)?;
        self.ioctl_irqfd(&req)
    }

    fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        let req = build_kvm_irqfd(fd, gsi, true, None)?;
        self.ioctl_irqfd(&req)
    }
}
