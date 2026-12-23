// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::devices::vmbus::{
    HVCALL_POST_MESSAGE, HVCALL_SIGNAL_EVENT, HypercallInfo, SynicBackend, SynicMsrUpdate,
    VMBUS_VERSION_WIN10, VmbusBridge, VmbusExitHandler,
};
use crate::mem::GuestMemory;
use std::sync::atomic::{AtomicU32, Ordering};

const TX: u64 = 8 * 4096;
const RX: u64 = 10 * 4096;
const PENDING: u64 = RX + 12;

struct Synic;

impl SynicBackend for Synic {
    fn post_message(&self, _: u32, _: u8, _: u32, _: &[u8]) -> Result<(), VmmError> {
        Ok(())
    }

    fn signal_event_flag(&self, _: u32, _: u8, _: u16) -> Result<(), VmmError> {
        Ok(())
    }

    fn register_eventfd(&self, _: u32, _: RawFd) -> Result<(), VmmError> {
        Err(VmmError::NoDevice)
    }

    fn unregister_eventfd(&self, _: u32, _: RawFd) -> Result<(), VmmError> {
        unreachable!()
    }

    fn on_synic_msr(&self, _: SynicMsrUpdate) {}
}

struct Guest {
    bus: Arc<VmbusBridge>,
    mem: Arc<GuestMemory>,
    daemon: UnixStream,
}

impl Guest {
    fn open() -> Self {
        let (stream, daemon) = UnixStream::pair().unwrap();
        daemon.set_read_timeout(Some(TIMEOUT)).unwrap();
        daemon.set_write_timeout(Some(TIMEOUT)).unwrap();
        let cfg = GpupvChannelConfig::vgpu("vgpu.sock".into());
        let device = GpupvChannelDevice::from_stream_deferred(stream, cfg, None).unwrap();
        let mem = Arc::new(GuestMemory::new_shm(0, 16 * 4096).unwrap());
        let bus = VmbusBridge::new(mem.clone(), Arc::new(Synic), 7, BASE, 4096).unwrap();
        device.start_worker().unwrap();
        assert_eq!(bus.register_device(device).unwrap(), 1);
        let post = |kind, words: &[u32]| {
            let size = 8 + size_of_val(words) as u32;
            let bytes: Vec<_> = [1, 0, 1, size, kind, 0]
                .into_iter()
                .chain(words.iter().copied())
                .flat_map(u32::to_le_bytes)
                .collect();
            mem.write_bytes(4096, &bytes).unwrap();
            let call = HypercallInfo {
                input: u64::from(HVCALL_POST_MESSAGE),
                params: [4096, 0],
                longmode: true,
                ..Default::default()
            };
            assert_eq!(bus.on_hypercall(call), 0);
        };
        post(14, &[VMBUS_VERSION_WIN10, 0, 0, 0, 0x3000, 0, 0x4000, 0]); // contact
        post(3, &[]); // request offers
        // GPADL 1, one four-page range. Each direction has one control and one data page.
        post(8, &[1, 1, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0]);
        let mut open = [0; 35];
        open[..5].copy_from_slice(&[1, 1, 1, 0, 2]);
        post(5, &open);
        assert_event(&daemon, FrameKind::ChannelOpened, ASKS, &[]);
        Self { bus, mem, daemon }
    }

    fn control<T>(&self, gpa: u64, access: impl FnOnce(&AtomicU32) -> T) -> T {
        let _dma = self.mem.begin_dma();
        let (ptr, _) = self.mem.resolve_slices(gpa, 4).unwrap();
        assert!(ptr.cast::<AtomicU32>().is_aligned());
        // SAFETY: Both peers use aligned atomic accesses to these live control words.
        access(unsafe { AtomicU32::from_ptr(ptr.cast()) })
    }

    fn load(&self, gpa: u64) -> u32 {
        self.control(gpa, |w| u32::from_le(w.load(Ordering::Acquire)))
    }

    fn wait_for(&self, gpa: u64, value: u32) {
        let start = Instant::now();
        while self.load(gpa) != value {
            assert!(start.elapsed() < TIMEOUT, "ring word {gpa:#x} did not reach {value}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn publish_and_notify(&self, gpa: u64, value: u32) {
        self.control(gpa, |w| w.store(value.to_le(), Ordering::Release));
        let call = HypercallInfo {
            input: u64::from(HVCALL_SIGNAL_EVENT) | (1 << 16),
            params: [1, 0],
            longmode: true,
            ..Default::default()
        };
        assert_eq!(self.bus.on_hypercall(call), 0);
    }

    fn request(&self, tx: u64, payload: &[u8]) -> u64 {
        let offset = self.load(TX);
        let len = 16 + payload.len();
        assert!(len.is_multiple_of(8) && offset as usize + len + 8 < 4096);
        let mut bytes = Vec::new();
        for field in [VmbusPacketKind::Inband as u16, 2, (len / 8) as u16, wire::NEED_COMP] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend(tx.to_le_bytes());
        bytes.extend(payload);
        bytes.extend((u64::from(offset) << 32).to_le_bytes());
        self.mem.write_bytes(TX + 4096 + u64::from(offset), &bytes).unwrap();
        self.publish_and_notify(TX, offset + bytes.len() as u32);
        let (header, data) = read_frame(&self.daemon);
        assert_ne!(header.transaction, 0);
        assert!(header.flags.wants_completion());
        assert_eq!(data, payload);
        header.transaction
    }
}

#[test]
fn cpu_wait_keeps_the_blocked_daemon_completions_pending_send_size_armed() {
    let mut guest = Guest::open();
    let daemon_tx = guest.request(42, b"request!");
    // With the 16-byte descriptor and 8-byte footer, 4032 bytes leave 64
    // free. A 152-byte completion blocks, but the local 32-byte reply fits.
    guest.daemon.write_all(&frame(FrameKind::Inband, 0, 0, &[0; 4008])).unwrap();
    guest.daemon.write_all(&frame(FrameKind::Completion, 0, daemon_tx, &[0xab; 128])).unwrap();
    guest.wait_for(PENDING, 152);
    assert_eq!(guest.load(RX), 4032);
    let mut wait = cpu_wait(false);
    wait.resize(32, 0);
    guest.request(43, &wait);
    assert_eq!(guest.load(PENDING), 152);
    assert_eq!(guest.load(RX), 4032);

    // One notification on crossing the threshold must commit the wrapped reply.
    guest.publish_and_notify(RX + 4, 4032);
    guest.wait_for(RX, 88);
    assert_eq!(guest.load(PENDING), 0);
    assert_eq!(guest.mem.read_u64_le(RX + 4096 + 4032 + 8), Some(42));
    assert_eq!(guest.mem.read_u64_le(RX + 4096), Some(0xabab_abab_abab_abab));
}

#[test]
fn permanently_oversized_packet_stops_relay_without_waiting_for_a_kick() {
    let mut guest = Guest::open();
    // Fits a daemon frame, exceeds both this ring and the VMBus len8 field.
    guest.daemon.write_all(&frame(FrameKind::Inband, 0, 1, &vec![0; 512 << 10])).unwrap();
    assert_eq!(guest.daemon.read(&mut [0]).unwrap(), 0);
    assert_eq!(guest.load(RX), 0);
    assert_eq!(guest.load(PENDING), 0);
}
