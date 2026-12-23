// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Service 2 (`KOSM_BUS_SVC_INPUT`): initializes `<run_dir>/kosm-input.shm` (64 KiB)
//! and runs the dedicated `kosm-input-irq` thread polling `<run_dir>/kosm-input.wake`
//! to raise MSI-X vector 4 without involving QEMU's main event loop.

use crate::HostCallbacks;
use crate::os_poll::Poller;
use crate::shm::{PipePair, ShmRegion, WakeFifo, bump_private_epoch, shm_write_bytes};
use crate::worker::ServiceWorker;
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_INPUT_SIZE, KOSM_BUS_MSIX_INPUT_BASE, KOSM_BUS_RING_F_HOST_TO_GUEST,
    KOSM_BUS_RING_F_IRQ_COALESCE, KOSM_BUS_RING_MAGIC, KOSM_BUS_RING_VERSION, KOSM_BUS_SVC_INPUT,
    KOSM_INPUT_CAP_KBD, KOSM_INPUT_CAP_MOUSE, KOSM_INPUT_CAP_TABLET, KOSM_INPUT_SHM_FILE,
    KOSM_INPUT_SLICE_CAPACITY, KOSM_INPUT_SLICE_DESC_OFFSET, KOSM_INPUT_SLICE_ENTRY_SIZE,
    KOSM_INPUT_SLICE_HDR_OFFSET, KOSM_INPUT_SVC_STATE_ACTIVE_PTR_OFF, KOSM_INPUT_SVC_STATE_CAPS_OFF,
    KOSM_INPUT_WAKE_FILE, KOSM_IRQ_ALWAYS, KOSM_IRQ_ARMED, KOSM_IRQ_FIRED, KosmInputEvent, RingGeometry,
    doorbell_offset,
};
use std::io;
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const TAG_STOP: usize = 1;
const TAG_WAKE: usize = 2;

const FLOCK_TIMEOUT: Duration = Duration::from_millis(10);
const FLOCK_RETRY_STEP: Duration = Duration::from_micros(500);

/// Advisory non-blocking bounded `flock(LOCK_EX | LOCK_NB)` RAII guard serializing multiple
/// host producers (e.g. `guesthouse-screen` via `InputRingWriter` and `guesthouse-vmm` via
/// `InputService`) writing concurrently to `<run_dir>/kosm-input.shm` without modifying the
/// SPSC guest ABI and without allowing a stalled peer to wedge the VMM control thread.
struct FlockGuard {
    fd: RawFd,
}

impl FlockGuard {
    fn lock_exclusive(fd: RawFd) -> io::Result<Self> {
        let deadline = Instant::now() + FLOCK_TIMEOUT;
        loop {
            // SAFETY: `fd` is a live open file descriptor owned by `ShmRegion`.
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { fd });
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "timed out acquiring kosm-input advisory flock",
                    ));
                }
                thread::sleep(FLOCK_RETRY_STEP.min(deadline - now));
                continue;
            }
            return Err(err);
        }
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        loop {
            // SAFETY: `self.fd` was exclusively locked by this guard and remains open.
            if unsafe { libc::flock(self.fd, libc::LOCK_UN) } == 0 {
                break;
            }
            if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
    }
}

#[inline]
fn encode_input_event(ev: KosmInputEvent) -> [u8; KOSM_INPUT_SLICE_ENTRY_SIZE as usize] {
    let mut buf = [0u8; KOSM_INPUT_SLICE_ENTRY_SIZE as usize];
    buf[0] = ev.kind;
    buf[1] = ev.flags;
    buf[2..4].copy_from_slice(&ev.pad.to_le_bytes());
    buf[4..8].copy_from_slice(&ev.code.to_le_bytes());
    buf[8..12].copy_from_slice(&ev.value.to_le_bytes());
    buf[12..16].copy_from_slice(&ev.seq_or_ts.to_le_bytes());
    buf
}

