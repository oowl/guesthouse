// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native Rust `pvg-fwd` PCIe graphics & Kosmodrom transport device (`00:10.0`) speaking the
//! exact 32-byte wire protocol of `guesthouse-pvg-host`, `pvg.ko`, and `kosmfb.rom`.

mod kosm;
mod proto;
mod transport;

use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use proto::*;
use transport::{
    PvgFwdShared, ReplyState, create_rx_poller, pvg_fwd_reader_loop, recv_msg_exact, send_msg_raw,
};

use crate::layout::INTID_PCIE_INTA;
use crate::mem::GuestMemory;
use crate::os::{create_nonblocking_pipe, disable_sigpipe, verify_peer_euid, wake_raw_fd};
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PciBdf, PciDevice};
use crate::pci::msi::{MSI_CAP_SIZE, MsiState};
use crate::traits::{IrqSink, Stage2Mapper};

/// Default bounded timeout for synchronous `pvg-fwd` helper RPCs and socket writes.
pub const PVG_FWD_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// PCI Class `0x038000` (`PCI_CLASS_DISPLAY_OTHER`).
const PCI_CLASS_DISPLAY_OTHER: u32 = 0x03_80_00;
const PCI_STATUS_CAP_LIST: u16 = 1 << 4;
const MSI_CAP_OFFSET: u16 = 0x40;

const PVG_FWD_MOST_BAR_BYTES: u64 = 16 * 1024 * 1024;
const PVG_FWD_KOSM_REGS: usize = 0x48 / 8;
const PVG_FWD_KOSM_MAGIC: u32 = 0x3152_4b4b; // "KKR1" (kosm_device_page.magic)
const PVG_FWD_KOSM_HELPER_STATE_OFF: u64 = 12;
const PVG_FWD_KOSM_HELPER_GONE: u32 = 2;
const PVG_FWD_KOSM_SLEEPING_OFF: u64 = 128; // kosm_device_page.helper_sleeping

struct PvgFwdRegs {
    kosm_reg: [u64; PVG_FWD_KOSM_REGS],
    kosm_status: u32,
    fb_mode: u32,
    fb_on: u32,
    fb_select: u32,
    fb_page: u32,
    fb_length: u32,
    fb_depth: u32,
    fb_shown: bool,
    hostmem_gpa: u64,
    mapped_bar2_ipa: Option<u64>,
}

/// Native Rust `pvg-fwd` PCIe device (`00:10.0`) bridging guest Kosmodrom / PVG registers,
/// BAR 2 shared hostmem, early UEFI GOP framebuffer, and `kosmfb.rom` to `guesthouse-pvg-host`.
pub struct PvgFwdPci {
    bdf: PciBdf,
    kosm_only: bool,
    header: [u8; 64],
    bars: Vec<BarDef>,
    rom: Vec<u8>,
    rom_size: u32,
    tx: Mutex<UnixStream>,
    rpc_lock: Mutex<()>,
    doorbell_write: Option<OwnedFd>,
    hostmem: Option<GuestMemory>,
    hostmem_size: u64,
    stage2: Arc<dyn Stage2Mapper>,
    clock_offset: ClockOffsetFn,
    regs: Mutex<PvgFwdRegs>,
    shared: Arc<PvgFwdShared>,
    rpc_timeout: Duration,
    rx_wake_write: OwnedFd,
    reader: Mutex<Option<JoinHandle<()>>>,
    defer_socket_close: AtomicBool,
}

impl PvgFwdPci {
    /// Connect to `guesthouse-pvg-host` at `config.socket_path` (with short retry/backoff while
    /// the helper starts up), verify peer UID, and complete the initial
    /// `HELLO` / `RANGE` / `READY` / `DOORBELL` / `HOSTMEM` / `CLOCK` handshake.
    pub fn connect(
        config: PvgFwdConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
        clock_offset: ClockOffsetFn,
    ) -> io::Result<Self> {
        let start = Instant::now();
        let stream = loop {
            match UnixStream::connect(&config.socket_path) {
                Ok(s) => break s,
                Err(err)
                    if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
                        && start.elapsed() < config.connect_timeout =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => return Err(err),
            }
        };
        // Authenticate peer UID strictly BEFORE sending Guest RAM / hostmem FDs over SCM_RIGHTS.
        verify_peer_euid(stream.as_raw_fd())?;
        Self::from_stream_with_rpc_timeout(
            stream,
            config,
            mem,
            irq_sink,
            stage2,
            clock_offset,
            PVG_FWD_RPC_TIMEOUT,
        )
    }

