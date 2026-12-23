// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Small devices that only this machine has.

use super::*;

/// KVM_IRQ_LINE gives userspace a single source per GSI. Remember each PCI
/// function driving that line so acknowledging one ISR cannot clear a peer.
pub(super) struct Q35PciIrqs {
    pub(super) inner: Arc<dyn IrqChip>,
    pub(super) asserted: [Mutex<Vec<PciBdf>>; 4],
}

impl Q35PciIrqs {
    pub(super) fn new(inner: Arc<dyn IrqChip>) -> Self {
        Self { inner, asserted: Default::default() }
    }

    pub(super) fn for_device(self: &Arc<Self>, bdf: PciBdf) -> Arc<dyn IrqChip> {
        Arc::new(Q35PciIrq { bus: Arc::clone(self), bdf })
    }
}

struct Q35PciIrq {
    pub(super) bus: Arc<Q35PciIrqs>,
    pub(super) bdf: PciBdf,
}

impl IrqChip for Q35PciIrq {
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        let gsi = match irq {
            // The common VirtIO transport uses ARM PCIe INTIDs.
            INTID_PCIE_INTA..=INTID_PCIE_INTD => GSI_PCIE_INTA + (irq - INTID_PCIE_INTA),
            GSI_PCIE_INTA..=GSI_PCIE_INTD => irq,
            _ => return self.bus.inner.set_irq_line(irq, level),
        };
        // Serialize the ioctl with the state change, and leave the old state
        // intact on error so the same transition can be retried.
        let mut sources = self.bus.asserted[(gsi - GSI_PCIE_INTA) as usize].lock().unwrap();
        match (level, sources.iter().position(|&bdf| bdf == self.bdf)) {
            (true, None) => {
                if sources.is_empty() {
                    self.bus.inner.set_irq_line(gsi, true)?;
                }
                sources.push(self.bdf);
            }
            (false, Some(index)) => {
                if sources.len() == 1 {
                    self.bus.inner.set_irq_line(gsi, false)?;
                }
                sources.swap_remove(index);
            }
            _ => {}
        }
        Ok(())
    }

    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        self.bus.inner.send_msi_message(msg)
    }

    fn register_irqfd(&self, fd: std::os::fd::RawFd, gsi: u32) -> Result<(), VmmError> {
        self.bus.inner.register_irqfd(fd, gsi)
    }

    fn unregister_irqfd(&self, fd: std::os::fd::RawFd, gsi: u32) -> Result<(), VmmError> {
        self.bus.inner.unregister_irqfd(fd, gsi)
    }
}

/// Optional QEMU-compatible `isa-debugcon` PIO port (`0x402`, enabled via
/// `GUESTHOUSE_VMM_OVMF_DEBUG=1`) for capturing OVMF firmware debug logs.
pub(super) struct OvmfDebugCon {
    pub(super) buf: Mutex<Vec<u8>>,
}

impl OvmfDebugCon {
    pub(super) fn new() -> Self {
        Self { buf: Mutex::new(Vec::with_capacity(256)) }
    }
}

impl PioDevice for OvmfDebugCon {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        if offset == 0 && size == 1 { 0xe9 } else { u32::MAX }
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        if offset == 0 && size == 1 {
            let b = value as u8;
            let mut buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            if b == b'\n' || buf.len() >= 240 {
                if b != b'\n' {
                    buf.push(b);
                }
                let line = String::from_utf8_lossy(&buf);
                eprintln!("[ovmf] {line}");
                buf.clear();
            } else if b != b'\r' {
                buf.push(b);
            }
        }
    }

    fn name(&self) -> &'static str {
        "isa-debugcon"
    }
}

/// OVMF warm reset only needs the 8042 command port and an empty input buffer.
pub(super) struct I8042Reset(pub(super) Arc<dyn Fn() + Send + Sync>);

impl PioDevice for I8042Reset {
    // No keyboard is behind it, which the firmware sees by the two error bits and otherwise waits seconds
    // to find out. Linux waits for the input buffer (bit 1) to be free before it writes the reset.
    fn pio_read(&self, _offset: u16, _size: usize) -> u32 {
        0xfd
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        if (offset, size, value as u8) == (0, 1, 0xfe) {
            (self.0)();
        }
    }

    fn name(&self) -> &'static str {
        "i8042-reset"
    }
}

/// Deferred [`SmiInjector`] forwarding SW-SMI triggers to [`KvmVmCoordinator`] once
/// [`KvmVcpuManager::spawn_held`] constructs it.
pub(super) struct LateSmiInjector(pub(super) Arc<OnceLock<Weak<KvmVmCoordinator>>>);

impl SmiInjector for LateSmiInjector {
    fn inject_smi(&self, target: SmiTarget) -> Result<(), VmmError> {
        match self.0.get().and_then(Weak::upgrade) {
            Some(coord) => coord.inject_smi(target),
            None => Ok(()),
        }
    }
}
