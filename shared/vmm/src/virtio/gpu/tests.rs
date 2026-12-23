// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd};
use std::os::unix::fs::FileExt;
use std::time::Instant;

use super::*;
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::layout::{INTID_PCIE_INTA, RAM_BASE};
use crate::mem::FakeStage2Mapper;
use crate::os::create_guest_ram_fd;
use crate::pci::nvfwd::mapping::assert_guard;
use crate::pci::{PciBdf, PciDevice};
use crate::virtio::VirtioPciDevice;
use crate::virtio::queue::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

const PAGE: u64 = 4096;
const BAR2: u64 = 64 << 30;
const AVAIL: u64 = PAGE;
const USED: u64 = 2 * PAGE;
const INPUT: u64 = 3 * PAGE;
const OUTPUT: u64 = 4 * PAGE;
const GPU_FEATURES_TEST: u64 = VIRTIO_GPU_F_VIRGL | VIRTIO_GPU_F_RESOURCE_BLOB | VIRTIO_GPU_F_EDID;

struct Gpu {
    backend: Arc<VirtioGpuDevice>,
    pci: VirtioPciDevice,
    mem: Arc<GuestMemory>,
    mapper: Arc<FakeStage2Mapper>,
    peer: Worker,
    irq: Arc<FakeIrqSink>,
}

fn base(q: u16) -> u64 {
    RAM_BASE + u64::from(q) * 8 * PAGE
}

impl Gpu {
    fn new() -> Self {
        Self::with_scanouts(2).unwrap()
    }

    fn with_scanouts(num_scanouts: u32) -> io::Result<Self> {
        let (socket, peer) = UnixStream::pair().unwrap();
        let peer = Worker::new(peer, Duration::from_secs(3)).unwrap();
        let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
        let mem = Arc::new(GuestMemory::new(16 * PAGE as usize).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let cfg = VirtioGpuConfig::new(PathBuf::new());
        let backend = thread::scope(|s| {
            let client =
                s.spawn(|| VirtioGpuDevice::from_stream_deferred(socket, cfg, mem.clone(), mapper.clone()));
            let frame = peer.recv().unwrap();
            assert_eq!(frame.opcode, VIRGL_OP_HELLO);
            let hello = VirglHello::decode(&frame.payload).unwrap();
            assert_eq!(hello.ram_spans, worker::ram_spans(&mem));
            assert_eq!(hello.hostmem_size, 8 << 30);
            assert_eq!((hello.width, hello.height), (1920, 1080));
            let ram = File::from(frame.one_fd().unwrap());
            assert_eq!(ram.metadata().unwrap().len(), mem.size() as u64);
            ram.write_all_at(&[0x97; 4], 0).unwrap();
            assert_eq!(mem.read_u32_le(RAM_BASE), Some(0x9797_9797));
            let ready = VirglReady {
                // A legacy worker may offer UUIDs without supporting export.
                features: GPU_FEATURES_TEST | VIRTIO_GPU_F_RESOURCE_UUID,
                num_scanouts,
                num_capsets: 5,
                width: 1280,
                height: 720,
            };
            peer.send(VIRGL_OP_READY, &ready.encode()).unwrap();
            client.join().unwrap()
        })?;
        assert!(mem.is_shared_with_external_worker());
        assert!(backend.thread.lock().unwrap().is_none());
        let pci = VirtioPciDevice::new(PciBdf::new(0, 1, 0), backend.clone(), mem.clone(), irq.clone());
        pci.on_bar_mapped(2, BAR2);
        Ok(Self { backend, pci, mem, mapper, peer, irq })
    }

    fn configure(&self) {
        for q in 0..2 {
            self.pci.bar_write(4, 0x16, 2, q as u64);
            self.pci.bar_write(4, 0x18, 2, 8);
            self.pci.bar_write(4, 0x20, 8, base(q));
            self.pci.bar_write(4, 0x28, 8, base(q) + AVAIL);
            self.pci.bar_write(4, 0x30, 8, base(q) + USED);
            self.pci.bar_write(4, 0x1c, 2, 1);
        }
        self.pci.bar_write(4, 8, 4, 0);
        self.pci.bar_write(4, 12, 4, VIRTIO_GPU_F_VIRGL | VIRTIO_GPU_F_RESOURCE_BLOB);
        self.pci.bar_write(4, 8, 4, 1);
        self.pci.bar_write(4, 12, 4, 1);
    }

    fn negotiate(&self, ack: &[u8]) {
        self.configure();
        thread::scope(|s| {
            let activate = s.spawn(|| self.pci.bar_write(4, 0x14, 1, 0x0f));
            let features = self.peer.recv().unwrap().expect(VIRGL_OP_SET_FEATURES).unwrap();
            assert_eq!(features, (VIRTIO_GPU_F_VIRGL | VIRTIO_GPU_F_RESOURCE_BLOB).to_le_bytes());
            self.peer.send(VIRGL_OP_SET_FEATURES_DONE, ack).unwrap();
            activate.join().unwrap();
        });
    }

    fn activate(&self) {
        self.negotiate(&[]);
        assert!(!self.backend.needs_reset());
    }

    fn reset(&self) {
        thread::scope(|s| {
            let reset = s.spawn(|| self.pci.bar_write(4, 0x14, 1, 0));
            assert!(self.peer.recv().unwrap().expect(VIRGL_OP_RESET).unwrap().is_empty());
            self.peer.send(VIRGL_OP_RESET_DONE, &[]).unwrap();
            reset.join().unwrap();
        });
        assert!(self.backend.thread.lock().unwrap().is_none());
        assert!(!self.backend.needs_reset());
        assert_eq!(self.pci.bar_read(4, 0x14, 1), 0);
    }

    fn descriptor(&self, q: u16, index: u16, offset: u64, len: u32, flags: u16) {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&(base(q) + offset).to_le_bytes());
        bytes[8..12].copy_from_slice(&len.to_le_bytes());
        bytes[12..14].copy_from_slice(&flags.to_le_bytes());
        bytes[14..].copy_from_slice(&(index + 1).to_le_bytes());
        self.mem.write_bytes(base(q) + 16 * u64::from(index), &bytes).unwrap();
    }

