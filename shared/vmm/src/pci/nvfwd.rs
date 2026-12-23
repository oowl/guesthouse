// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Thin out-of-process nvfwd PCIe proxy. The jailed worker handles guest
//! requests and GPU operations. Here we own only the PCI transport, shared
//! memory, bounded mapping requests and MSI delivery.

pub(crate) mod mapping;
mod slots;
pub(crate) mod worker;

use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use guesthouse_gpu_worker_proto::nvfwd::*;

use self::mapping::{HostmemBacking, Mapping, Overlay, OverlayError};
use self::slots::Bar;
use self::worker::{Frame, MAX_NESTED_MAP_OPS, REQUEST_TIMEOUT, Worker, malformed};
use crate::mem::GuestMemory;
use crate::os::{EventPoller, PollEvent, create_nonblocking_pipe};
use crate::pci::bus::{BarDef, BarKind, PciBdf, PciDevice};
use crate::pci::msi::{MSI_CAP_SIZE, MsiState};
use crate::traits::{IrqSink, Stage2Mapper};

const MSI_CAP_OFFSET: u16 = 0x40;
// linux/nvfwd-worker/src/proto.rs: NvfwdReq::decode reads ret after five u32s.
const RET_OFFSET: usize = 20;
// Window::reset releases each live mapping separately (7,168 by default).
const MAX_RESET_MAP_OPS: usize = 8192;

/// Configuration for [`NvfwdProxyPci`].
#[derive(Clone, Debug)]
pub struct NvfwdProxyConfig {
    pub bdf: PciBdf,
    pub socket_path: PathBuf,
    pub win_size: u64,
    pub connect_timeout: Duration,
    /// Budget for one kick or reset, capped at five seconds.
    pub request_timeout: Duration,
    /// Opt in only when the worker and VMM support cross-process UVM mappings.
    pub allow_uvm_mmap: bool,
}

impl NvfwdProxyConfig {
    pub fn new(bdf: PciBdf, socket_path: PathBuf) -> Self {
        Self {
            bdf,
            socket_path,
            win_size: NVFWD_DEFAULT_WIN_SIZE,
            connect_timeout: Duration::from_secs(5),
            request_timeout: REQUEST_TIMEOUT,
            allow_uvm_mmap: false,
        }
    }
}

struct WakeThread {
    stop: OwnedFd,
    handle: JoinHandle<()>,
}

impl WakeThread {
    fn spawn(event: Arc<File>, msi: Arc<MsiState>, sink: Arc<dyn IrqSink>) -> io::Result<Self> {
        let (reader, stop) = create_nonblocking_pipe()?;
        let poller = EventPoller::new()?;
        poller.register(reader.as_raw_fd(), 0, true, false)?;
        poller.register(event.as_raw_fd(), 1, true, false)?;
        let handle = thread::Builder::new().name("nvfwd-wake".into()).spawn(move || {
            let _reader = reader;
            let mut events = [PollEvent::default(); 2];
            loop {
                let n = match poller.wait(&mut events, None) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                    Ok(n) => n,
                };
                if events[..n].iter().any(|e| e.token == 0 || e.error_or_hup) {
                    break;
                }
                // One eventfd read drains the accumulated (non-semaphore) counter.
                match (&*event).read(&mut [0u8; 8]) {
                    Ok(8) => {
                        msi.raise(0, sink.as_ref());
                    }
                    Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                    _ => break,
                }
            }
        })?;
        Ok(Self { stop, handle })
    }

    fn join(self) {
        // Closing the only writer wakes epoll with HUP, even if a write would be interrupted.
        drop(self.stop);
        let _ = self.handle.join();
    }
}

struct Bars {
    wake_bits: Mutex<Bar>,
    slots: Mutex<Bar>,
    map_lock: Mutex<Bar>,
    allow_uvm_mmap: bool,
}