pub struct InputService {
    worker: ServiceWorker,
    shm: Arc<ShmRegion>,
    callbacks: Arc<HostCallbacks>,
    /// Serializes intra-process threads sharing `shm.as_raw_fd()` (since BSD `flock(2)` locks
    /// per open file description) and owns the monotonic producer sequence counter.
    producer_lock: Mutex<u32>,
    epoch: AtomicU32,
    reset_flock_warned: AtomicBool,
}

impl InputService {
    #[cfg(test)]
    fn start(run_dir: &Path, callbacks: Arc<HostCallbacks>) -> io::Result<Self> {
        let service = Self::prepare(run_dir, callbacks)?;
        service.start_workers()?;
        Ok(service)
    }

    pub(crate) fn prepare(run_dir: &Path, callbacks: Arc<HostCallbacks>) -> io::Result<Self> {
        let shm_path = run_dir.join(KOSM_INPUT_SHM_FILE);
        let wake_path = run_dir.join(KOSM_INPUT_WAKE_FILE);

        let shm = Arc::new(ShmRegion::create_file_backed(shm_path, KOSM_BUS_BAR4_INPUT_SIZE as usize)?);
        let wake_fifo = WakeFifo::create(wake_path)?;
        let stop_pipe = Arc::new(PipePair::new()?);

        // Zero header page (keeping descriptor pages sparse until touched).
        shm.zero_range(0, KOSM_INPUT_SLICE_DESC_OFFSET as usize);
        init_input_ring(&shm);

        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        kq.add_read(wake_fifo.as_raw_fd(), TAG_WAKE)?;

        let worker_shm = Arc::clone(&shm);
        let worker_stop = Arc::clone(&stop_pipe);
        let worker_cb = Arc::clone(&callbacks);
        let worker = ServiceWorker::new("kosm-input-irq", stop_pipe, move || {
            input_irq_loop(kq, wake_fifo, worker_stop, worker_shm, worker_cb);
        });

        Ok(Self {
            shm,
            callbacks,
            producer_lock: Mutex::new(1),
            epoch: AtomicU32::new(1),
            reset_flock_warned: AtomicBool::new(false),
            worker,
        })
    }

    pub(crate) fn start_workers(&self) -> io::Result<()> {
        self.worker.start()
    }

    #[inline]
    pub fn shm_fd(&self) -> RawFd {
        self.shm.as_raw_fd()
    }

    /// Returns `true` once the guest Kosm-Input driver has probed and armed the BAR 4 input
    /// ring (`irq_state != KOSM_IRQ_ALWAYS`). During pre-OS UEFI boot and right after
    /// [`Self::reset`], `irq_state` stays `KOSM_IRQ_ALWAYS` (`0`) so this returns `false`.
    #[inline]
    pub fn guest_ready(&self) -> bool {
        let hdr = self.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        hdr.magic.load(Ordering::Acquire) == KOSM_BUS_RING_MAGIC
            && hdr.irq_state.load(Ordering::Acquire) != KOSM_IRQ_ALWAYS
    }

    /// Reads the guest-reported active pointer target (`0 = tablet`, `1 = mouse`).
    #[inline]
    pub fn active_pointer(&self) -> u32 {
        let hdr = self.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        hdr.svc_state_load_u32(KOSM_INPUT_SVC_STATE_ACTIVE_PTR_OFF, Ordering::Acquire)
    }

    /// Appends up to `events.len()` events into `<run_dir>/kosm-input.shm` under both an
    /// intra-process mutex and cross-process advisory `flock(LOCK_EX)`, then raises MSI-X
    /// vector 4 directly when IRQ coalescing permits.
    pub fn push_batch(&self, events: &[KosmInputEvent]) -> io::Result<usize> {
        self.push(events, false)
    }

    /// As [`Self::push_batch`], but all of them or, if there is no room for that, none: `false`. Whoever
    /// sends a batch again because a part of it didn't fit would give the guest the rest twice.
    pub fn push_whole(&self, events: &[KosmInputEvent]) -> io::Result<bool> {
        Ok(self.push(events, true)? == events.len())
    }

