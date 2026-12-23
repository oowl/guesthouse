// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Modern VirtIO 1.0 PCI transport and high-performance devices:
//! multi-queue `virtio-blk`, `ram-swap` (`pv-hswap`), `virtio-rng`, and `smoltcp` `virtio-net`.

pub mod balloon;
pub mod blk;
#[cfg(target_os = "linux")]
pub mod gpu;
pub mod net;
pub mod pci;
pub mod queue;
pub mod ram_swap;
pub mod rng;
pub mod serial;

pub use balloon::VirtioBalloonDevice;
pub use blk::{BlockBackend, BlockFlushMode, FileBlockBackend, VirtioBlkDevice};
#[cfg(target_os = "linux")]
pub use gpu::{VirtioGpuConfig, VirtioGpuDevice};
#[cfg(target_os = "linux")]
pub use net::HelperNetCard;
pub use net::HostFwd;
#[cfg(target_os = "macos")]
pub use net::{NetStack, VirtioNetConfig, VirtioNetDevice};
pub use pci::{VirtioActivateContext, VirtioDevice, VirtioInterrupt, VirtioPciDevice, VirtioShmRegion};
pub use queue::{Descriptor, DescriptorChain, Virtqueue};
pub use ram_swap::RamSwapBackend;
pub use rng::VirtioRngDevice;
pub use serial::{VirtioSerialConfig, VirtioSerialDevice};

/// VirtIO 1.0 common transport feature bits.
pub const VIRTIO_RING_F_INDIRECT_DESC: u64 = 1 << 28;
pub const VIRTIO_RING_F_EVENT_IDX: u64 = 1 << 29;
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTIO_F_ACCESS_PLATFORM: u64 = 1 << 33;

/// Common modern VirtIO 1.0 transport features advertised by all devices.
pub const VIRTIO_COMMON_FEATURES: u64 =
    VIRTIO_F_VERSION_1 | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_RING_F_EVENT_IDX;