impl Bars {
    fn bar(&self, bar: u8) -> Option<MutexGuard<'_, Bar>> {
        let bar = match bar {
            NVFWD_BAR_WAKE => &self.wake_bits,
            NVFWD_BAR_SLOTS => &self.slots,
            NVFWD_BAR_WINDOW => &self.map_lock,
            _ => return None,
        };
        Some(bar.lock().unwrap())
    }

    fn map_request(&self, frame: Frame) -> Result<[u8; 4], OverlayError> {
        let mut window = self.map_lock.lock().unwrap();
        match self.apply(&mut window, frame) {
            Err(OverlayError::Fatal) => {
                window.reset();
                Err(OverlayError::Fatal)
            }
            result => Ok(worker::status(result.map_err(Into::into))),
        }
    }

    fn apply(&self, window: &mut Bar, frame: Frame) -> Result<(), OverlayError> {
        match frame.opcode {
            PROXY_OP_WINDOW_MAP => {
                let r = NvfwdWindowMapReq::decode(&frame.payload)?;
                window.check_window(r.offset, r.len)?;
                window.backing.overlay(
                    r.offset,
                    r.len,
                    r.prot,
                    Overlay::NvfwdWindow { pgoff: r.pgoff },
                    frame.one_fd()?,
                )
            }
            PROXY_OP_WINDOW_RESTORE => {
                let r = NvfwdWindowRestoreReq::decode(&frame.expect(PROXY_OP_WINDOW_RESTORE)?)?;
                window.check_window(r.offset, r.len)?;
                window.backing.restore(r.offset, r.len)
            }
            PROXY_OP_UVM_MAP | PROXY_OP_UVM_UNMAP if !self.allow_uvm_mmap => {
                Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP).into())
            }
            PROXY_OP_UVM_MAP => {
                let r = NvfwdUvmMapReq::decode(&frame.payload)?;
                Ok(window.map_uvm(r, frame.one_fd()?)?)
            }
            PROXY_OP_UVM_UNMAP => {
                let r = NvfwdUvmMapReq::decode(&frame.expect(PROXY_OP_UVM_UNMAP)?)?;
                Ok(window.unmap_uvm(r)?)
            }
            _ => Err(malformed().into()),
        }
    }

    fn teardown(&self) -> io::Result<()> {
        self.wake_bits.lock().unwrap().reset();
        self.slots.lock().unwrap().reset();
        let mut window = self.map_lock.lock().unwrap();
        window.reset();
        let result = window.backing.restore(0, window.backing.size() as u64);
        if window.backing.is_poisoned() {
            // Retry even if reset initially failed to remove a live slot.
            window.reset();
        }
        result.map_err(Into::into)
    }
}

#[derive(Default, PartialEq, Eq)]
enum SlotWait {
    #[default]
    Idle,
    Pending(Instant),
    Done,
}

#[derive(Default)]
struct Completion {
    state: Mutex<SlotWait>,
    ready: Condvar,
}

/// Held by the reader, without any back-reference to the device or join handle.
struct Transport {
    worker: Worker,
    features: u32,
    msi: Arc<MsiState>,
    irq_sink: Arc<dyn IrqSink>,
    write_lock: Mutex<()>,
    bars: Bars,
    shared_slots: Arc<Mapping>,
    private_slots: Arc<Mapping>,
    kicks: [Completion; NVFWD_SLOTS as usize],
    reset: Completion,
    active: AtomicUsize,
    failed: AtomicBool,
    failure: Once,
    closing: AtomicBool,
}

impl Transport {
    fn send(&self, opcode: u16, bytes: &[u8]) -> io::Result<()> {
        let _writer = self.write_lock.lock().unwrap();
        if self.failed.load(Ordering::Acquire) {
            return Err(ErrorKind::NotConnected.into());
        }
        self.worker.send_control(opcode, bytes)
    }

    // The corresponding completion mutex serializes all VMM writes to ret.
    fn publish_error(&self, slot: usize, status: i32) {
        let base = slot * NVFWD_SLOT_SIZE;
        let offset = base + RET_OFFSET;
        let failed = self.failed.load(Ordering::Acquire);
        // SAFETY: slot was range checked, each slot is 2 MiB, and op and ret are
        // four-byte aligned. No Rust reference aliases these shared bytes.
        unsafe {
            // The guest treats a negative poll result as a request to retry.
            // Use the guest's current (possibly COW) opcode even on later kicks.
            let status = if failed
                && matches!(
                    u32::from_le(self.private_slots.ptr.add(base).cast::<u32>().read_volatile()),
                    NVFWD_OP_POLL | NVFWD_OP_POLL_ARM
                ) {
                i32::from(libc::POLLERR | libc::POLLHUP)
            } else {
                status
            };
            self.shared_slots.ptr.add(offset).cast::<i32>().write_volatile(status.to_le());
            if failed {
                self.private_slots.ptr.add(offset).cast::<i32>().write_volatile(status.to_le());
            }
        }
    }

