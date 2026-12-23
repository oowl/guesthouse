// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Modern VirtIO 1.0 Entropy device (`virtio-rng-pci`, `1af4:1044`) backed by the host CSPRNG.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::mem::GuestMemory;
use crate::virtio::VIRTIO_COMMON_FEATURES;
use crate::virtio::pci::{VirtioActivateContext, VirtioDevice, VirtioInterrupt};
use crate::virtio::queue::Virtqueue;

const VIRTIO_ID_RNG: u16 = 4;
const PCI_CLASS_MISC: u32 = 0x00_ff_00;
const RNG_QUEUE_SIZE: u16 = 64;
const GETENTROPY_MAX_CHUNK: usize = 256;
/// Upper bound on entropy bytes filled per VirtIO RNG request (keeps synchronous vCPU exit < 1 ms).
const MAX_RNG_BYTES_PER_REQ: usize = 4096;

struct RngActive {
    queue: Virtqueue,
    mem: Arc<GuestMemory>,
    interrupt: Arc<VirtioInterrupt>,
}

/// VirtIO 1.0 RNG device filling guest buffers from the host CSPRNG.
pub struct VirtioRngDevice {
    stopping: AtomicBool,
    active: Mutex<Option<RngActive>>,
}

impl Default for VirtioRngDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioRngDevice {
    pub fn new() -> Self {
        Self { stopping: AtomicBool::new(false), active: Mutex::new(None) }
    }
}

impl VirtioDevice for VirtioRngDevice {
    fn device_id(&self) -> u16 {
        VIRTIO_ID_RNG
    }

    fn pci_class(&self) -> u32 {
        PCI_CLASS_MISC
    }

    fn device_features(&self) -> u64 {
        VIRTIO_COMMON_FEATURES
    }

    fn num_queues(&self) -> u16 {
        1
    }

    fn queue_max_size(&self, _q: u16) -> u16 {
        RNG_QUEUE_SIZE
    }

    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn activate(&self, ctx: VirtioActivateContext) {
        self.stopping.store(false, Ordering::Release);
        if let Some(queue) = ctx.queues.into_iter().next() {
            *self.active.lock().unwrap() = Some(RngActive { queue, mem: ctx.mem, interrupt: ctx.interrupt });
        }
    }

    fn notify_queue(&self, queue_idx: u16) {
        if queue_idx != 0 || self.stopping.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.active.lock().unwrap();
        let Some(st) = guard.as_mut() else {
            return;
        };
        let old_used = st.queue.next_used;
        let max_batch = st.queue.max_batch_size();
        let mut chunk = [0u8; GETENTROPY_MAX_CHUNK];

        let processed = st.queue.drain_avail_bounded(
            &st.mem,
            max_batch,
            || self.stopping.load(Ordering::Acquire),
            |q, chain| {
                let mut total_written = 0usize;
                'descs: for d in &chain.descs {
                    if total_written >= MAX_RNG_BYTES_PER_REQ {
                        break;
                    }
                    if !d.write || d.len == 0 {
                        continue;
                    }
                    let rem = MAX_RNG_BYTES_PER_REQ - total_written;
                    let target = (d.len as usize).min(rem);
                    let mut offset = 0usize;
                    while offset < target {
                        let n = (target - offset).min(GETENTROPY_MAX_CHUNK);
                        let Some(gpa) = d.addr.checked_add(offset as u64) else {
                            break;
                        };
                        if crate::os::get_random_bytes(&mut chunk[..n]).is_err() {
                            break 'descs;
                        }
                        if st.mem.write_bytes(gpa, &chunk[..n]).is_none() {
                            break;
                        }
                        offset += n;
                        total_written += n;
                    }
                }
                q.push_used_no_notify(&st.mem, chain.head, total_written as u32);
            },
        );