    /// Perform the `pvg-fwd` protocol handshake over an already-connected [`UnixStream`]
    /// (also used by unit tests with `UnixStream::pair()`).
    pub fn from_stream(
        stream: UnixStream,
        config: PvgFwdConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
        clock_offset: ClockOffsetFn,
    ) -> io::Result<Self> {
        Self::from_stream_with_rpc_timeout(
            stream,
            config,
            mem,
            irq_sink,
            stage2,
            clock_offset,
            PVG_FWD_RPC_TIMEOUT,
        )
    }

    /// Perform the `pvg-fwd` protocol handshake over an already-connected [`UnixStream`] using
    /// an explicit bounded timeout for handshake I/O, socket writes, and synchronous RPCs.
    pub fn from_stream_with_rpc_timeout(
        mut stream: UnixStream,
        config: PvgFwdConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
        clock_offset: ClockOffsetFn,
        rpc_timeout: Duration,
    ) -> io::Result<Self> {
        let mut hostmem_size = config.hostmem_size;
        if hostmem_size != 0 {
            if !config.kosm_only {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "pvg-fwd: hostmem_size requires kosm_only",
                ));
            }
            if !hostmem_size.is_power_of_two()
                || !(PVG_FWD_HOSTMEM_MIN..=PVG_FWD_HOSTMEM_MAX).contains(&hostmem_size)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "pvg-fwd: hostmem_size 0x{hostmem_size:x} must be a power of 2 in 256 MiB..=16 GiB"
                    ),
                ));
            }
        }

        let rom = match (&config.rom_bytes, &config.rom_path) {
            (Some(bytes), _) => bytes.clone(),
            (None, Some(path)) => std::fs::read(path)?,
            (None, None) => Vec::new(),
        };
        let rom_size = if rom.is_empty() {
            0
        } else {
            let rounded = rom.len().max(4096).next_power_of_two();
            u32::try_from(rounded)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pvg-fwd: Option ROM too large"))?
        };

        disable_sigpipe(stream.as_raw_fd());
        stream.set_write_timeout(Some(rpc_timeout))?;
        stream.set_read_timeout(Some(rpc_timeout))?;

        // 1. HELLO (protocol 1, 1 guest RAM range).
        send_msg_raw(
            &stream,
            PvgFwdMessage { kind: PVG_FWD_HELLO, arg: PVG_FWD_PROTOCOL, a: 1, b: 0, c: 0 },
            None,
        )?;

        // 2. RANGE (Guest RAM GPA, size, file offset 0 + SCM_RIGHTS fd).
        send_msg_raw(
            &stream,
            PvgFwdMessage { kind: PVG_FWD_RANGE, arg: 0, a: mem.base_ipa(), b: mem.size() as u64, c: 0 },
            Some(mem.fd()),
        )?;

        // 3. Receive READY from `guesthouse-pvg-host`.
        let ready = recv_msg_exact(&mut stream)?;
        if ready.kind != PVG_FWD_READY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pvg-fwd: expected READY (0x82), got 0x{:x}", ready.kind),
            ));
        }

        let mut fb_mode = 0u32;
        if (ready.c & PVG_FWD_KOSM_ONLY_BIT) != 0 {
            if !config.kosm_only || (ready.c & PVG_FWD_KOSM_READY_BIT) == 0 || ready.b != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pvg-fwd: graphics process offers Kosmodrom alone, incompatible with device config",
                ));
            }
            let width = (ready.a & 0xffff_ffff) as u32;
            let height = (ready.a >> 32) as u32;
            if width > 0 && height > 0 && width <= 16384 && height <= 16384 {
                fb_mode = (height << 16) | width;
            }
        } else {
            if config.kosm_only {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pvg-fwd: kosm_only=true, but graphics process was not started with --kosm-only",
                ));
            }
            if !ready.a.is_power_of_two()
                || ready.a < 4096
                || ready.a > PVG_FWD_MOST_BAR_BYTES
                || !ready.b.is_power_of_two()
                || ready.b < 4096
                || ready.b > PVG_FWD_MOST_BAR_BYTES
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("pvg-fwd: invalid READY BAR sizes (0x{:x}, 0x{:x})", ready.a, ready.b),
                ));
            }
        }

        // Gate BAR 2 hostmem against READY flag and host HVF IPA width (patch 0029).
        if hostmem_size != 0 {
            if (ready.c & PVG_FWD_KOSM_HOSTMEM_BIT) == 0 {
                eprintln!("pvg-fwd: disabling hostmem_size (graphics process does not support hostmem)");
                hostmem_size = 0;
            } else if config.max_ipa_bits < 40 {
                eprintln!(
                    "pvg-fwd: disabling hostmem_size (host HVF max IPA size {} < 40 bits)",
                    config.max_ipa_bits
                );
                hostmem_size = 0;
            }
        }

        let mut bars = Vec::with_capacity(3);
        if !config.kosm_only {
            bars.push(BarDef { index: PVG_FWD_BAR_DEVICE, size: ready.a, kind: BarKind::Mem32 });
            bars.push(BarDef { index: PVG_FWD_BAR_MAPPER, size: ready.b, kind: BarKind::Mem32 });
        }

        let mut kosm = false;
        let mut kosm_status = 0u32;
        let mut vectors = PVG_FWD_VECTORS;
        let mut doorbell_write = None;
        let mut hostmem = None;

        if (ready.c & PVG_FWD_KOSM_READY_BIT) != 0 {
            // 4. Send DOORBELL pipe read end to `guesthouse-pvg-host`.
            let (db_read, db_write) = create_nonblocking_pipe()?;
            send_msg_raw(
                &stream,
                PvgFwdMessage { kind: PVG_FWD_DOORBELL, ..Default::default() },
                Some(std::os::fd::AsFd::as_fd(&db_read)),
            )?;
            drop(db_read);
            doorbell_write = Some(db_write);

            // 5. Optionally allocate BAR 2 shared hostmem and send HOSTMEM fd.
            if hostmem_size != 0 {
                let hm_size = usize::try_from(hostmem_size).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "pvg-fwd: hostmem_size overflows usize")
                })?;
                let hm = GuestMemory::new_shm(0, hm_size)?;
                send_msg_raw(
                    &stream,
                    PvgFwdMessage { kind: PVG_FWD_HOSTMEM, a: hostmem_size, ..Default::default() },
                    Some(hm.fd()),
                )?;
                bars.push(BarDef {
                    index: PVG_FWD_BAR_HOSTMEM,
                    size: hostmem_size,
                    kind: BarKind::Mem64 { prefetchable: true },
                });
                hostmem = Some(hm);
            }

            // 6. Send initial CLOCK offset at startup.
            let initial_clock = clock_offset();
            send_msg_raw(
                &stream,
                PvgFwdMessage { kind: PVG_FWD_CLOCK, a: initial_clock, ..Default::default() },
                None,
            )?;

            bars.push(BarDef {
                index: PVG_FWD_BAR_KOSM,
                size: PVG_FWD_KOSM_BAR_SIZE,
                kind: BarKind::Mem64 { prefetchable: false },
            });
            kosm = true;
            kosm_status = PVG_FWD_KOSM_STATUS_READY;
            vectors = PVG_FWD_KOSM_VECTORS;
        }

        // Standard PCI Type 0 header.
        let (vendor_id, device_id) = if config.kosm_only {
            (PVG_FWD_KOSM_VENDOR_ID, PVG_FWD_KOSM_DEVICE_ID)
        } else {
            (PVG_FWD_VENDOR_ID, PVG_FWD_DEVICE_ID)
        };
        let intx_intid = INTID_PCIE_INTA + (u32::from(config.bdf.dev) % 4);
        let mut header = [0u8; 64];
        header[0x00..0x02].copy_from_slice(&vendor_id.to_le_bytes());
        header[0x02..0x04].copy_from_slice(&device_id.to_le_bytes());
        header[0x06..0x08].copy_from_slice(&PCI_STATUS_CAP_LIST.to_le_bytes());
        header[0x08] = 0x00; // rev
        header[0x09] = (PCI_CLASS_DISPLAY_OTHER & 0xff) as u8;
        header[0x0a] = ((PCI_CLASS_DISPLAY_OTHER >> 8) & 0xff) as u8;
        header[0x0b] = ((PCI_CLASS_DISPLAY_OTHER >> 16) & 0xff) as u8;
        header[0x0e] = 0x00; // header type 0 (PciBus sets bit 7 when 00:10.1 is attached)
        header[0x34] = MSI_CAP_OFFSET as u8;
        header[0x3c] = intx_intid as u8;
        header[0x3d] = 0x01; // INTA#

        let msi = Arc::new(MsiState::new(vectors).with_devid(config.bdf.requester_id()));
        let shared = Arc::new(PvgFwdShared {
            kosm,
            intx_intid,
            intx_disabled: AtomicBool::new(false),
            lost_started: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            kosm_set: AtomicBool::new(false),
            devpage_gpa: AtomicU64::new(0),
            msi,
            irq_sink,
            mem,
            reply_lock: Mutex::new(ReplyState { have_reply: false, reply: 0, gone: false }),
            reply_cv: Condvar::new(),
        });

        let rx_stream = stream.try_clone()?;
        let (rx_wake_read, rx_wake_write) = create_nonblocking_pipe()?;
        let rx_poller = create_rx_poller(rx_stream.as_raw_fd(), rx_wake_read.as_raw_fd())?;
        let rx_shared = Arc::clone(&shared);
        let reader = thread::Builder::new()
            .name("pvg-fwd-rx".to_string())
            .spawn(move || pvg_fwd_reader_loop(rx_poller, rx_stream, rx_wake_read, &rx_shared))?;

        Ok(Self {
            bdf: config.bdf,
            kosm_only: config.kosm_only,
            header,
            bars,
            rom,
            rom_size,
            tx: Mutex::new(stream),
            rpc_lock: Mutex::new(()),
            doorbell_write,
            hostmem,
            hostmem_size,
            stage2,
            clock_offset,
            regs: Mutex::new(PvgFwdRegs {
                kosm_reg: [0; PVG_FWD_KOSM_REGS],
                kosm_status,
                fb_mode,
                fb_on: 0,
                fb_select: 0,
                fb_page: 0,
                fb_length: 0,
                fb_depth: 0,
                fb_shown: false,
                hostmem_gpa: 0,
                mapped_bar2_ipa: None,
            }),
            shared,
            rpc_timeout,
            rx_wake_write,
            reader: Mutex::new(Some(reader)),
            defer_socket_close: AtomicBool::new(false),
        })
    }

    /// Notify `pvg-fwd` of VM pause/resume transitions (`0033-pvg-fwd-clock-resume.patch`).
    ///
    /// When resuming a configured Kosmodrom device, resends `PVG_FWD_CLOCK` with the updated
    /// `vtimer_offset` so helper GPU timestamp calibration stays locked to guest virtual time.
    pub fn vm_state_change(&self, running: bool) {
        if !running || !self.shared.kosm || self.shared.gone.load(Ordering::Acquire) {
            return;
        }
        if self.shared.kosm_set.load(Ordering::Acquire) {
            self.send_clock();
        }
    }

    /// Whether the peer `guesthouse-pvg-host` connection has closed.
    pub fn is_gone(&self) -> bool {
        self.shared.gone.load(Ordering::Acquire)
    }

    /// Active BAR 2 hostmem aperture size in bytes (`0` if disabled).
    pub const fn hostmem_size(&self) -> u64 {
        self.hostmem_size
    }

    /// Whether Kosmodrom transport (BAR 4 + doorbell + 4 MSI vectors) is active.
    pub fn has_kosm(&self) -> bool {
        self.shared.kosm
    }

    /// Lock-free Kosmodrom BAR 4 Page 0 doorbell kick.
    ///
    /// `guesthouse-pvg-host` drains all available ring entries upon wake and uses Dekker
    /// synchronization on `kosm_device_page.helper_sleeping` (offset +128): it writes `1`,
    /// executes a `SeqCst` fence, re-checks every ring head, and only then blocks in `poll()`.
    /// Once the device page is live (`magic == KOSM_MAGIC`), if `helper_sleeping == 0` we skip
    /// the redundant pipe `libc::write` syscall with zero risk of lost wakeups (`PERF-06`).
    #[inline]
    fn ring_kosm_doorbell(&self) {
        let Some(ref db) = self.doorbell_write else {
            return;
        };
        if self.shared.kosm_set.load(Ordering::Acquire) {
            let page = self.shared.devpage_gpa.load(Ordering::Acquire);
            if page != 0 {
                fence(Ordering::SeqCst);
                if self.shared.mem.read_u32_le(page) == Some(PVG_FWD_KOSM_MAGIC)
                    && self.shared.mem.read_u32_le(page.wrapping_add(PVG_FWD_KOSM_SLEEPING_OFF)) == Some(0)
                {
                    return;
                }
            }
        }
        wake_raw_fd(db.as_raw_fd());
    }

    fn send_async(&self, msg: PvgFwdMessage) -> bool {
        if self.shared.gone.load(Ordering::Acquire) {
            return false;
        }
        let res = {
            let guard = self.tx.lock().unwrap();
            send_msg_raw(&guard, msg, None)
        };
        if res.is_err() {
            self.shared.mark_lost();
            return false;
        }
        true
    }

    fn call(&self, msg: PvgFwdMessage) -> u64 {
        let _rpc = self.rpc_lock.lock().unwrap();
        if self.shared.gone.load(Ordering::Acquire) || self.shared.shutting_down.load(Ordering::Acquire) {
            return 0;
        }
        {
            let mut rep = self.shared.reply_lock.lock().unwrap();
            if rep.gone {
                return 0;
            }
            rep.have_reply = false;
        }
        if !self.send_async(msg) {
            return 0;
        }
        let deadline = Instant::now() + self.rpc_timeout;
        let mut rep = self.shared.reply_lock.lock().unwrap();
        while !rep.have_reply && !rep.gone && !self.shared.shutting_down.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                drop(rep);
                self.shared.mark_lost();
                return 0;
            }
            let (next_rep, wait_res) =
                self.shared.reply_cv.wait_timeout(rep, deadline.saturating_duration_since(now)).unwrap();
            rep = next_rep;
            if wait_res.timed_out() && !rep.have_reply {
                drop(rep);
                self.shared.mark_lost();
                return 0;
            }
        }
        if rep.have_reply {
            let val = rep.reply;
            rep.have_reply = false;
            val
        } else {
            0
        }
    }

    fn send_clock(&self) -> bool {
        let offset = (self.clock_offset)();
        self.send_async(PvgFwdMessage { kind: PVG_FWD_CLOCK, a: offset, ..Default::default() })
    }

    fn send_hostmem_gpa(&self, gpa: u64) -> bool {
        if self.hostmem_size == 0 {
            return true;
        }
        self.send_async(PvgFwdMessage {
            kind: PVG_FWD_HOSTMEM_GPA,
            a: gpa,
            b: self.hostmem_size,
            c: 0,
            arg: 0,
        })
    }

    fn unmap_bar2_locked(&self, mapped: &mut Option<u64>) {
        if let (Some(old_ipa), Some(hm)) = (mapped.take(), &self.hostmem) {
            let _ = self.stage2.unmap(old_ipa, hm.size());
        }
    }

    /// Mark the device as entering VMM teardown so subsequent `reset()` skips blocking helper
    /// RPCs and any in-flight RPC waiter wakes immediately.
    pub fn begin_shutdown(&self) {
        self.shared.shutting_down.store(true, Ordering::Release);
        let _rep = self.shared.reply_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.reply_cv.notify_all();
    }

    /// Unmap BAR 2 hostmem while the HVF VM is still live and return a cloned handle to
    /// `host.sock` so `guesthouse-vmm` can keep the socket open until process exit (matching
    /// QEMU teardown so `guesthouse-pvg-host` does not exit before `guesthouse-vmm` finishes
    /// `hv_vm_destroy()`).
    pub fn defer_socket_close_for_exit(&self) -> Option<UnixStream> {
        self.begin_shutdown();
        self.defer_socket_close.store(true, Ordering::Release);
        if let Ok(mut regs) = self.regs.lock() {
            self.unmap_bar2_locked(&mut regs.mapped_bar2_ipa);
        }
        self.tx.lock().ok().and_then(|s| s.try_clone().ok())
    }
}