    fn push(&self, events: &[KosmInputEvent], whole: bool) -> io::Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }

        let (to_write, should_raise) = {
            let mut seq = self.producer_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _flock = FlockGuard::lock_exclusive(self.shm.as_raw_fd())?;

            let hdr = self.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
            if hdr.magic.load(Ordering::Acquire) != KOSM_BUS_RING_MAGIC {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "kosm-bus input ring closed"));
            }

            let capacity = KOSM_INPUT_SLICE_CAPACITY;
            let mask = u64::from(capacity - 1);
            let desc_offset = KOSM_INPUT_SLICE_DESC_OFFSET as usize;
            let entry_size = KOSM_INPUT_SLICE_ENTRY_SIZE as usize;

            let head = hdr.head.load(Ordering::Acquire);
            let tail = hdr.tail.load(Ordering::Acquire);
            let used = head.wrapping_sub(tail);
            if used > u64::from(capacity) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "corrupt kosm-bus input ring indices",
                ));
            }

            let free = (u64::from(capacity) - used) as usize;
            let to_write = if whole && events.len() > free { 0 } else { events.len().min(free) };
            if to_write < events.len() {
                hdr.prod_full.fetch_add((events.len() - to_write) as u64, Ordering::Relaxed);
            }

            for (i, &orig) in events[..to_write].iter().enumerate() {
                let mut ev = orig;
                if ev.seq_or_ts == 0 {
                    ev.seq_or_ts = *seq;
                    *seq = seq.wrapping_add(1).max(1);
                }
                let slot = (head.wrapping_add(i as u64) & mask) as usize;
                let off = desc_offset + slot * entry_size;
                let dst = self
                    .shm
                    .ptr_at(off, entry_size)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "input slot out of bounds"))?;
                let bytes = encode_input_event(ev);
                // SAFETY: `dst` points to `entry_size` writable bytes inside `self.shm`, and the
                // producer owns `slot` under exclusive lock because `used + i < capacity`.
                unsafe { shm_write_bytes(dst, &bytes) };
            }

            if to_write > 0 {
                hdr.head.store(head.wrapping_add(to_write as u64), Ordering::Release);
            }
            fence(Ordering::SeqCst);

            let irq = hdr.irq_state.load(Ordering::Acquire);
            let should_raise = if irq == KOSM_IRQ_ALWAYS {
                true
            } else if irq == KOSM_IRQ_ARMED {
                hdr.irq_state
                    .compare_exchange(KOSM_IRQ_ARMED, KOSM_IRQ_FIRED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            } else {
                false
            };

            if should_raise {
                hdr.prod_kicks.fetch_add(1, Ordering::Relaxed);
                hdr.cons_irqs.fetch_add(1, Ordering::Relaxed);
            }
            (to_write, should_raise)
        };

        if should_raise {
            self.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_INPUT_BASE));
        }
        Ok(to_write)
    }

    /// Alias for [`Self::push_batch`].
    #[inline]
    pub fn push_events(&self, events: &[KosmInputEvent]) -> io::Result<usize> {
        self.push_batch(events)
    }

    pub fn reset(&self) {
        let _seq = self.producer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _flock = match FlockGuard::lock_exclusive(self.shm.as_raw_fd()) {
            Ok(guard) => Some(guard),
            Err(err) => {
                if !self.reset_flock_warned.swap(true, Ordering::Relaxed) {
                    eprintln!("kosm-input: reset proceeding without advisory flock: {err}");
                }
                None
            }
        };
        let hdr = self.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        hdr.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Release);
        let next_epoch = bump_private_epoch(&self.epoch);
        hdr.epoch.store(next_epoch, Ordering::Release);
    }
}

impl crate::KosmBusHost {
    /// Returns `true` when Service 2 (Kosm-Input) is enabled on this hub.
    #[inline]
    pub fn has_input_service(&self) -> bool {
        self.input.is_some()
    }

