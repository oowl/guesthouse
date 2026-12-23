// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! In-kernel GICv3 and Interrupt Translation Service configuration and routing.

use std::collections::BTreeMap;

use kvm_bindings::{
    KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_MAX_IRQ_ROUTES, KVM_MSI_VALID_DEVID, KvmIrqRouting,
    kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_ITS as VGIC_ITS,
    kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3 as VGIC_V3, kvm_irq_routing_entry, kvm_irq_routing_irqchip,
    kvm_irq_routing_msi, kvm_msi,
};

use crate::arch::aarch64::kvm_layout::Arm64VgicLayout;
use crate::error::VmmError;
use crate::hypervisor::MsiMessage;
use crate::layout::GIC_SPI_BASE;
use crate::pci::PciBdf;

pub const VGIC_IRQ_COUNT: u32 = 512;
/// Linux's default irqfd routing uses SPI *pin* numbers, starting at INTID 32.
pub const FIRST_MSI_GSI: u32 = VGIC_IRQ_COUNT - GIC_SPI_BASE;
const GRP_ADDR: u32 = 0;
const GRP_NR_IRQS: u32 = 3;
const GRP_CTRL: u32 = 4;
const CTRL_INIT: u64 = 0;
const ADDR_DIST: u64 = 2;
const ADDR_REDIST: u64 = 3;
const ADDR_ITS: u64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VgicOperation {
    Create(u32),
    Address { device: u32, kind: u64, base: u64 },
    IrqCount(u32),
    Init(u32),
}