impl Drop for PvgFwdPci {
    fn drop(&mut self) {
        self.begin_shutdown();
        if let Ok(mut regs) = self.regs.lock() {
            self.unmap_bar2_locked(&mut regs.mapped_bar2_ipa);
        }
        // Always wake and join `pvg-fwd-rx` (even when `defer_socket_close` keeps `host.sock` open).
        wake_raw_fd(self.rx_wake_write.as_raw_fd());
        if !self.defer_socket_close.load(Ordering::Acquire)
            && let Ok(tx) = self.tx.lock()
        {
            let _ = tx.shutdown(Shutdown::Both);
        }
        self.shared.mark_lost();
        if let Ok(mut guard) = self.reader.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl PciDevice for PvgFwdPci {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        if offset < 64 {
            crate::pci::read_le_bytes(&self.header, usize::from(offset), size)
        } else if (MSI_CAP_OFFSET..MSI_CAP_OFFSET + MSI_CAP_SIZE).contains(&offset) {
            self.shared.msi.cap_read(offset - MSI_CAP_OFFSET, size, 0)
        } else {
            0
        }
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if (MSI_CAP_OFFSET..MSI_CAP_OFFSET + MSI_CAP_SIZE).contains(&offset) {
            self.shared.msi.cap_write(offset - MSI_CAP_OFFSET, size, val, self.shared.irq_sink.as_ref());
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if bar == PVG_FWD_BAR_KOSM && self.shared.kosm {
            if offset < PVG_FWD_KOSM_PAGE {
                0
            } else if offset < PVG_FWD_KOSM_BAR_SIZE {
                self.kosm_reg_read(offset - PVG_FWD_KOSM_PAGE, size)
            } else {
                0
            }
        } else if !self.kosm_only && (bar == PVG_FWD_BAR_DEVICE || bar == PVG_FWD_BAR_MAPPER) {
            let access = u32::from(bar) | ((size as u32) << 8);
            self.call(PvgFwdMessage { kind: PVG_FWD_READ, arg: access, a: offset, b: 0, c: 0 })
        } else {
            0
        }
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        if bar == PVG_FWD_BAR_KOSM && self.shared.kosm {
            if offset < PVG_FWD_KOSM_PAGE {
                // Page 0 doorbell: coalesced against `helper_sleeping` when devpage is live.
                self.ring_kosm_doorbell();
            } else if offset < PVG_FWD_KOSM_BAR_SIZE {
                self.kosm_reg_write(offset - PVG_FWD_KOSM_PAGE, size, val);
            }
        } else if !self.kosm_only && (bar == PVG_FWD_BAR_DEVICE || bar == PVG_FWD_BAR_MAPPER) {
            let access = u32::from(bar) | ((size as u32) << 8);
            let _ = self.call(PvgFwdMessage { kind: PVG_FWD_WRITE, arg: access, a: offset, b: val, c: 0 });
        }
    }

    fn on_bar_mapped(&self, bar: u8, ipa: u64) {
        if !self.kosm_only || bar != PVG_FWD_BAR_HOSTMEM {
            return;
        }
        let Some(ref hm) = self.hostmem else {
            return;
        };
        let changed = {
            let mut regs = self.regs.lock().unwrap();
            self.unmap_bar2_locked(&mut regs.mapped_bar2_ipa);
            if let Err(err) = self.stage2.map(hm.host_ptr(), ipa, hm.size(), true) {
                eprintln!("pvg-fwd: failed to map BAR 2 hostmem at 0x{ipa:x}: {err}");
                return;
            }
            regs.mapped_bar2_ipa = Some(ipa);
            let prev = regs.hostmem_gpa;
            regs.hostmem_gpa = ipa;
            prev != ipa
        };
        if changed {
            let _ = self.send_hostmem_gpa(ipa);
        }
    }

    fn on_bar_unmapped(&self, bar: u8, _old_ipa: u64) {
        if !self.kosm_only || bar != PVG_FWD_BAR_HOSTMEM || self.hostmem.is_none() {
            return;
        }
        let changed = {
            let mut regs = self.regs.lock().unwrap();
            self.unmap_bar2_locked(&mut regs.mapped_bar2_ipa);
            let prev = regs.hostmem_gpa;
            regs.hostmem_gpa = 0;
            prev != 0
        };
        if changed {
            let _ = self.send_hostmem_gpa(0);
        }
    }

    fn on_command_changed(&self, command: u16) {
        self.shared.intx_disabled.store((command & PCI_COMMAND_INTX_DISABLE) != 0, Ordering::Release);
    }

    fn rom_size(&self) -> u32 {
        self.rom_size
    }

    fn rom_read(&self, offset: u64, size: usize) -> u64 {
        crate::pci::read_le_bytes(&self.rom, offset as usize, size)
    }

    fn reset(&self) {
        if !self.shared.shutting_down.load(Ordering::Acquire) {
            let _ = self.call(PvgFwdMessage { kind: PVG_FWD_RESET, ..Default::default() });
        }
        if let Some(ref hm) = self.hostmem {
            let _ = hm.discard_range(0, hm.size());
        }
        {
            let mut regs = self.regs.lock().unwrap();
            regs.hostmem_gpa = 0;
            regs.kosm_reg = [0; PVG_FWD_KOSM_REGS];
            regs.kosm_status &= PVG_FWD_KOSM_STATUS_READY;
            regs.fb_on = 0;
            regs.fb_select = 0;
            regs.fb_page = 0;
            regs.fb_length = 0;
            regs.fb_depth = 0;
            regs.fb_shown = false;
        }
        self.shared.kosm_set.store(false, Ordering::Release);
        self.shared.devpage_gpa.store(0, Ordering::Release);
        self.shared.msi.reset();
    }
}

#[cfg(test)]
mod tests;