    fn wake_pollers(&self) {
        if self.features & NVFWD_FEATURE_WAKE == 0 || self.closing.load(Ordering::Acquire) {
            return;
        }
        // Only the worker knows which files are armed. Wake every file id
        // once so the guest IRQ handler advances each open file's wake count.
        let wake = self.bars.wake_bits.lock().unwrap();
        const _: () = assert!(
            NVFWD_WAKE_FILES.is_multiple_of(64) && NVFWD_WAKE_FILES as u64 <= NVFWD_WAKE_BAR_SIZE * 8
        );
        for i in 0..NVFWD_WAKE_FILES as usize / 64 {
            // SAFETY: BAR 1 is page aligned and covers all the shared u64
            // words. The worker and guest also update each word atomically.
            let word = unsafe { AtomicU64::from_ptr(wake.backing.ptr().cast::<u64>().add(i)) };
            word.store(u64::MAX, Ordering::Release);
        }
        drop(wake);
        self.msi.raise(0, self.irq_sink.as_ref());
    }

    fn fail(&self, cause: Option<(usize, i32)>) {
        // A timeout and disconnect can race. All callers must observe publication
        // before returning to the guest, and the first specific errno wins.
        self.failure.call_once(|| {
            self.failed.store(true, Ordering::Release);
            self.worker.disconnect();
            // Socket shutdown cannot revoke a writable memfd already mapped
            // by the worker. Make the guest's ret writes private before any
            // waiter returns, including when a driver completes after timeout.
            if !self.closing.load(Ordering::Acquire) || self.active.load(Ordering::Acquire) != 0 {
                let mut slots = self.bars.slots.lock().unwrap();
                if let Err(err) = slots.isolate_slots(self.private_slots.clone()) {
                    eprintln!("guesthouse-vmm: failed to re-register isolated nvfwd slots: {err}");
                }
            }
            for (id, waiter) in self.kicks.iter().chain([&self.reset]).enumerate() {
                let mut state = waiter.state.lock().unwrap();
                if matches!(*state, SlotWait::Pending(_)) {
                    if id < self.kicks.len() {
                        let status = match cause {
                            Some((slot, errno)) if slot == id && errno < 0 => errno,
                            _ => -libc::EIO,
                        };
                        self.publish_error(id, status);
                    }
                    *state = SlotWait::Done;
                    waiter.ready.notify_all();
                }
            }
            self.wake_pollers();
        });
    }

    // Admission is serialized with RESET and MSI transitions, never with a
    // different vCPU waiting for its completion or with a nested mapping RPC.
    fn submit(&self, slot: Option<usize>, started: bool, deadline: Instant) -> bool {
        let waiter = slot.map_or(&self.reset, |i| &self.kicks[i]);
        let mut state = waiter.state.lock().unwrap();
        if !started || self.failed.load(Ordering::Acquire) || *state != SlotWait::Idle {
            // A second kick for a busy slot cannot be disambiguated on this
            // wire. Join any failure already in progress before publishing.
            if *state != SlotWait::Idle || self.failed.load(Ordering::Acquire) {
                drop(state);
                self.fail(None);
                state = waiter.state.lock().unwrap();
            }
            if let Some(id) = slot {
                self.publish_error(id, -libc::EIO);
            }
            drop(state);
            return false;
        }
        *state = SlotWait::Pending(deadline);
        self.active.fetch_add(1, Ordering::AcqRel);
        let sent = match slot {
            Some(id) => self.send(PROXY_OP_KICK, &(id as u32).to_le_bytes()),
            None => self.send(PROXY_OP_RESET, &[]),
        };
        drop(state);
        if sent.is_err() {
            self.fail(None);
        }
        true
    }

    fn wait(&self, waiter: &Completion) {
        let mut state = waiter.state.lock().unwrap();
        if let SlotWait::Pending(deadline) = *state {
            let remaining = deadline.saturating_duration_since(Instant::now());
            (state, _) = waiter
                .ready
                .wait_timeout_while(state, remaining, |state| matches!(state, SlotWait::Pending(_)))
                .unwrap();
            if matches!(*state, SlotWait::Pending(_)) {
                drop(state);
                self.fail(None);
                state = waiter.state.lock().unwrap();
            }
        }
        *state = SlotWait::Idle;
    }