    fn request(&self, q: u16) {
        self.request_with_fence(q, None);
    }

    fn request_with_fence(&self, q: u16, fence_id: Option<u64>) {
        let (cmd, len) =
            if q == 0 { (VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, 40) } else { (VIRTIO_GPU_CMD_MOVE_CURSOR, 56) };
        let mut bytes = vec![0u8; len];
        bytes[..4].copy_from_slice(&cmd.to_le_bytes());
        if let Some(id) = fence_id {
            bytes[4..8].copy_from_slice(&1u32.to_le_bytes()); // VIRTIO_GPU_FLAG_FENCE
            bytes[8..16].copy_from_slice(&id.to_le_bytes());
        }
        if q == 0 {
            bytes[24..28].copy_from_slice(&9u32.to_le_bytes());
        }
        self.mem.write_bytes(base(q) + INPUT, &bytes).unwrap();
        self.descriptor(q, 0, INPUT, 12, VRING_DESC_F_NEXT);
        self.descriptor(q, 1, INPUT + 12, (len - 12) as u32, if q == 0 { VRING_DESC_F_NEXT } else { 0 });
        if q == 0 {
            self.descriptor(q, 2, OUTPUT, 8, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT);
            self.descriptor(q, 3, OUTPUT + 32, 24, VRING_DESC_F_WRITE);
        }
        self.mem.write_bytes(base(q) + AVAIL + 4, &0u16.to_le_bytes()).unwrap();
        self.mem.write_bytes(base(q) + AVAIL + 2, &1u16.to_le_bytes()).unwrap();
        self.pci.bar_write(4, 0x1000 + u64::from(q) * 4, 2, u64::from(q));
        let frame = self.peer.recv().unwrap().expect(VIRGL_OP_CMD).unwrap();
        assert_eq!(&frame[..2], &q.to_le_bytes());
        assert_eq!(&frame[2..6], &(if q == 0 { 32u32 } else { 0 }).to_le_bytes());
        assert_eq!(&frame[6..], bytes);
    }