/// The executor borrows each value for one synchronous KVM_SET_DEVICE_ATTR.
impl VgicOperation {
    pub fn attribute(&self) -> Option<kvm_bindings::kvm_device_attr> {
        let (group, attr, addr) = match self {
            Self::Create(_) => return None,
            Self::Address { kind, base, .. } => (GRP_ADDR, *kind, std::ptr::from_ref(base) as u64),
            Self::IrqCount(count) => (GRP_NR_IRQS, 0, std::ptr::from_ref(count) as u64),
            Self::Init(_) => (GRP_CTRL, CTRL_INIT, 0),
        };
        Some(kvm_bindings::kvm_device_attr { flags: 0, group, attr, addr })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64VgicConfig {
    pub layout: Arm64VgicLayout,
    pub num_cpus: u32,
    pub enable_its: bool,
}

impl Arm64VgicConfig {
    pub fn operations(&self) -> Result<Vec<VgicOperation>, VmmError> {
        use VgicOperation::*;
        self.layout.validate(self.num_cpus)?;
        let mut ops = vec![
            Create(VGIC_V3),
            Address { device: VGIC_V3, kind: ADDR_DIST, base: self.layout.dist_base },
            Address { device: VGIC_V3, kind: ADDR_REDIST, base: self.layout.redist_base },
            IrqCount(VGIC_IRQ_COUNT),
        ];
        if self.enable_its {
            ops.extend([
                Create(VGIC_ITS),
                Address { device: VGIC_ITS, kind: ADDR_ITS, base: self.layout.its_base },
                Init(VGIC_ITS),
            ]);
        }
        ops.push(Init(VGIC_V3));
        Ok(ops)
    }
}

/// KVM_IRQ_LINE uses the architectural INTID. KVM_CAP_ARM_IRQ_LINE_LAYOUT_2
/// puts vCPU bits 11:8 in bits 31:28, above the 4-bit IRQ type.
pub fn encode_arm64_kvm_irq_line(intid: u32, vcpu_index: u32) -> Result<u32, VmmError> {
    match intid {
        32..=1019 => Ok((1 << 24) | intid),
        16..=31 if vcpu_index < 4096 => {
            Ok(((vcpu_index >> 8) << 28) | (2 << 24) | ((vcpu_index & 0xff) << 16) | intid)
        }
        _ => Err(VmmError::bad_argument("invalid GICv3 INTID or PPI target")),
    }
}

/// An ITS requires VALID_DEVID even when the PCI requester ID is zero.
pub fn build_kvm_msi(msg: MsiMessage) -> kvm_msi {
    kvm_msi {
        address_lo: msg.address as u32,
        address_hi: (msg.address >> 32) as u32,
        data: msg.data,
        flags: KVM_MSI_VALID_DEVID,
        devid: msg.devid,
        pad: [0; 12],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GicItsMsiRoute {
    pub gsi: u32,
    pub message: MsiMessage,
}

impl GicItsMsiRoute {
    pub fn entry(self) -> kvm_irq_routing_entry {
        let msi = build_kvm_msi(self.message);
        let mut entry = kvm_irq_routing_entry {
            gsi: self.gsi,
            type_: KVM_IRQ_ROUTING_MSI,
            flags: msi.flags,
            ..Default::default()
        };
        let mut payload = kvm_irq_routing_msi {
            address_lo: msi.address_lo,
            address_hi: msi.address_hi,
            data: msi.data,
            ..Default::default()
        };
        payload.__bindgen_anon_1.devid = msi.devid;
        entry.u.msi = payload;
        entry
    }
}

/// Stable GSI per (DeviceID, doorbell, EventID). Vacated slots can be reused.
#[derive(Clone, Debug)]
pub struct Arm64ItsMsiAllocator {
    limit: u32,
    routes: BTreeMap<u32, MsiMessage>,
}

impl Default for Arm64ItsMsiAllocator {
    fn default() -> Self {
        Self::new(KVM_MAX_IRQ_ROUTES as u32)
    }
}

impl Arm64ItsMsiAllocator {
    pub fn new(max_routes: u32) -> Self {
        Self { limit: max_routes.min(KVM_MAX_IRQ_ROUTES as u32), routes: BTreeMap::new() }
    }

    pub fn allocate(&mut self, bdf: PciBdf, address: u64, data: u32) -> Result<GicItsMsiRoute, VmmError> {
        if bdf.dev > 31 || bdf.func > 7 {
            return Err(VmmError::bad_argument("invalid ITS PCI requester ID"));
        }
        let message = MsiMessage::new(bdf.requester_id(), address, data);
        if let Some((&gsi, _)) = self.routes.iter().find(|(_, msg)| **msg == message) {
            return Ok(GicItsMsiRoute { gsi, message });
        }
        let gsi = (FIRST_MSI_GSI..self.limit)
            .find(|gsi| !self.routes.contains_key(gsi))
            .ok_or(VmmError::NoResources)?;
        self.routes.insert(gsi, message);
        Ok(GicItsMsiRoute { gsi, message })
    }

    pub fn release(&mut self, route: GicItsMsiRoute) -> Result<(), VmmError> {
        if self.routes.get(&route.gsi) != Some(&route.message) {
            return Err(VmmError::bad_argument("stale ITS route"));
        }
        self.routes.remove(&route.gsi);
        Ok(())
    }
}

pub struct KvmGsiRoutingBuilder;

impl KvmGsiRoutingBuilder {
    /// KVM_SET_GSI_ROUTING replaces the entire table, including default SPI pin routes.
    pub fn build(allocator: &Arm64ItsMsiAllocator) -> Result<KvmIrqRouting, VmmError> {
        let mut entries = Vec::with_capacity(FIRST_MSI_GSI as usize + allocator.routes.len());
        for pin in 0..FIRST_MSI_GSI {
            let mut entry =
                kvm_irq_routing_entry { gsi: pin, type_: KVM_IRQ_ROUTING_IRQCHIP, ..Default::default() };
            entry.u.irqchip = kvm_irq_routing_irqchip { irqchip: 0, pin };
            entries.push(entry);
        }
        for (&gsi, &message) in &allocator.routes {
            entries.push(GicItsMsiRoute { gsi, message }.entry());
        }
        KvmIrqRouting::from_entries(&entries).map_err(|_| VmmError::NoResources)
    }
}

pub use live::*;

// The routing and irqfd ioctls are also available on x86_64. Compile their
// adapters there as well, keeping only ARM device creation architecture-specific.
mod live {
    use super::*;
    use crate::hypervisor::IrqChip;
    use crate::hypervisor::kvm::{KvmIrqChip, kvm_err};
    use kvm_bindings::KVM_CAP_IRQ_ROUTING;
    #[cfg(target_arch = "aarch64")]
    use kvm_bindings::kvm_create_device;
    #[cfg(target_arch = "aarch64")]
    use kvm_ioctls::DeviceFd;
    use kvm_ioctls::VmFd;
    use std::os::fd::RawFd;
    use std::sync::{Arc, Mutex};

    #[cfg(target_arch = "aarch64")]
    pub struct KvmVgicV3Its {
        pub vgic: DeviceFd,
        pub its: Option<DeviceFd>,
    }

    #[cfg(target_arch = "aarch64")]
    impl KvmVgicV3Its {
        /// Every vCPU must exist and have completed KVM_ARM_VCPU_INIT before this call.
        pub fn create(vm_fd: &VmFd, layout: Arm64VgicLayout, num_cpus: u32) -> Result<Self, VmmError> {
            Self::create_configured(vm_fd, Arm64VgicConfig { layout, num_cpus, enable_its: true })
        }

        pub fn create_configured(vm_fd: &VmFd, cfg: Arm64VgicConfig) -> Result<Self, VmmError> {
            let mut vgic = None;
            let mut its = None;
            for op in cfg.operations()? {
                let handle = match op {
                    VgicOperation::Create(VGIC_ITS)
                    | VgicOperation::Address { device: VGIC_ITS, .. }
                    | VgicOperation::Init(VGIC_ITS) => &mut its,
                    _ => &mut vgic,
                };
                if let VgicOperation::Create(type_) = op {
                    *handle = Some(
                        vm_fd
                            .create_device(&mut kvm_create_device { type_, fd: 0, flags: 0 })
                            .map_err(kvm_err)?,
                    );
                } else if let Some(attr) = op.attribute() {
                    handle.as_ref().ok_or(VmmError::NoDevice)?.set_device_attr(&attr).map_err(kvm_err)?;
                }
            }
            Ok(Self { vgic: vgic.ok_or(VmmError::NoDevice)?, its })
        }
    }

    pub struct Arm64KvmIrqChip {
        vm: Arc<VmFd>,
        irqfd: KvmIrqChip,
        routes: Mutex<Arm64ItsMsiAllocator>,
    }

    impl Arm64KvmIrqChip {
        pub fn new(vm: Arc<VmFd>) -> Self {
            Self {
                irqfd: KvmIrqChip::new(vm.clone(), true),
                vm,
                routes: Mutex::new(Arm64ItsMsiAllocator::default()),
            }
        }

        /// Publish only after the replacement table was accepted. The caller must
        /// deassign every irqfd bound to this GSI before releasing the route.
        pub fn allocate_msi_route(
            &self,
            bdf: PciBdf,
            address: u64,
            data: u32,
        ) -> Result<GicItsMsiRoute, VmmError> {
            let mut current = self.routes.lock().unwrap();
            let mut next = current.clone();
            if current.routes.is_empty() {
                let limit = self.vm.check_extension_raw(KVM_CAP_IRQ_ROUTING.into()).max(0) as u32;
                next = Arm64ItsMsiAllocator::new(limit);
            }
            let route = next.allocate(bdf, address, data)?;
            if !current.routes.contains_key(&route.gsi) {
                self.vm.set_gsi_routing(&KvmGsiRoutingBuilder::build(&next)?).map_err(kvm_err)?;
                *current = next;
            }
            Ok(route)
        }

        pub fn release_msi_route(&self, route: GicItsMsiRoute) -> Result<(), VmmError> {
            let mut current = self.routes.lock().unwrap();
            let mut next = current.clone();
            next.release(route)?;
            self.vm.set_gsi_routing(&KvmGsiRoutingBuilder::build(&next)?).map_err(kvm_err)?;
            *current = next;
            Ok(())
        }
    }

    impl IrqChip for Arm64KvmIrqChip {
        fn set_irq_line(&self, intid: u32, level: bool) -> Result<(), VmmError> {
            self.vm.set_irq_line(encode_arm64_kvm_irq_line(intid, 0)?, level).map_err(kvm_err)
        }
        fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
            self.vm.signal_msi(build_kvm_msi(msg)).map(|_| ()).map_err(kvm_err)
        }
        fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
            self.irqfd.register_irqfd(fd, gsi)
        }
        fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
            self.irqfd.unregister_irqfd(fd, gsi)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{GIC_ITS_BASE, GICD_BASE, GICR_BASE};

    #[test]
    fn config_orders_its_before_distributor_init() {
        let mut cfg =
            Arm64VgicConfig { layout: Arm64VgicLayout::new(8).unwrap(), num_cpus: 8, enable_its: true };
        use VgicOperation::*;
        let ops = cfg.operations().unwrap();
        assert_eq!(
            ops,
            [
                Create(7),
                Address { device: 7, kind: 2, base: GICD_BASE },
                Address { device: 7, kind: 3, base: GICR_BASE },
                IrqCount(512),
                Create(8),
                Address { device: 8, kind: 4, base: GIC_ITS_BASE },
                Init(8),
                Init(7)
            ]
        );
        assert_eq!(ops[3].attribute().unwrap().group, 3);
        let attr = ops[6].attribute().unwrap();
        assert_eq!((attr.group, attr.attr, attr.addr), (4, 0, 0));
        cfg.enable_its = false;
        assert_eq!(cfg.operations().unwrap().len(), 5);
        cfg.num_cpus = 9;
        assert!(cfg.operations().is_err());
    }

    #[test]
    fn irq_line_uses_layout_2_for_high_target_ids() {
        assert_eq!(encode_arm64_kvm_irq_line(32, 0), Ok(0x0100_0020));
        assert_eq!(encode_arm64_kvm_irq_line(1019, 19), Ok(0x0100_03fb));
        assert_eq!(encode_arm64_kvm_irq_line(16, 0), Ok(0x0200_0010));
        assert_eq!(encode_arm64_kvm_irq_line(27, 0xabc), Ok(0xa2bc_001b));
        assert_eq!(encode_arm64_kvm_irq_line(31, 4095), Ok(0xf2ff_001f));
        for (irq, cpu) in [(15, 0), (1020, 0), (8192, 0), (16, 4096)] {
            assert!(encode_arm64_kvm_irq_line(irq, cpu).is_err());
        }
    }

    #[test]
    fn routing_preserves_spi_pins_and_uses_requester_id_even_at_bdf_zero() {
        let mut routes = Arm64ItsMsiAllocator::new(FIRST_MSI_GSI + 3);
        let bdf = PciBdf::new(2, 3, 1);
        let address = 0x1234_5678_0809_0040;
        let a = routes.allocate(bdf, address, 4).unwrap();
        assert_eq!(routes.allocate(bdf, address, 4), Ok(a));
        let b = routes.allocate(bdf, address, 5).unwrap();
        let c = routes.allocate(PciBdf::new(0, 0, 0), address, 4).unwrap();
        assert_ne!(a.gsi, b.gsi);
        assert_ne!(a.gsi, c.gsi);
        assert_eq!(routes.allocate(bdf, address + 4, 4), Err(VmmError::NoResources));
        let routing = KvmGsiRoutingBuilder::build(&routes).unwrap();
        let entries = routing.as_slice();
        assert_eq!(entries.len(), FIRST_MSI_GSI as usize + 3);
        assert_eq!(entries[0].type_, KVM_IRQ_ROUTING_IRQCHIP);
        let msi = &entries[a.gsi as usize];
        assert_eq!((msi.type_, msi.flags), (KVM_IRQ_ROUTING_MSI, KVM_MSI_VALID_DEVID));
        // SAFETY: the two entries have the discriminants checked above.
        unsafe {
            assert_eq!(entries[0].u.irqchip.pin, 0);
            let payload = msi.u.msi;
            assert_eq!((payload.address_hi, payload.address_lo, payload.data), (0x1234_5678, 0x0809_0040, 4));
            assert_eq!(payload.__bindgen_anon_1.devid, 0x219);
        }
        let direct = build_kvm_msi(c.message);
        assert_eq!((direct.devid, direct.flags), (0, KVM_MSI_VALID_DEVID));
        routes.release(a).unwrap();
        assert_eq!(routes.allocate(bdf, address + 4, 4).unwrap().gsi, a.gsi);
        assert!(routes.release(a).is_err());
    }
}