    fn read_frames(&self) -> io::Result<()> {
        let mut maps_since_completion = 0;
        let mut reset_maps = 0;
        loop {
            let frame = self.worker.recv_next()?;
            if self.failed.load(Ordering::Acquire) {
                return Ok(());
            }
            let (slot, status) = match frame.opcode {
                PROXY_OP_KICK_DONE => {
                    let bytes = frame.expect(PROXY_OP_KICK_DONE)?;
                    if bytes.len() != 8 {
                        return Err(malformed());
                    }
                    let id = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
                    let status = i32::from_le_bytes(bytes[4..].try_into().unwrap());
                    (Some(id), status)
                }
                PROXY_OP_RESET_DONE => {
                    if !frame.expect(PROXY_OP_RESET_DONE)?.is_empty()
                        || self.active.load(Ordering::Acquire) != 1
                    {
                        return Err(malformed());
                    }
                    (None, 0)
                }
                PROXY_OP_WINDOW_MAP | PROXY_OP_WINDOW_RESTORE | PROXY_OP_UVM_MAP | PROXY_OP_UVM_UNMAP => {
                    // The worker joins outstanding kicks before RESET starts
                    // releasing mappings. Only cleanup gets the larger budget.
                    let reset_in_progress = matches!(*self.reset.state.lock().unwrap(), SlotWait::Pending(_));
                    let active = self.active.load(Ordering::Acquire);
                    if reset_in_progress && active == 1 {
                        if !matches!(frame.opcode, PROXY_OP_WINDOW_RESTORE | PROXY_OP_UVM_UNMAP)
                            || reset_maps >= MAX_RESET_MAP_OPS
                        {
                            return Err(malformed());
                        }
                        reset_maps += 1;
                    } else {
                        // MAP frames have no slot number. Bound work between any
                        // two completions, even if kicks continuously overlap.
                        if active == 0 || maps_since_completion >= MAX_NESTED_MAP_OPS {
                            return Err(malformed());
                        }
                        maps_since_completion += 1;
                    }
                    let reply = self.bars.map_request(frame)?;
                    self.send(PROXY_OP_MAP_REPLY, &reply)?;
                    continue;
                }
                _ => return Err(malformed()),
            };
            let waiter = match slot {
                Some(id) => self.kicks.get(id).ok_or_else(malformed)?,
                None => &self.reset,
            };
            let mut state = waiter.state.lock().unwrap();
            let SlotWait::Pending(deadline) = *state else {
                return Err(malformed());
            };
            // A late completion can beat the timed-out vCPU back to this lock.
            if Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            if self.failed.load(Ordering::Acquire) {
                return Ok(());
            }
            if status != 0 {
                drop(state);
                self.fail(slot.map(|id| (id, status)));
                return Ok(());
            }
            self.active.fetch_sub(1, Ordering::AcqRel);
            if slot.is_some() {
                maps_since_completion = 0;
            } else {
                reset_maps = 0;
            }
            *state = SlotWait::Done;
            waiter.ready.notify_one();
        }
    }
}

#[derive(Default)]
struct ProxyState {
    wake: Option<WakeThread>,
    reader: Option<JoinHandle<()>>,
}

/// PCIe endpoint backed by an out-of-process guesthouse-nvfwd-worker.
pub struct NvfwdProxyPci {
    cfg: NvfwdProxyConfig,
    header: [u8; 64],
    bars: [BarDef; 4],
    transport: Arc<Transport>,
    event: Arc<File>,
    // Serializes thread lifecycle, request submission, MSI transitions and reset.
    state: Mutex<ProxyState>,
}