    fn wait_interrupt(&self, expected_isr: u64) {
        let start = Instant::now();
        loop {
            let events = self.irq.take_events();
            if !events.is_empty() {
                assert_eq!(events, [IrqEvent::Spi { intid: INTID_PCIE_INTA + 1, level: true }]);
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(self.pci.bar_read(4, 0x2000, 1), expected_isr);
        self.irq.take_events();
    }

    fn complete(&self, q: u16, reply: &[u8], used: u32) {
        self.peer.send(VIRGL_OP_CMD_REPLY, reply).unwrap();
        self.wait_interrupt(1);
        assert_eq!(self.mem.read_u32_le(base(q) + USED), Some(1 << 16));
        assert_eq!(self.mem.read_u32_le(base(q) + USED + 4), Some(0));
        assert_eq!(self.mem.read_u32_le(base(q) + USED + 8), Some(used));
    }

    fn blob(&self, opcode: u16, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> i32 {
        self.peer.send_fds(opcode, bytes, fds).unwrap();
        let reply = self.peer.recv().unwrap().expect(VIRGL_OP_BLOB_REPLY).unwrap();
        i32::from_le_bytes(reply.try_into().unwrap())
    }

    fn host_addr(&self, offset: u64) -> usize {
        let slots = self.mapper.mappings();
        assert_eq!(slots.len(), 1);
        let (ptr, base, size, writable) = slots[0];
        assert_eq!((base, size, writable), (BAR2, 8 << 30, true));
        assert!(offset < size as u64);
        ptr + offset as usize
    }

    fn host_byte(&self, offset: u64) -> u8 {
        // SAFETY: a populated page covers offset and no worker request is in flight.
        unsafe { (self.host_addr(offset) as *const u8).read_volatile() }
    }

    fn shutdown(&self) {
        self.backend.shutdown();
        self.peer.recv().unwrap().expect(VIRGL_OP_SHUTDOWN).unwrap();
        assert!(self.backend.thread.lock().unwrap().is_none());
        self.pci.on_bar_unmapped(2, BAR2);
        assert!(self.mapper.mappings().is_empty());
    }
}

#[test]
fn gpu_config_split_controlq_blob_round_trip_and_cursorq() {
    let gpu = Gpu::new();
    assert_eq!(gpu.pci.config_read(0, 4), 0x1050_1af4);
    let shm = gpu.pci.config_read(0x85, 1) as u16;
    assert_eq!(gpu.pci.config_read(shm + 3, 1), 8); // VIRTIO_PCI_CAP_SHARED_MEMORY_CFG
    assert_eq!(gpu.pci.config_read(shm + 4, 1), 2); // BAR 2
    assert_eq!(gpu.pci.config_read(shm + 5, 1), 1); // HOST_VISIBLE
    assert_eq!(gpu.backend.device_features(), VIRTIO_COMMON_FEATURES | GPU_FEATURES_TEST);
    assert_eq!(gpu.pci.bar_read(4, 0x3008, 4), 2);
    assert_eq!(gpu.pci.bar_read(4, 0x300c, 4), 5);
    gpu.backend.events.store(3, Ordering::Release);
    gpu.pci.bar_write(4, 0x3004, 4, 2);
    assert_eq!(gpu.pci.bar_read(4, 0x3000, 8), 1);
    gpu.backend.start_worker().unwrap();
    gpu.backend.start_worker().unwrap();
    gpu.activate();
    gpu.request(0);
    let offset = (8 << 30) - PAGE;
    let file = File::from(create_guest_ram_fd(PAGE as usize).unwrap());
    file.write_all_at(&[0x61], 0).unwrap();
    let req = VirglBlobMapReq { offset, len: PAGE, prot: 3 };
    assert_eq!(gpu.blob(VIRGL_OP_BLOB_MAP, &req.encode(), &[file.as_fd()]), 0);
    assert_eq!(gpu.host_byte(offset), 0x61);
    let unmap = VirglBlobUnmapReq { offset, len: PAGE };
    assert_eq!(gpu.blob(VIRGL_OP_BLOB_UNMAP, &unmap.encode(), &[]), 0);
    assert_guard(gpu.host_addr(offset));
    let mut reply = [0; 32];
    reply[..4].copy_from_slice(&VIRTIO_GPU_RESP_OK_MAP_INFO.to_le_bytes());
    reply[24..28].copy_from_slice(&VIRTIO_GPU_MAP_CACHE_WC.to_le_bytes());
    gpu.complete(0, &reply, 32);
    assert_eq!(gpu.mem.read_u32_le(RAM_BASE + OUTPUT), Some(VIRTIO_GPU_RESP_OK_MAP_INFO));
    assert_eq!(gpu.mem.read_u32_le(RAM_BASE + OUTPUT + 48), Some(VIRTIO_GPU_MAP_CACHE_WC));
    gpu.request(1);
    gpu.complete(1, &[], 0);
    gpu.shutdown();
}

#[test]
fn gpu_ready_requires_one_to_sixteen_scanouts() {
    for count in [0, 17] {
        assert!(matches!(Gpu::with_scanouts(count), Err(err) if err.kind() == ErrorKind::InvalidData));
    }
    for count in [1, 16] {
        let gpu = Gpu::with_scanouts(count).unwrap();
        assert_eq!(gpu.pci.bar_read(4, 0x3008, 4), u64::from(count));
        gpu.shutdown();
    }
}

#[test]
fn idle_worker_loss_interrupts_the_activated_guest_without_a_kick() {
    let gpu = Gpu::new();
    gpu.activate();
    gpu.peer.disconnect();
    gpu.wait_interrupt(2);
    assert!(gpu.backend.needs_reset());
    assert_ne!(gpu.pci.bar_read(4, 0x14, 1) & 0x40, 0);
    assert_eq!(gpu.mem.read_u32_le(base(0) + USED), Some(0));
    gpu.pci.bar_write(4, 0x14, 1, 0);
    assert!(gpu.backend.needs_reset());
}

#[test]
fn malformed_fault_frames_disconnect_instead_of_allowing_reset() {
    for with_fd in [false, true] {
        let gpu = Gpu::new();
        gpu.activate();
        gpu.request(0);
        if with_fd {
            let fd = create_guest_ram_fd(PAGE as usize).unwrap();
            gpu.peer.send_fds(VIRGL_OP_DEVICE_FAULT, &[], &[fd.as_fd()]).unwrap();
        } else {
            gpu.peer.send(VIRGL_OP_DEVICE_FAULT, &[0]).unwrap();
        }
        gpu.wait_interrupt(2);
        assert_transport_failure(&gpu);
        gpu.pci.bar_write(4, 0x14, 1, 0);
        assert!(gpu.backend.needs_reset());
        assert_eq!(gpu.mem.read_u32_le(base(0) + USED), Some(0));
    }
}

#[test]
fn reset_racing_a_bad_command_reply_never_reuses_the_connection() {
    let gpu = Gpu::new();
    gpu.activate();
    gpu.request(0);
    thread::scope(|s| {
        s.spawn(|| gpu.pci.bar_write(4, 0x14, 1, 0));
        let start = Instant::now();
        while !gpu.backend.dispatch.stopping.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(2));
            thread::yield_now();
        }
        // The outstanding command must complete before RESET can be sent.
        // A RESET_DONE in its place cannot acknowledge either request.
        gpu.peer.send(VIRGL_OP_RESET_DONE, &[]).unwrap();
        assert!(matches!(gpu.peer.recv(), Err(err) if err.kind() == ErrorKind::UnexpectedEof));
    });
    assert!(gpu.backend.needs_reset());
    assert_eq!(gpu.mem.read_u32_le(base(0) + USED), Some(0));
}

#[test]
fn malformed_reset_ack_is_terminal() {
    let gpu = Gpu::new();
    gpu.activate();
    thread::scope(|s| {
        s.spawn(|| gpu.pci.bar_write(4, 0x14, 1, 0));
        gpu.peer.recv().unwrap().expect(VIRGL_OP_RESET).unwrap();
        assert_eq!(gpu.pci.bar_read(4, 0x14, 1), 0x0f);
        gpu.peer.send(VIRGL_OP_RESET_DONE, &[1]).unwrap();
    });
    assert!(matches!(gpu.peer.recv(), Err(err) if err.kind() == ErrorKind::UnexpectedEof));
    assert!(gpu.backend.needs_reset());
    assert!(gpu.pci.wait_quiet(std::time::Duration::ZERO).is_err(), "the worker may still use guest memory");
}

#[test]
fn gpu_device_fault_leaves_fenced_controlq_pending_until_pci_reset() {
    let gpu = Gpu::new();
    gpu.activate();
    let sentinel = [0xa5; 56];
    gpu.mem.write_bytes(base(0) + OUTPUT, &sentinel).unwrap();
    gpu.request_with_fence(0, Some(0x1234));
    gpu.peer.send(VIRGL_OP_DEVICE_FAULT, &[]).unwrap();
    gpu.wait_interrupt(2); // Config change only, no used-buffer notification.
    assert!(gpu.backend.needs_reset());
    assert_ne!(gpu.pci.bar_read(4, 0x14, 1) & 0x40, 0);
    assert_eq!(gpu.mem.read_u32_le(base(0) + USED), Some(0));
    let mut output = [0; 56];
    gpu.mem.read_bytes(base(0) + OUTPUT, &mut output).unwrap();
    assert_eq!(output, sentinel);

    gpu.reset();
    assert_eq!(gpu.mem.read_u32_le(base(0) + USED), Some(0));
    gpu.mem.write_u32_le(base(0) + AVAIL, 0).unwrap();
    gpu.activate();
    gpu.request(0);
    let mut reply = [0; 32];
    reply[..4].copy_from_slice(&VIRTIO_GPU_RESP_OK_MAP_INFO.to_le_bytes());
    gpu.complete(0, &reply, 32);
    gpu.shutdown();
}

#[test]
fn gpu_rejects_bad_blobs_and_reset_restores_remaining_pages() {
    let gpu = Gpu::new();
    gpu.activate();
    gpu.request(0);
    let file = File::from(create_guest_ram_fd(PAGE as usize).unwrap());
    file.write_all_at(&[0xd1], 0).unwrap();
    let req = VirglBlobMapReq { offset: PAGE, len: PAGE, prot: 3 };
    for bad in [
        VirglBlobMapReq { prot: libc::PROT_EXEC as u32, ..req },
        VirglBlobMapReq { prot: libc::PROT_READ as u32, ..req },
        VirglBlobMapReq { offset: 8 << 30, ..req },
        VirglBlobMapReq { offset: u64::MAX - PAGE + 1, ..req },
        VirglBlobMapReq { offset: 1, ..req },
        VirglBlobMapReq { len: PAGE * 2, ..req },
        VirglBlobMapReq { len: 0, ..req },
    ] {
        assert!(gpu.blob(VIRGL_OP_BLOB_MAP, &bad.encode(), &[file.as_fd()]) < 0);
    }
    // SAFETY: create a fresh, deliberately unsealed memfd.
    let raw = unsafe { libc::memfd_create(c"unsealed-blob".as_ptr(), libc::MFD_ALLOW_SEALING) };
    assert!(raw >= 0);
    // SAFETY: raw is a uniquely owned memfd.
    let unsealed = unsafe { File::from_raw_fd(raw) };
    unsealed.set_len(PAGE).unwrap();
    let ordinary = tempfile::tempfile().unwrap();
    ordinary.set_len(PAGE).unwrap();
    for fd in [unsealed.as_fd(), ordinary.as_fd()] {
        assert!(gpu.blob(VIRGL_OP_BLOB_MAP, &req.encode(), &[fd]) < 0);
    }
    assert!(gpu.blob(VIRGL_OP_BLOB_MAP, &req.encode(), &[]) < 0);
    assert!(gpu.blob(VIRGL_OP_BLOB_MAP, &req.encode(), &[file.as_fd(); 2]) < 0);
    let bad_unmap = VirglBlobUnmapReq { offset: 1, len: PAGE };
    assert!(gpu.blob(VIRGL_OP_BLOB_UNMAP, &bad_unmap.encode(), &[]) < 0);
    assert_guard(gpu.host_addr(PAGE));
    assert_eq!(gpu.blob(VIRGL_OP_BLOB_MAP, &req.encode(), &[file.as_fd()]), 0);
    gpu.complete(0, &[], 0);
    assert_eq!(gpu.host_byte(PAGE), 0xd1);
    gpu.reset();
    assert_guard(gpu.host_addr(PAGE));
    gpu.mem.write_u32_le(base(0) + AVAIL, 0).unwrap();
    gpu.activate();
    gpu.request(1);
    gpu.complete(1, &[], 0);
    gpu.shutdown();
}

#[test]
fn gpu_rejects_oversize_and_closed_smram_dma_in_both_directions() {
    let gpu = Gpu::new();
    let d = Descriptor { addr: RAM_BASE + INPUT, len: 24, write: false };
    let oversized = Descriptor { len: u32::MAX, ..d };
    assert_eq!(gpu.backend.dispatch.command(0, &gpu.mem, &[oversized]).unwrap(), 0);
    // A worker-shared GuestMemory can no longer acquire exclusions. Exercise
    // both descriptor checks on separate memory before any I/O can be issued.
    let mem = GuestMemory::new(16 * PAGE as usize).unwrap();
    mem.set_smm_dma_exclusions(false, Some((d.addr, PAGE)));
    assert_eq!(gpu.backend.dispatch.command(0, &mem, &[d]).unwrap(), 0);
    let out = Descriptor { addr: RAM_BASE + OUTPUT, len: 24, write: true };
    mem.set_smm_dma_exclusions(false, Some((out.addr, PAGE)));
    assert_eq!(gpu.backend.dispatch.command(0, &mem, &[d, out]).unwrap(), 0);
    gpu.shutdown();
}

#[test]
fn gpu_shutdown_interrupts_in_flight_worker_read() {
    let gpu = Gpu::new();
    gpu.activate();
    gpu.request(0);
    let start = Instant::now();
    gpu.shutdown();
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn gpu_oversize_reply_does_not_touch_guest_and_requests_reset() {
    let gpu = Gpu::new();
    gpu.activate();
    gpu.request(0);
    gpu.peer.send(VIRGL_OP_CMD_REPLY, &[0xff; 33]).unwrap();
    gpu.wait_interrupt(2);
    assert_transport_failure(&gpu);
    assert_eq!(gpu.mem.read_u32_le(RAM_BASE + OUTPUT), Some(0));
    assert_eq!(gpu.mem.read_u32_le(RAM_BASE + USED + 8), Some(0));
    gpu.pci.bar_write(4, 0x14, 1, 0);
    assert!(gpu.backend.needs_reset());
}

#[test]
fn gpu_rejects_smram_and_invalid_dimensions_before_hello() {
    use std::io::Read;

    for (width, height, smram) in [
        (VIRGL_MIN_DIM - 1, 768, false),
        (VIRGL_MAX_DIM + 1, 768, false),
        (1024, VIRGL_MIN_DIM - 1, false),
        (1024, VIRGL_MAX_DIM + 1, false),
        (VIRGL_MAX_DIM, VIRGL_MIN_DIM, true),
    ] {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mem = Arc::new(GuestMemory::new(PAGE as usize).unwrap());
        if smram {
            mem.set_smm_dma_exclusions(false, Some((RAM_BASE, PAGE)));
        }
        let cfg = VirtioGpuConfig { width, height, ..VirtioGpuConfig::new(PathBuf::new()) };
        let result = VirtioGpuDevice::from_stream_deferred(
            socket,
            cfg,
            mem.clone(),
            Arc::new(FakeStage2Mapper::new()),
        );
        let err = result.err().expect("handshake should have failed");
        if smram {
            assert!(err.to_string().contains("SMRAM"));
        } else {
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
        assert!(!mem.is_shared_with_external_worker());
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn gpu_bad_feature_ack_aborts_activation_and_sets_needs_reset() {
    let gpu = Gpu::new();
    gpu.negotiate(&[1]);
    assert!(gpu.backend.needs_reset());
    assert_ne!(gpu.pci.bar_read(4, 0x14, 1) & 0x40, 0);
    assert!(gpu.backend.dispatch.activation.lock().unwrap().is_none());
    assert!(gpu.peer.recv().is_err());
}

fn assert_transport_failure(gpu: &Gpu) {
    assert!(matches!(gpu.peer.recv(), Err(err) if err.kind() == ErrorKind::UnexpectedEof));
    let start = Instant::now();
    while !gpu.backend.needs_reset() {
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(1));
    }
    assert_ne!(gpu.pci.bar_read(4, 0x14, 1) & 0x40, 0);
}

#[test]
fn gpu_limits_nested_blob_operations_before_the_command_reply() {
    let gpu = Gpu::new();
    gpu.activate();
    gpu.request(0);
    let unmap = VirglBlobUnmapReq { offset: 0, len: PAGE }.encode();
    for _ in 0..MAX_NESTED_MAP_OPS {
        assert_eq!(gpu.blob(VIRGL_OP_BLOB_UNMAP, &unmap, &[]), 0);
    }
    gpu.peer.send(VIRGL_OP_BLOB_UNMAP, &unmap).unwrap();
    assert_transport_failure(&gpu);
}

#[test]
fn gpu_poison_revokes_stage2_permanently_even_across_reset() {
    let gpu = Gpu::new();
    gpu.activate();
    gpu.request(0);
    gpu.backend.dispatch.hostmem.fail_restore.store(true, Ordering::Release);
    let unmap = VirglBlobUnmapReq { offset: PAGE, len: PAGE }.encode();
    gpu.peer.send(VIRGL_OP_BLOB_UNMAP, &unmap).unwrap();
    assert_transport_failure(&gpu);
    assert!(gpu.mapper.mappings().is_empty());
    gpu.pci.bar_write(4, 0x14, 1, 0);
    gpu.pci.on_bar_mapped(2, 2 * BAR2);
    assert!(gpu.mapper.mappings().is_empty());
    assert!(gpu.backend.needs_reset());
}