    /// Returns `true` when Service 2 (Kosm-Input) is enabled and the guest driver has armed
    /// the BAR 4 input ring (false during pre-OS UEFI boot and immediately after reset).
    #[inline]
    pub fn input_guest_ready(&self) -> bool {
        self.input.as_ref().is_some_and(InputService::guest_ready)
    }

    /// Reads the active pointer target (`0 = tablet`, `1 = mouse`) advertised in the Input ring.
    #[inline]
    pub fn input_active_pointer(&self) -> u32 {
        self.input.as_ref().map_or(0, InputService::active_pointer)
    }

    /// Appends a batch of `KosmInputEvent`s directly into `<run_dir>/kosm-input.shm` under
    /// cross-process advisory `flock(LOCK_EX)` and raises MSI-X vector 4 directly when armed.
    pub fn push_input_batch(&self, events: &[KosmInputEvent]) -> io::Result<usize> {
        let Some(ref inp) = self.input else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "kosm-bus input service is not enabled"));
        };
        inp.push_batch(events)
    }

    /// As [`Self::push_input_batch`], but all of the events or none, which `false` says.
    pub fn push_whole_input(&self, events: &[KosmInputEvent]) -> io::Result<bool> {
        let Some(ref inp) = self.input else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "kosm-bus input service is not enabled"));
        };
        inp.push_whole(events)
    }

    /// Alias for [`Self::push_input_batch`].
    #[inline]
    pub fn push_input_events(&self, events: &[KosmInputEvent]) -> io::Result<usize> {
        let Some(ref inp) = self.input else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "kosm-bus input service is not enabled"));
        };
        inp.push_events(events)
    }
}

impl Drop for InputService {
    fn drop(&mut self) {
        let hdr = self.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        hdr.magic.store(0, Ordering::Release);
    }
}

fn init_input_ring(shm: &ShmRegion) {
    let hdr = shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
    let geom = RingGeometry {
        magic: KOSM_BUS_RING_MAGIC,
        version: KOSM_BUS_RING_VERSION,
        service_id: KOSM_BUS_SVC_INPUT,
        queue_id: 0,
        capacity: KOSM_INPUT_SLICE_CAPACITY,
        entry_size: KOSM_INPUT_SLICE_ENTRY_SIZE,
        desc_offset: KOSM_INPUT_SLICE_DESC_OFFSET,
        data_offset: 0,
        data_size: 0,
        flags: KOSM_BUS_RING_F_IRQ_COALESCE | KOSM_BUS_RING_F_HOST_TO_GUEST,
        msix_vector: u32::from(KOSM_BUS_MSIX_INPUT_BASE),
        doorbell_offset: doorbell_offset(KOSM_BUS_SVC_INPUT, 0).expect("input doorbell offset valid"),
        region_size: KOSM_BUS_BAR4_INPUT_SIZE,
    };
    debug_assert_eq!(geom.validate_in_slice(KOSM_BUS_BAR4_INPUT_SIZE), Ok(()));

    hdr.head.store(0, Ordering::Relaxed);
    hdr.prod_sleeping.store(0, Ordering::Relaxed);
    hdr.prod_epoch.store(0, Ordering::Relaxed);
    hdr.prod_kicks.store(0, Ordering::Relaxed);
    hdr.prod_full.store(0, Ordering::Relaxed);

    hdr.tail.store(0, Ordering::Relaxed);
    hdr.cons_sleeping.store(1, Ordering::Relaxed);
    hdr.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Relaxed);
    hdr.epoch.store(1, Ordering::Relaxed);
    hdr.cons_flags.store(0, Ordering::Relaxed);
    hdr.cons_irqs.store(0, Ordering::Relaxed);
    hdr.cons_batches.store(0, Ordering::Relaxed);

    hdr.svc_state_store_u32(KOSM_INPUT_SVC_STATE_ACTIVE_PTR_OFF, 0, Ordering::Relaxed);
    hdr.svc_state_store_u32(
        KOSM_INPUT_SVC_STATE_CAPS_OFF,
        KOSM_INPUT_CAP_MOUSE | KOSM_INPUT_CAP_TABLET | KOSM_INPUT_CAP_KBD,
        Ordering::Relaxed,
    );

    // Publish geometry with `magic` stored last (Release).
    hdr.publish_geometry(&geom);
}