        if processed > 0 && st.queue.should_notify_since(&st.mem, old_used) {
            st.interrupt.notify_queue(0);
        }
    }

    fn reset(&self) {
        self.stopping.store(true, Ordering::Release);
        *self.active.lock().unwrap() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::FakeIrqSink;
    use crate::layout::{RAM_BASE, host_page_size};
    use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus};
    use crate::pci::ecam::PciEcamDevice;
    use crate::virtio::pci::VirtioPciDevice;
    use crate::virtio::queue::VRING_DESC_F_WRITE;

    #[test]
    fn virtio_rng_fills_large_guest_buffer_in_256_byte_chunks() {
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 6 * host_page_size()).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let rng = Arc::new(VirtioRngDevice::new());
        let bdf = PciBdf::new(0, 4, 0);
        let dev = Arc::new(VirtioPciDevice::new(bdf, rng, mem.clone(), irq));
        let bus = Arc::new(PciBus::new());
        bus.add_device(dev).unwrap();

        let ecam = bus.ecam_device();
        let mmio64 = bus.mmio64_device();
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - crate::layout::PCIE_MMIO64_BASE;

        mmio64.write(rel + 0x14, 1, 0x03);
        mmio64.write(rel + 0x08, 4, 1);
        mmio64.write(rel + 0x0c, 4, 1); // VIRTIO_F_VERSION_1
        mmio64.write(rel + 0x14, 1, 0x0b);

        let desc = RAM_BASE;
        let avail = RAM_BASE + 0x1000;
        let used = RAM_BASE + 0x2000;
        let out = RAM_BASE + 0x3000;
        mmio64.write(rel + 0x16, 2, 0);
        mmio64.write(rel + 0x18, 2, 16);
        mmio64.write(rel + 0x20, 8, desc);
        mmio64.write(rel + 0x28, 8, avail);
        mmio64.write(rel + 0x30, 8, used);
        mmio64.write(rel + 0x1c, 2, 1);
        mmio64.write(rel + 0x14, 1, 0x0f);

        // Request 600 bytes (spans 3 random fills: 256 + 256 + 88).
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&out.to_le_bytes());
        raw[8..12].copy_from_slice(&600u32.to_le_bytes());
        raw[12..14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        mem.write_bytes(desc, &raw).unwrap();
        mem.write_bytes(avail + 4, &0u16.to_le_bytes()).unwrap();
        mem.write_bytes(avail + 2, &1u16.to_le_bytes()).unwrap();

        mmio64.write(rel + 0x1000, 2, 0);

        assert_eq!(mem.read_u32_le(used + 8), Some(600));
        let mut entropy = vec![0u8; 600];
        mem.read_bytes(out, &mut entropy).unwrap();
        assert!(entropy.iter().any(|&b| b != 0));
    }

    #[test]
    fn t_rng_1_caps_4gib_descriptor_and_batch_size_within_1ms() {
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 6 * host_page_size()).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let rng = Arc::new(VirtioRngDevice::new());
        let bdf = PciBdf::new(0, 5, 0);
        let dev = Arc::new(VirtioPciDevice::new(bdf, rng, mem.clone(), irq));
        let bus = Arc::new(PciBus::new());
        bus.add_device(dev).unwrap();

        let ecam = bus.ecam_device();
        let mmio64 = bus.mmio64_device();
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - crate::layout::PCIE_MMIO64_BASE;

        mmio64.write(rel + 0x14, 1, 0x03);
        mmio64.write(rel + 0x08, 4, 1);
        mmio64.write(rel + 0x0c, 4, 1); // VIRTIO_F_VERSION_1
        mmio64.write(rel + 0x14, 1, 0x0b);

        let desc = RAM_BASE;
        let avail = RAM_BASE + 0x1000;
        let used = RAM_BASE + 0x2000;
        let out = RAM_BASE + 0x4000;
        mmio64.write(rel + 0x16, 2, 0);
        mmio64.write(rel + 0x18, 2, 16);
        mmio64.write(rel + 0x20, 8, desc);
        mmio64.write(rel + 0x28, 8, avail);
        mmio64.write(rel + 0x30, 8, used);
        mmio64.write(rel + 0x1c, 2, 1);
        mmio64.write(rel + 0x14, 1, 0x0f);

        // Sentinel right after MAX_RNG_BYTES_PER_REQ must remain untouched.
        let sentinel = [0x5au8; 64];
        mem.write_bytes(out + MAX_RNG_BYTES_PER_REQ as u64, &sentinel).unwrap();

        // Single 4 GiB (u32::MAX) descriptor.
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&out.to_le_bytes());
        raw[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        raw[12..14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        mem.write_bytes(desc, &raw).unwrap();
        mem.write_bytes(avail + 4, &0u16.to_le_bytes()).unwrap();
        mem.write_bytes(avail + 2, &1u16.to_le_bytes()).unwrap();

        let t0 = std::time::Instant::now();
        mmio64.write(rel + 0x1000, 2, 0);
        let elapsed = t0.elapsed();

        assert!(elapsed < std::time::Duration::from_millis(1), "4 GiB RNG kick took {elapsed:?}");
        assert_eq!(mem.read_u32_le(used + 8), Some(MAX_RNG_BYTES_PER_REQ as u32));
        let mut after = [0u8; 64];
        mem.read_bytes(out + MAX_RNG_BYTES_PER_REQ as u64, &mut after).unwrap();
        assert_eq!(after, sentinel);

        // Per-kick batch cap: a full size-16 ring is processed at once.
        for slot in 0..16u64 {
            mem.write_bytes(avail + 4 + 2 * slot, &0u16.to_le_bytes()).unwrap();
        }
        mem.write_bytes(avail + 2, &17u16.to_le_bytes()).unwrap();
        mmio64.write(rel + 0x1000, 2, 0);
        let mut used_idx_raw = [0u8; 2];
        mem.read_bytes(used + 2, &mut used_idx_raw).unwrap();
        assert_eq!(u16::from_le_bytes(used_idx_raw), 17);
    }
}