impl NvfwdProxyPci {
    pub fn connect_deferred(
        cfg: NvfwdProxyConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Arc<Self>> {
        let stream = worker::connect(&cfg.socket_path, cfg.connect_timeout)?;
        Self::from_stream_deferred(stream, cfg, mem, irq_sink, stage2)
    }

    pub fn from_stream_deferred(
        stream: UnixStream,
        cfg: NvfwdProxyConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Arc<Self>> {
        let mut worker = Worker::new(stream, cfg.connect_timeout)?;
        let window = Bar::new(HostmemBacking::new_aperture(cfg.win_size)?, stage2.clone());
        let slots = Bar::new(HostmemBacking::new_shared_memfd(NVFWD_SLOTS_BAR_SIZE)?, stage2.clone());
        let wake_bits = Bar::new(HostmemBacking::new_shared_memfd(NVFWD_WAKE_BAR_SIZE)?, stage2);
        let private_slots = slots.backing.private_view()?;
        // SAFETY: eventfd returns an owned descriptor on success.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is the fresh eventfd above, with no other owner.
        let event = Arc::new(unsafe { File::from_raw_fd(raw) });
        let hello = NvfwdHello {
            magic: NVFWD_PROXY_MAGIC,
            version: NVFWD_PROXY_VERSION,
            win_size: cfg.win_size,
            ram_spans: worker::ram_spans(&mem),
        };
        let ready = NvfwdReady::decode(&worker.handshake(
            PROXY_OP_HELLO,
            &hello.encode(),
            &mem,
            &[slots.backing.fd().unwrap(), wake_bits.backing.fd().unwrap(), event.as_fd()],
            PROXY_OP_READY,
        )?)?;
        if ready.win_size != cfg.win_size {
            return Err(malformed());
        }

        let mut header = [0u8; 64];
        header[0x00..0x02].copy_from_slice(&NVFWD_PCI_VENDOR_ID.to_le_bytes());
        header[0x02..0x04].copy_from_slice(&NVFWD_PCI_DEVICE_ID.to_le_bytes());
        header[0x06] = 1 << 4; // capabilities list
        header[0x09..0x0c].copy_from_slice(&NVFWD_PCI_CLASS.to_le_bytes()[..3]);
        header[0x34] = MSI_CAP_OFFSET as u8;
        let prefetch = BarKind::Mem64 { prefetchable: true };
        let bars = [
            BarDef { index: NVFWD_BAR_MMIO, size: NVFWD_MMIO_BAR_SIZE, kind: BarKind::Mem32 },
            // The common bus currently only encodes the prefetch bit for Mem64.
            BarDef { index: NVFWD_BAR_WAKE, size: NVFWD_WAKE_BAR_SIZE, kind: BarKind::Mem32 },
            BarDef { index: NVFWD_BAR_SLOTS, size: NVFWD_SLOTS_BAR_SIZE, kind: prefetch },
            BarDef { index: NVFWD_BAR_WINDOW, size: cfg.win_size, kind: prefetch },
        ];
        let msi = Arc::new(MsiState::new(1).with_devid(cfg.bdf.requester_id()));
        let allow_uvm_mmap = cfg.allow_uvm_mmap;
        let transport = Arc::new(Transport {
            worker,
            features: ready.features,
            msi,
            irq_sink,
            shared_slots: slots.backing.mapping.clone(),
            private_slots,
            bars: Bars {
                wake_bits: Mutex::new(wake_bits),
                slots: Mutex::new(slots),
                map_lock: Mutex::new(window),
                allow_uvm_mmap,
            },
            write_lock: Mutex::new(()),
            kicks: std::array::from_fn(|_| Completion::default()),
            reset: Completion::default(),
            active: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
            failure: Once::new(),
            closing: AtomicBool::new(false),
        });
        Ok(Arc::new(Self { cfg, header, bars, transport, event, state: Mutex::default() }))
    }

    fn start_wake(&self, st: &mut ProxyState) -> io::Result<()> {
        if self.transport.closing.load(Ordering::Acquire) || self.transport.failed.load(Ordering::Acquire) {
            return Err(ErrorKind::NotConnected.into());
        }
        if st.wake.is_none() && self.transport.features & NVFWD_FEATURE_WAKE != 0 {
            st.wake = Some(WakeThread::spawn(
                self.event.clone(),
                self.transport.msi.clone(),
                self.transport.irq_sink.clone(),
            )?);
        }
        Ok(())
    }

    pub fn start_worker(self: &Arc<Self>) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        self.start_wake(&mut st)?;
        if st.reader.is_none() {
            let transport = self.transport.clone();
            st.reader = Some(thread::Builder::new().name("nvfwd-reader".into()).spawn(move || {
                if let Err(err) = transport.read_frames()
                    && !transport.failed.load(Ordering::Acquire)
                {
                    transport.fail(None);
                    eprintln!("guesthouse-vmm: nvfwd worker read failed: {err}");
                }
            })?);
        }
        Ok(())
    }

    fn teardown(&self, st: &mut ProxyState) {
        if let Some(wake) = st.wake.take() {
            wake.join();
        }
        if let Err(e) = self.transport.bars.teardown() {
            self.transport.fail(None);
            eprintln!("guesthouse-vmm: failed to restore nvfwd window: {e}");
        }
        self.transport.msi.reset();
    }

    fn deadline(&self) -> Instant {
        Instant::now() + self.cfg.request_timeout.min(REQUEST_TIMEOUT)
    }

    pub fn shutdown(&self) {
        if !self.transport.closing.swap(true, Ordering::AcqRel) {
            let _ = self.transport.send(PROXY_OP_SHUTDOWN, &[]);
            self.transport.fail(None);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(reader) = st.reader.take() {
                let _ = reader.join();
            }
            self.teardown(&mut st);
        }
    }
}

impl Drop for NvfwdProxyPci {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl PciDevice for NvfwdProxyPci {
    fn bdf(&self) -> PciBdf {
        self.cfg.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        if (MSI_CAP_OFFSET..MSI_CAP_OFFSET + MSI_CAP_SIZE).contains(&offset) {
            self.transport.msi.cap_read(offset - MSI_CAP_OFFSET, size, 0)
        } else {
            crate::pci::read_le_bytes(&self.header, usize::from(offset), size)
        }
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if !(MSI_CAP_OFFSET..MSI_CAP_OFFSET + MSI_CAP_SIZE).contains(&offset) {
            return;
        }
        let mut st = self.state.lock().unwrap();
        let msi = &self.transport.msi;
        let was = msi.is_enabled();
        msi.cap_write(offset - MSI_CAP_OFFSET, size, val, self.transport.irq_sink.as_ref());
        let enabled = msi.is_enabled();
        if was != enabled
            && !self.transport.failed.load(Ordering::Acquire)
            && !self.transport.closing.load(Ordering::Acquire)
        {
            // A PCI reset joins the old wake thread. Re-arm on the next MSI enable.
            if (enabled && st.reader.is_some() && self.start_wake(&mut st).is_err())
                || self.transport.send(PROXY_OP_MSI_STATE, &u32::from(enabled).to_le_bytes()).is_err()
            {
                self.transport.fail(None);
            }
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if bar != NVFWD_BAR_MMIO {
            return 0;
        }
        let mut regs = [0u8; 20];
        regs[..4].copy_from_slice(&NVFWD_MAGIC.to_le_bytes());
        regs[8..16].copy_from_slice(&self.cfg.win_size.to_le_bytes());
        regs[16..].copy_from_slice(&self.transport.features.to_le_bytes());
        crate::pci::read_le_bytes(&regs, offset as usize, size)
    }

    fn bar_write(&self, bar: u8, offset: u64, _size: usize, val: u64) {
        if bar == NVFWD_BAR_MMIO && offset == NVFWD_REG_KICK && val < u64::from(NVFWD_SLOTS) {
            let id = val as usize;
            let deadline = self.deadline();
            let submitted = {
                let st = self.state.lock().unwrap();
                self.transport.submit(
                    Some(id),
                    st.reader.is_some() && !self.transport.closing.load(Ordering::Acquire),
                    deadline,
                )
            };
            if submitted {
                self.transport.wait(&self.transport.kicks[id]);
            }
        }
    }

    fn on_bar_mapped(&self, bar: u8, ipa: u64) {
        if let Some(mut b) = self.transport.bars.bar(bar)
            && !self.transport.closing.load(Ordering::Acquire)
            && let Err(err) = b.map(ipa)
        {
            eprintln!("guesthouse-vmm: nvfwd BAR {bar} map at {ipa:#x} failed: {err}");
        }
    }

    fn on_bar_unmapped(&self, bar: u8, old_ipa: u64) {
        if let Some(mut b) = self.transport.bars.bar(bar) {
            b.unmap_at(old_ipa);
        }
    }

    fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        if !self.transport.closing.load(Ordering::Acquire) {
            let deadline = self.deadline();
            if self.transport.submit(None, st.reader.is_some(), deadline) {
                self.transport.wait(&self.transport.reset);
            }
            self.teardown(&mut st);
            let _ = (&*self.event).read(&mut [0; 8]);
        }
    }

    /// The worker frees all it had of the card before it answers a reset. Without that answer the
    /// card may still use guest memory.
    fn wait_quiet(&self, _timeout: Duration) -> Result<(), String> {
        if self.transport.failed.load(Ordering::Acquire) {
            return Err("the nvfwd worker did not confirm the reset".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