fn input_irq_loop(
    kq: Poller,
    wake_fifo: WakeFifo,
    stop_pipe: Arc<PipePair>,
    shm: Arc<ShmRegion>,
    callbacks: Arc<HostCallbacks>,
) {
    let mut events = [crate::os_poll::Event::default(); 4];
    let hdr = shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);

    while let Ok(n) = kq.wait(&mut events, None) {
        let mut should_stop = false;
        let mut wake_ready = false;

        for ev in &events[..n] {
            match ev.tag {
                TAG_STOP => {
                    stop_pipe.drain();
                    should_stop = true;
                }
                TAG_WAKE if wake_fifo.drain() > 0 => {
                    wake_ready = true;
                }
                _ => {}
            }
        }

        if should_stop {
            break;
        }
        if wake_ready {
            // Complete ARMED -> FIRED if the producer did not already perform the CAS.
            // When `InputRingWriter` already won the ARMED -> FIRED CAS before writing
            // to `kosm-input.wake`, `irq_state` is already FIRED and we still raise MSI-X 4.
            let _ = hdr.irq_state.compare_exchange(
                KOSM_IRQ_ARMED,
                KOSM_IRQ_FIRED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            hdr.cons_irqs.fetch_add(1, Ordering::Relaxed);
            callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_INPUT_BASE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RaiseMsixHandler;
    use crate::shm::{c_path, shm_read_bytes};
    use guesthouse_kosm_bus_proto::KosmRingHdr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn make_temp_dir(tag: &str) -> std::path::PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::path::PathBuf::from(format!("/tmp/kb-inp-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn decode_event(bytes: &[u8; 16]) -> KosmInputEvent {
        KosmInputEvent {
            kind: bytes[0],
            flags: bytes[1],
            pad: u16::from_le_bytes(bytes[2..4].try_into().unwrap()),
            code: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            value: i32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            seq_or_ts: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        }
    }

    fn read_slot(shm: &ShmRegion, slot: usize) -> KosmInputEvent {
        let off = KOSM_INPUT_SLICE_DESC_OFFSET as usize + slot * (KOSM_INPUT_SLICE_ENTRY_SIZE as usize);
        let mut raw = [0u8; 16];
        // SAFETY: `slot < KOSM_INPUT_SLICE_CAPACITY`, so `off..off+16` lies within `shm`.
        unsafe { shm_read_bytes(shm.ptr_at(off, 16).unwrap(), &mut raw) };
        decode_event(&raw)
    }

    #[test]
    fn a_batch_without_room_for_all_of_it_leaves_nothing_behind() {
        let dir = make_temp_dir("whole");
        let svc = InputService::start(&dir, Arc::new(HostCallbacks::default())).unwrap();
        let hdr = svc.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        let key = |value| KosmInputEvent { kind: 1, flags: 1, pad: 0, code: 30, value, seq_or_ts: 0 };
        let filler = vec![key(0); KOSM_INPUT_SLICE_CAPACITY as usize - 1];
        assert!(svc.push_whole(&filler).unwrap());
        let head = hdr.head.load(Ordering::Acquire);

        assert!(!svc.push_whole(&[key(1), key(0)]).unwrap());
        assert_eq!(hdr.head.load(Ordering::Acquire), head);
        assert_eq!(hdr.prod_full.load(Ordering::Acquire), 2);

        hdr.tail.store(1, Ordering::Release);
        assert!(svc.push_whole(&[key(1), key(0)]).unwrap());
        assert_eq!(hdr.head.load(Ordering::Acquire), head + 2);
        assert_eq!(svc.push_batch(&[key(1)]).unwrap(), 0, "it's full now");
    }

    #[test]
    fn guest_ready_and_direct_push_batch_coalesce_msix() {
        let dir = make_temp_dir("ready");
        let msix_count = Arc::new(AtomicUsize::new(0));
        let msix_vec = Arc::new(AtomicU32::new(0));
        let c1 = Arc::clone(&msix_count);
        let v1 = Arc::clone(&msix_vec);
        let callbacks = Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
                v1.store(vec, Ordering::Release);
                c1.fetch_add(1, Ordering::AcqRel);
            })),
            ..HostCallbacks::default()
        });

        let svc = InputService::start(&dir, callbacks).unwrap();
        // Before guest driver probes, irq_state is ALWAYS -> guest_ready is false.
        assert!(!svc.guest_ready());

        // Guest driver probes and arms IRQ coalescing.
        let hdr = svc.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);
        assert!(svc.guest_ready());

        // First direct push transitions ARMED -> FIRED and raises MSI-X vector 4.
        let ev1 = KosmInputEvent { kind: 1, flags: 1, pad: 0, code: 30, value: 1, seq_or_ts: 0 };
        assert_eq!(svc.push_batch(&[ev1]).unwrap(), 1);
        assert_eq!(hdr.irq_state.load(Ordering::Acquire), KOSM_IRQ_FIRED);
        assert!(svc.guest_ready());
        assert_eq!(msix_count.load(Ordering::Acquire), 1);
        assert_eq!(msix_vec.load(Ordering::Acquire), u32::from(KOSM_BUS_MSIX_INPUT_BASE));

        // Second push while FIRED appends without firing duplicate MSI-X.
        let ev2 = KosmInputEvent { kind: 1, flags: 1, pad: 0, code: 30, value: 0, seq_or_ts: 0 };
        assert_eq!(svc.push_events(&[ev2]).unwrap(), 1);
        assert_eq!(msix_count.load(Ordering::Acquire), 1);

        // Verify both events arrived intact at slots 0 and 1.
        assert_eq!(hdr.head.load(Ordering::Acquire), 2);
        let got0 = read_slot(&svc.shm, 0);
        let got1 = read_slot(&svc.shm, 1);
        assert_eq!((got0.kind, got0.code, got0.value), (1, 30, 1));
        assert_eq!((got1.kind, got1.code, got1.value), (1, 30, 0));
        assert!(got0.seq_or_ts > 0 && got1.seq_or_ts > got0.seq_or_ts);

        // Reset restores ALWAYS -> guest_ready returns false again (pre-OS UEFI reboot).
        svc.reset();
        assert!(!svc.guest_ready());

        drop(svc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flock_serializes_concurrent_service_and_external_producers_without_corruption() {
        let dir = make_temp_dir("flock");
        let msix_count = Arc::new(AtomicUsize::new(0));
        let c1 = Arc::clone(&msix_count);
        let callbacks = Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |_| {
                c1.fetch_add(1, Ordering::Relaxed);
            })),
            ..HostCallbacks::default()
        });

        let svc = Arc::new(InputService::start(&dir, callbacks).unwrap());
        let hdr = svc.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);

        const PER_PRODUCER: u32 = 2_000;
        const NUM_SERVICE_THREADS: u32 = 2;
        const NUM_EXT_PRODUCERS: u32 = 2;
        const TOTAL_EVENTS: usize = ((NUM_SERVICE_THREADS + NUM_EXT_PRODUCERS) * PER_PRODUCER) as usize;

        let shm_path = dir.join(KOSM_INPUT_SHM_FILE);
        let consumer_shm = Arc::clone(&svc.shm);

        // Consumer simulates the guest draining `kosm-input.shm` continuously.
        let consumer = thread::spawn(move || {
            let hdr = consumer_shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
            let mask = u64::from(KOSM_INPUT_SLICE_CAPACITY - 1);
            let mut tail = 0u64;
            let mut next_seq = [1u32; (NUM_SERVICE_THREADS + NUM_EXT_PRODUCERS) as usize];
            let mut total = 0usize;
            let deadline = Instant::now() + Duration::from_secs(10);

            while total < TOTAL_EVENTS && Instant::now() < deadline {
                let head = hdr.head.load(Ordering::Acquire);
                let avail = head.wrapping_sub(tail);
                assert!(
                    avail <= u64::from(KOSM_INPUT_SLICE_CAPACITY),
                    "ring corruption detected: head={head} tail={tail} avail={avail}"
                );
                if avail == 0 {
                    hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);
                    fence(Ordering::SeqCst);
                    if hdr.head.load(Ordering::Acquire) == tail {
                        thread::yield_now();
                    }
                    continue;
                }
                for _ in 0..avail {
                    let ev = read_slot(&consumer_shm, (tail & mask) as usize);
                    tail = tail.wrapping_add(1);
                    let prod_id = ev.code as usize;
                    assert!(prod_id < next_seq.len(), "corrupt producer id in slot: {ev:?}");
                    assert_eq!(ev.kind, 1, "corrupt event kind: {ev:?}");
                    assert_eq!(
                        ev.value as u32, next_seq[prod_id],
                        "out-of-order or torn event for producer {prod_id}: {ev:?}"
                    );
                    assert_eq!(ev.pad, (next_seq[prod_id] & 0xffff) as u16, "torn pad field: {ev:?}");
                    next_seq[prod_id] += 1;
                    total += 1;
                }
                hdr.tail.store(tail, Ordering::Release);
            }
            (total, next_seq)
        });

        let mut handles = Vec::new();

        // 2 threads pushing through `InputService::push_batch` (sharing `svc.shm` fd).
        for prod_id in 0..NUM_SERVICE_THREADS {
            let s = Arc::clone(&svc);
            handles.push(thread::spawn(move || {
                let mut i = 1u32;
                while i <= PER_PRODUCER {
                    let batch_len = (PER_PRODUCER - i + 1).min(4) as usize;
                    let batch: Vec<KosmInputEvent> = (0..batch_len)
                        .map(|k| {
                            let n = i + k as u32;
                            KosmInputEvent {
                                kind: 1,
                                flags: 0,
                                pad: (n & 0xffff) as u16,
                                code: prod_id,
                                value: n as i32,
                                seq_or_ts: n,
                            }
                        })
                        .collect();
                    let pushed = s.push_batch(&batch).unwrap();
                    if pushed == 0 {
                        thread::yield_now();
                    } else {
                        i += pushed as u32;
                    }
                }
            }));
        }

        // 2 independent producers opening `kosm-input.shm` separately (like `guesthouse-screen`)
        // and acquiring `flock(LOCK_EX)` around each batch append.
        for ext_idx in 0..NUM_EXT_PRODUCERS {
            let prod_id = NUM_SERVICE_THREADS + ext_idx;
            let path = shm_path.clone();
            handles.push(thread::spawn(move || {
                let cp = c_path(&path).unwrap();
                // SAFETY: valid NUL-terminated path to existing SHM file.
                let raw_fd = unsafe { libc::open(cp.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
                assert!(raw_fd >= 0);
                // SAFETY: `raw_fd` was returned by `open`.
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                let map_len = KOSM_BUS_BAR4_INPUT_SIZE as usize;
                // SAFETY: mapping existing 64 KiB SHM file.
                let base = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        map_len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        fd.as_raw_fd(),
                        0,
                    )
                };
                assert_ne!(base, libc::MAP_FAILED);
                let mask = u64::from(KOSM_INPUT_SLICE_CAPACITY - 1);

                let mut i = 1u32;
                while i <= PER_PRODUCER {
                    let batch_len = (PER_PRODUCER - i + 1).min(4);
                    let pushed = {
                        let _guard = FlockGuard::lock_exclusive(fd.as_raw_fd()).unwrap();
                        // SAFETY: `base` is page-aligned and valid for 64 KiB.
                        let hdr = unsafe { &*(base.cast::<KosmRingHdr>()) };
                        let head = hdr.head.load(Ordering::Acquire);
                        let tail = hdr.tail.load(Ordering::Acquire);
                        let used = head.wrapping_sub(tail);
                        let free = (u64::from(KOSM_INPUT_SLICE_CAPACITY) - used) as u32;
                        let n_write = batch_len.min(free);
                        for k in 0..n_write {
                            let n = i + k;
                            let ev = KosmInputEvent {
                                kind: 1,
                                flags: 0,
                                pad: (n & 0xffff) as u16,
                                code: prod_id,
                                value: n as i32,
                                seq_or_ts: n,
                            };
                            let slot = (head.wrapping_add(u64::from(k)) & mask) as usize;
                            let off = KOSM_INPUT_SLICE_DESC_OFFSET as usize
                                + slot * (KOSM_INPUT_SLICE_ENTRY_SIZE as usize);
                            let bytes = encode_input_event(ev);
                            // SAFETY: slot is owned under `flock` and within mapped 64 KiB.
                            unsafe { shm_write_bytes(base.cast::<u8>().add(off), &bytes) };
                        }
                        if n_write > 0 {
                            hdr.head.store(head.wrapping_add(u64::from(n_write)), Ordering::Release);
                        }
                        n_write
                    };
                    if pushed == 0 {
                        thread::yield_now();
                    } else {
                        i += pushed;
                    }
                }

                // SAFETY: `base` came from `mmap` with `map_len`.
                unsafe { libc::munmap(base, map_len) };
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        let (total, next_seq) = consumer.join().unwrap();
        assert_eq!(total, TOTAL_EVENTS);
        for (prod_id, &seq) in next_seq.iter().enumerate() {
            assert_eq!(seq, PER_PRODUCER + 1, "producer {prod_id} missed events");
        }
        assert!(msix_count.load(Ordering::Relaxed) > 0);

        drop(svc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_flock_returns_would_block_without_wedging_push_or_reset() {
        let dir = make_temp_dir("flock_nb");
        let svc = InputService::start(&dir, Arc::new(HostCallbacks::default())).unwrap();
        let hdr = svc.shm.ring_hdr_at(KOSM_INPUT_SLICE_HDR_OFFSET as usize);
        hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);

        // Open kosm-input.shm via an independent open file description and hold LOCK_EX.
        let shm_path = dir.join(KOSM_INPUT_SHM_FILE);
        let cp = c_path(&shm_path).unwrap();
        // SAFETY: valid NUL-terminated path to existing kosm-input.shm.
        let raw_fd = unsafe { libc::open(cp.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        assert!(raw_fd >= 0);
        // SAFETY: `raw_fd` was returned by `open`.
        let ext_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        // SAFETY: `ext_fd` is a valid open descriptor on `kosm-input.shm`.
        assert_eq!(unsafe { libc::flock(ext_fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

        let ev = KosmInputEvent { kind: 1, flags: 1, pad: 0, code: 30, value: 1, seq_or_ts: 0 };
        let t0 = Instant::now();
        let err = svc.push_batch(&[ev]).expect_err("push_batch must fail when flock is held");
        let elapsed_push = t0.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(
            elapsed_push < Duration::from_millis(50),
            "push_batch wedged for {elapsed_push:?} while flock held"
        );
        assert_eq!(hdr.head.load(Ordering::Acquire), 0);

        // reset() must also finish within bounded deadline and still advance epoch / clear armed state.
        let epoch_before = hdr.epoch.load(Ordering::Acquire);
        let t1 = Instant::now();
        svc.reset();
        let elapsed_reset = t1.elapsed();
        assert!(
            elapsed_reset < Duration::from_millis(50),
            "reset wedged for {elapsed_reset:?} while flock held"
        );
        assert!(!svc.guest_ready());
        assert_eq!(hdr.epoch.load(Ordering::Acquire), epoch_before + 1);

        // Releasing the external lock allows push_batch to succeed immediately.
        drop(ext_fd);
        assert_eq!(svc.push_batch(&[ev]).unwrap(), 1);
        assert_eq!(hdr.head.load(Ordering::Acquire), 1);

        drop(svc);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
