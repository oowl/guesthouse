// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The numbers of the calls that the tests try.

/// Linux `DRM_IOCTL_VERSION` (`_IOWR('d', 0x00, struct drm_version)` -> type `'d'` = `0x64`).
pub(super) const DRM_IOCTL_VERSION: u32 = 0xc040_6400;

/// Linux `DMA_BUF_IOCTL_SYNC` (`_IOW('b', 0x00, u64)` -> type `'b'` = `0x62`).
pub(super) const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;

/// NVIDIA RM ioctl sample (`_IOWR('F', 0x2A, ...)` -> type `'F'` = `0x46`).
pub(super) const NVIDIA_RM_IOCTL: u32 = 0xc020_462a;

/// NVIDIA UVM ioctl samples (`uvm_tables.h`).
pub(super) const UVM_INITIALIZE_IOCTL: u32 = 0x3000_0001;

pub(super) const UVM_DEINITIALIZE_IOCTL: u32 = 0x3000_0002;
pub(super) const UVM_IS_8_SUPPORTED_IOCTL: u32 = 2047;

/// KVM ioctl sample (`KVM_GET_API_VERSION` = `_IO(0xAE, 0x00)` -> type `0xAE`).
pub(super) const KVM_GET_API_VERSION: u32 = 0x0000_AE00;

/// KVM Hyper-V eventfd ioctl (`_IOW(0xAE, 0xbd, struct kvm_hyperv_eventfd [24B])`).
pub(super) const KVM_HYPERV_EVENTFD: u32 = 0x4018_AEBD;

/// KVM GSI routing ioctl (`_IOW(0xAE, 0x6a, struct kvm_irq_routing [8B])`).
pub(super) const KVM_SET_GSI_ROUTING: u32 = 0x4008_AE6A;

/// KVM irqfd ioctl (`_IOW(0xAE, 0x76, struct kvm_irqfd [32B])`).
pub(super) const KVM_IRQFD: u32 = 0x4020_AE76;

/// Exact pinned Linux `usbfs` ioctl numbers permitted by `kosm_usb_helper`.
pub(super) const USBDEVFS_CONTROL: u32 = 0xc018_5500;

pub(super) const USBDEVFS_SUBMITURB: u32 = 0x8038_550a;
pub(super) const USBDEVFS_DISCARDURB: u32 = 0x0000_550b;
pub(super) const USBDEVFS_REAPURBNDELAY: u32 = 0x4008_550d;
pub(super) const USBDEVFS_RESETEP: u32 = 0x8004_5503;
pub(super) const USBDEVFS_SETINTERFACE: u32 = 0x8008_5504;
pub(super) const USBDEVFS_SETCONFIGURATION: u32 = 0x8004_5505;
pub(super) const USBDEVFS_CLAIMINTERFACE: u32 = 0x8004_550f;
pub(super) const USBDEVFS_RELEASEINTERFACE: u32 = 0x8004_5510;
pub(super) const USBDEVFS_IOCTL: u32 = 0xc010_5512;
pub(super) const USBDEVFS_RESET: u32 = 0x0000_5514;
pub(super) const USBDEVFS_DISCONNECT_CLAIM: u32 = 0x8108_551b;
pub(super) const USBDEVFS_GET_SPEED: u32 = 0x0000_551f;

/// Unpinned `'U'` ioctl numbers that MUST be rejected with `EPERM` by `kosm_usb_helper`.
pub(super) const USBDEVFS_BULK: u32 = 0xc018_5502;

pub(super) const USBDEVFS_DISCSIGNAL: u32 = 0x8010_550e;
pub(super) const USBDEVFS_CONNECT: u32 = 0x0000_5517;
pub(super) const USBDEVFS_ARBITRARY_99: u32 = 0x0000_5563;

/// Linux TUN ioctl sample (`TUNSETIFF` = `_IOW('T', 202, int)` -> type `'T'` = `0x54`).
pub(super) const TUNSETIFF_IOCTL: u32 = 0x4004_54ca;
