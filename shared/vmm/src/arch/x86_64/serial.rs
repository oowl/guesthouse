// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! COM1 16550A. TX drains synchronously into a capped log and a nonblocking
//! console queue. Only the socket thread touches client sockets.

use super::layout::GSI_COM1;
use crate::devices::capped_log::CappedLog;
use crate::devices::pl011::{DEFAULT_CONSOLE_LOG_MAX_BYTES, MAX_CLIENT_TX_BUF, MAX_SERIAL_CLIENTS};
use crate::os::{EventPoller, PollEvent, WakePipe, disable_sigpipe, get_random_bytes, verify_peer_euid};
use crate::pio::PioDevice;
use crate::traits::IrqChip;
use std::collections::VecDeque;
use std::ffi::CString;
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind, LineWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const RX_CAP: usize = 64;
const DLAB: u8 = 0x80;
const LOOPBACK: u8 = 0x10;
const IIR_NONE: u8 = 1;
const IIR_TX: u8 = 2;
const IIR_RX: u8 = 4;
const IIR_LINE: u8 = 6;
const IIR_TIMEOUT: u8 = 12;
const IIR_MODEM: u8 = 0;

struct Uart {
    divisor: [u8; 2],
    ier: u8,
    fcr: u8,
    lcr: u8,
    mcr: u8,
    msr: u8,
    scratch: u8,
    rx: VecDeque<u8>,
    /// A socket client has more to say than `rx` had room for.
    rx_blocked: bool,
    overrun: bool,
    rx_deadline: Option<Instant>,
    rx_timeout: bool,
    stopping: bool,
    thr_irq: bool,
    asserted: bool,
    log: Option<LineWriter<CappedLog>>,
    socket: Option<Arc<SocketHub>>,
}

impl Uart {
    fn power_on_registers(&mut self) {
        self.divisor = [1, 0];
        self.ier = 0;
        self.fcr = 0;
        self.lcr = 0;
        self.mcr = 0;
        self.msr = 0xb0;
        self.scratch = 0;
        self.rx.clear();
        self.overrun = false;
        self.rx_deadline = None;
        self.rx_timeout = false;
        self.thr_irq = false;
    }

    fn receive(&mut self, data: &[u8]) {
        let n = data.len().min(RX_CAP - self.rx.len());
        self.rx.extend(&data[..n]);
        self.overrun |= n < data.len();
    }

    fn trigger(&self) -> usize {
        if self.fcr & 1 != 0 { [1, 4, 8, 14][usize::from(self.fcr >> 6)] } else { 1 }
    }

    fn timeout_period(&self) -> Duration {
        // Four characters at 115200 / divisor baud. Count half-bits to
        // represent the 1.5 stop bits used with five-bit characters.
        let data = 5 + u64::from(self.lcr & 3);
        let parity = u64::from(self.lcr & 8 != 0);
        let stop = if self.lcr & 4 == 0 {
            2
        } else if data == 5 {
            3
        } else {
            4
        };
        let half_bits = 2 * (1 + data + parity) + stop;
        let divisor = u64::from(u16::from_le_bytes(self.divisor)).max(1);
        Duration::from_nanos((half_bits * 2 * divisor * 1_000_000_000).div_ceil(115_200))
    }

    fn interrupt(&self) -> u8 {
        if self.ier & 4 != 0 && self.overrun {
            IIR_LINE
        } else if self.ier & 1 != 0 && self.rx.len() >= self.trigger() {
            IIR_RX
        } else if self.ier & 1 != 0 && self.rx_timeout {
            IIR_TIMEOUT
        } else if self.ier & 2 != 0 && self.thr_irq {
            IIR_TX
        } else if self.ier & 8 != 0 && self.msr & 15 != 0 {
            IIR_MODEM
        } else {
            IIR_NONE
        }
    }

    fn update_irq(&mut self, irq: &dyn IrqChip) {
        let level = self.interrupt() != IIR_NONE;
        if level != self.asserted && irq.set_irq_line(GSI_COM1, level).is_ok() {
            self.asserted = level;
        }
    }

    fn transmit(&mut self, byte: u8) {
        if self.mcr & LOOPBACK != 0 {
            self.receive(&[byte]);
            return;
        }
        if let Some(sink) = &mut self.log
            && sink.write_all(&[byte]).is_err()
        {
            self.log = None;
        }
        if let Some(hub) = &self.socket {
            hub.send(byte);
        }
    }

    fn modem_control(&mut self, value: u8) {
        self.mcr = value & 0x1f;
        let inputs = if self.mcr & LOOPBACK != 0 {
            // RTS -> CTS, DTR -> DSR, OUT1 -> RI, OUT2 -> DCD.
            ((value & 2) << 3) | ((value & 1) << 5) | ((value & 12) << 4)
        } else {
            0xb0 // Attached terminal with CTS, DSR and carrier
        };
        let changed = (inputs ^ self.msr) >> 4;
        let trailing_ri = (self.msr & !inputs & 0x40) >> 4;
        self.msr = inputs | (self.msr & 15) | (changed & 0x0b) | trailing_ri;
    }

    fn read(&mut self, reg: u16) -> u8 {
        match reg {
            0 | 1 if self.lcr & DLAB != 0 => self.divisor[usize::from(reg)],
            0 => self.rx.pop_front().unwrap_or(0),
            1 => self.ier,
            2 => {
                let reason = self.interrupt();
                if reason == IIR_TX {
                    self.thr_irq = false;
                }
                reason | if self.fcr & 1 != 0 { 0xc0 } else { 0 }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let overrun = std::mem::take(&mut self.overrun);
                0x60 | (u8::from(overrun) << 1) | u8::from(!self.rx.is_empty())
            }
            6 => {
                let msr = self.msr;
                self.msr &= 0xf0;
                msr
            }
            7 => self.scratch,
            _ => 0xff,
        }
    }

    fn write(&mut self, reg: u16, value: u8, irq: &dyn IrqChip) {
        match reg {
            0 | 1 if self.lcr & DLAB != 0 => self.divisor[usize::from(reg)] = value,
            0 => {
                self.thr_irq = false;
                self.update_irq(irq); // New low-to-high edge when the transmitter drains.
                self.transmit(value);
                self.thr_irq = true;
            }
            1 => {
                if (self.ier ^ value) & 2 != 0 {
                    self.thr_irq = value & 2 != 0;
                }
                self.ier = value & 15;
            }
            2 => {
                if (self.fcr ^ value) & 1 != 0 || value & 2 != 0 {
                    self.rx.clear();
                    self.overrun = false;
                }
                if value & 4 != 0 {
                    self.thr_irq = true;
                }
                self.fcr = value & 0xc9;
            }
            3 => self.lcr = value,
            4 => self.modem_control(value),
            7 => self.scratch = value,
            _ => {}
        }
    }
}

pub struct Com1Serial {
    irq: Arc<dyn IrqChip>,
    uart: Arc<Mutex<Uart>>,
    timer: Mutex<Option<JoinHandle<()>>>,
}

// Below the FIFO threshold an IRQ must arrive even when the guest is halted
// and no socket is attached. Park indefinitely whenever no timeout is armed.
fn rx_timer(uart: Arc<Mutex<Uart>>, irq: Arc<dyn IrqChip>) {
    loop {
        let mut st = uart.lock().unwrap();
        if st.stopping {
            return;
        }
        if let Some(deadline) = st.rx_deadline {
            let delay = deadline.saturating_duration_since(Instant::now());
            if !delay.is_zero() {
                drop(st);
                thread::park_timeout(delay);
                continue;
            }
            st.rx_deadline = None;
            st.rx_timeout = true;
            st.update_irq(&*irq);
        }
        drop(st);
        thread::park();
    }
}

impl Com1Serial {
    pub fn new(irq: Arc<dyn IrqChip>, console_log: Option<&Path>) -> io::Result<Self> {
        Self::new_with_cap(irq, console_log, DEFAULT_CONSOLE_LOG_MAX_BYTES)
    }

    pub fn new_with_cap(
        irq: Arc<dyn IrqChip>,
        console_log: Option<&Path>,
        max_log_bytes: u64,
    ) -> io::Result<Self> {
        let serial = Self::new_unstarted_with_cap(irq, console_log, max_log_bytes)?;
        serial.start_rx_timer()?;
        Ok(serial)
    }

    /// Create a COM1 UART opening `console_log` without spawning the `com1-rx` background
    /// thread yet (so single-threaded Linux confinement can be entered before spawning threads).
    pub fn new_unstarted(irq: Arc<dyn IrqChip>, console_log: Option<&Path>) -> io::Result<Self> {
        Self::new_unstarted_with_cap(irq, console_log, DEFAULT_CONSOLE_LOG_MAX_BYTES)
    }

    /// Like [`Self::new_unstarted`] with an explicit console-log byte cap.
    pub fn new_unstarted_with_cap(
        irq: Arc<dyn IrqChip>,
        console_log: Option<&Path>,
        max_log_bytes: u64,
    ) -> io::Result<Self> {
        let log = console_log.map(|path| CappedLog::start(path, max_log_bytes)).transpose()?;
        let uart = Arc::new(Mutex::new(Uart {
            divisor: [1, 0],
            ier: 0,
            fcr: 0,
            lcr: 0,
            mcr: 0,
            msr: 0xb0,
            scratch: 0,
            rx: VecDeque::with_capacity(RX_CAP),
            rx_blocked: false,
            overrun: false,
            rx_deadline: None,
            rx_timeout: false,
            stopping: false,
            thr_irq: false,
            asserted: false,
            log: log.map(LineWriter::new),
            socket: None,
        }));
        Ok(Self { irq, uart, timer: Mutex::new(None) })
    }

    /// Spawn the quiescent `com1-rx` FIFO timeout thread if it has not been started yet.
    pub fn start_rx_timer(&self) -> io::Result<()> {
        let mut slot = self.timer.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        let timer_uart = self.uart.clone();
        let timer_irq = self.irq.clone();
        let timer =
            thread::Builder::new().name("com1-rx".into()).spawn(move || rx_timer(timer_uart, timer_irq))?;
        *slot = Some(timer);
        Ok(())
    }

    /// How much a socket client may send. After an answer of 0 the socket's thread is woken once the
    /// guest has read half of the buffer.
    fn rx_room(&self) -> usize {
        let mut st = self.uart.lock().unwrap();
        let room = RX_CAP - st.rx.len();
        // Only the guest's read takes it back: with room again, another client may still wait for that.
        st.rx_blocked |= room == 0;
        room
    }

    fn update(&self, st: &mut Uart, old_len: usize) {
        if st.rx_blocked && st.rx.len() <= RX_CAP / 2 {
            st.rx_blocked = false;
            if let Some(hub) = &st.socket {
                hub.wake.wake();
            }
        }
        let old_deadline = st.rx_deadline;
        if st.ier & 1 == 0 || !(1..st.trigger()).contains(&st.rx.len()) {
            st.rx_deadline = None;
            st.rx_timeout = false;
        } else if st.rx.len() != old_len || (!st.rx_timeout && st.rx_deadline.is_none()) {
            st.rx_timeout = false;
            st.rx_deadline = Some(Instant::now() + st.timeout_period());
        }
        if old_deadline != st.rx_deadline
            && let Some(timer) = self.timer.lock().unwrap().as_ref()
        {
            timer.thread().unpark();
        }
        st.update_irq(&*self.irq);
    }

    pub fn inject_rx(&self, bytes: &[u8]) {
        let mut st = self.uart.lock().unwrap();
        if st.mcr & LOOPBACK == 0 {
            let old_len = st.rx.len();
            st.receive(bytes);
            self.update(&mut st, old_len);
        }
    }

    pub fn rx_pending(&self) -> usize {
        self.uart.lock().unwrap().rx.len()
    }

    pub fn flush(&self) {
        if let Some(log) = self.uart.lock().unwrap().log.as_mut() {
            let _ = log.flush();
        }
    }
}

impl Drop for Com1Serial {
    fn drop(&mut self) {
        self.uart.lock().unwrap().stopping = true;
        if let Some(timer) = self.timer.lock().unwrap().take() {
            timer.thread().unpark();
            let _ = timer.join();
        }
    }
}

impl PioDevice for Com1Serial {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        if size != 1 {
            return u32::MAX;
        }
        let mut st = self.uart.lock().unwrap();
        let old_len = st.rx.len();
        let byte = st.read(offset);
        self.update(&mut st, old_len);
        u32::from(byte)
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        if size != 1 {
            return;
        }
        let mut st = self.uart.lock().unwrap();
        let old_len = st.rx.len();
        st.write(offset, value as u8, &*self.irq);
        self.update(&mut st, old_len);
    }

    // The console log and attached clients belong to the host and stay.
    fn reset(&self) {
        let mut st = self.uart.lock().unwrap();
        let old_len = st.rx.len();
        st.power_on_registers();
        // Also wakes a client that waits for the old guest to make room.
        self.update(&mut st, old_len);
    }

    fn name(&self) -> &'static str {
        "com1"
    }
}

struct SocketHub {
    clients: AtomicUsize,
    stopped: AtomicBool,
    pending: Mutex<VecDeque<u8>>,
    wake: WakePipe,
}

impl SocketHub {
    fn send(&self, byte: u8) {
        if self.clients.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        if pending.len() == MAX_CLIENT_TX_BUF {
            pending.pop_front();
        }
        pending.push_back(byte);
        self.wake.wake();
    }
}

struct Client {
    stream: UnixStream,
    queue: VecDeque<u8>,
    /// Not read until the guest reads, so what the client typed waits in its socket.
    paused: bool,
    /// The other end hung up while paused. Off the poller, kept for what it typed until a new client
    /// needs the place.
    gone: bool,
}

impl Client {
    fn accept(listener: &UnixListener, poller: &EventPoller) -> io::Result<Self> {
        let (stream, _) = listener.accept()?;
        let fd = stream.as_raw_fd();
        verify_peer_euid(fd)?;
        disable_sigpipe(fd);
        stream.set_nonblocking(true)?;
        poller.register(fd, fd as u64, true, false)?;
        Ok(Self { stream, queue: VecDeque::new(), paused: false, gone: false })
    }

    /// The other end hung up with words still unread. It stays only for those, and off the poller, which
    /// would report the end again and again whatever the interest.
    fn leave(&mut self, poller: &EventPoller) -> io::Result<()> {
        self.gone = true;
        self.queue.clear();
        poller.deregister(self.stream.as_raw_fd())
    }

    fn service(
        &mut self,
        events: &[PollEvent],
        poller: &EventPoller,
        serial: &Com1Serial,
        tx: &VecDeque<u8>,
    ) -> io::Result<()> {
        let fd = self.stream.as_raw_fd();
        // Writable interest is armed only while a nonblocking send is stalled.
        let was_pending = !self.queue.is_empty();
        let hung_up = events.iter().any(|e| e.token == fd as u64 && e.error_or_hup);
        if self.paused && hung_up {
            self.leave(poller)?;
        }
        if self.paused || hung_up || events.iter().any(|e| e.token == fd as u64 && e.readable) {
            let mut input = [0u8; RX_CAP];
            let mut room = serial.rx_room();
            if self.paused != (room == 0) && !self.gone {
                self.paused = room == 0;
                poller.modify(fd, fd as u64, !self.paused, was_pending)?;
            }
            while room != 0 {
                match self.stream.read(&mut input[..room]) {
                    Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                    Ok(n) => serial.inject_rx(&input[..n]),
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                    Err(e) => return Err(e),
                }
                // With no event to come for it, go on until the guest has to read first.
                room = if self.gone { serial.rx_room() } else { 0 };
            }
        }
        if self.gone {
            return Ok(());
        }

        let discard = (self.queue.len() + tx.len()).saturating_sub(MAX_CLIENT_TX_BUF);
        self.queue.drain(..discard);
        self.queue.extend(tx);
        while !self.queue.is_empty() {
            match self.stream.write(self.queue.as_slices().0) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.queue.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                // It hung up since the last look, and what it typed is still to be read.
                Err(e) if e.kind() == ErrorKind::BrokenPipe && self.paused => return self.leave(poller),
                Err(e) => return Err(e),
            }
        }
        let pending = !self.queue.is_empty();
        if pending != was_pending {
            poller.modify(fd, fd as u64, !self.paused, pending)?;
        }
        Ok(())
    }
}

fn socket_loop(serial: Arc<Com1Serial>, hub: Arc<SocketHub>, listener: UnixListener, poller: EventPoller) {
    let mut clients: Vec<Client> = Vec::new();
    let mut events = [PollEvent::default(); 16];
    let mut tx = VecDeque::new();
    while !hub.stopped.load(Ordering::Acquire) {
        let count = match poller.wait(&mut events, None) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let batch = &events[..count];
        tx.clear();
        if batch.iter().any(|e| e.token == hub.wake.read_raw() as u64) {
            hub.wake.drain();
            std::mem::swap(&mut tx, &mut hub.pending.lock().unwrap());
        }
        clients.retain_mut(|client| {
            let keep = client.service(batch, &poller, &serial, &tx).is_ok();
            if !keep {
                let _ = poller.deregister(client.stream.as_raw_fd());
            }
            keep
        });
        if batch.iter().any(|e| e.token == listener.as_raw_fd() as u64) {
            // Accept after processing the batch so a reused fd cannot inherit
            // a dead client's events. Both poller backends are level-triggered.
            if clients.len() == MAX_SERIAL_CLIENTS
                && let Some(gone) = clients.iter().position(|client| client.gone)
            {
                clients.remove(gone);
            }
            if clients.len() == MAX_SERIAL_CLIENTS {
                let _ = listener.accept();
            } else if let Ok(client) = Client::accept(&listener, &poller) {
                clients.push(client);
            }
        }
        hub.clients.store(clients.len(), Ordering::Release);
    }
    hub.clients.store(0, Ordering::Release);
}

/// Keep this handle while the socket is in use. Dropping it wakes and joins
/// the thread and removes the socket if the same inode still occupies the path.
pub struct Com1SerialSocket {
    serial: Arc<Com1Serial>,
    hub: Arc<SocketHub>,
    path: PathBuf,
    inode: u64,
    thread: Option<JoinHandle<()>>,
}

impl Com1SerialSocket {
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    pub fn client_count(&self) -> usize {
        self.hub.clients.load(Ordering::Acquire)
    }

    pub fn shutdown(&mut self) {
        if self.hub.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.hub.wake.force_wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let mut st = self.serial.uart.lock().unwrap();
        if st.socket.as_ref().is_some_and(|s| Arc::ptr_eq(s, &self.hub)) {
            st.socket = None;
        }
        drop(st);
        if fs::symlink_metadata(&self.path).is_ok_and(|m| m.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for Com1SerialSocket {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Pre-bound COM1 Unix stream listener ready to launch its poller thread after entering
/// single-threaded OS confinement.
pub struct BoundCom1SerialSocket {
    serial: Arc<Com1Serial>,
    hub: Arc<SocketHub>,
    path: PathBuf,
    inode: u64,
    listener: Option<UnixListener>,
    poller: Option<EventPoller>,
}

impl BoundCom1SerialSocket {
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// Spawn the quiescent `com1-socket` poller thread and return the running handle.
    pub fn start(mut self) -> io::Result<Com1SerialSocket> {
        let listener = self.listener.take().expect("BoundCom1SerialSocket already started");
        let poller = self.poller.take().expect("BoundCom1SerialSocket already started");
        let serial = Arc::clone(&self.serial);
        let hub = Arc::clone(&self.hub);
        let path = std::mem::take(&mut self.path);
        let inode = self.inode;

        let mut guard = Com1SerialSocket {
            serial: Arc::clone(&serial),
            hub: Arc::clone(&hub),
            path,
            inode,
            thread: None,
        };
        guard.thread = Some(
            thread::Builder::new()
                .name("com1-socket".into())
                .spawn(move || socket_loop(serial, hub, listener, poller))?,
        );
        Ok(guard)
    }
}

impl Drop for BoundCom1SerialSocket {
    fn drop(&mut self) {
        if self.listener.take().is_some() {
            let mut st = self.serial.uart.lock().unwrap();
            if st.socket.as_ref().is_some_and(|s| Arc::ptr_eq(s, &self.hub)) {
                st.socket = None;
            }
            drop(st);
            if fs::symlink_metadata(&self.path).is_ok_and(|m| m.ino() == self.inode) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Returns `Ok(true)` only when an existing Unix socket at `path` has no active listener
/// (`ECONNREFUSED`). Any active listener (including `SOCK_STREAM`, `SOCK_SEQPACKET`, full
/// backlog, or inaccessible socket) returns `Ok(false)`.
fn socket_is_stale(path: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zeroed `sockaddr_un` is valid before populating `sun_family` and `sun_path`.
    let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= sa.sun_path.len() {
        return Err(ErrorKind::InvalidInput.into());
    }
    sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in sa.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        sa.sun_len = len as u8;
    }

    // SAFETY: scalar args to `socket(2)`; immediately wrapped in `OwnedFd`.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was just returned by `socket(2)`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: setting `FD_CLOEXEC` and `O_NONBLOCK` on our owned socket descriptor.
    unsafe {
        if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: `fd` is open and `sa` is initialized for `len` bytes.
    let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const sa).cast(), len) };
    if rc == 0 {
        return Ok(false);
    }
    Ok(io::Error::last_os_error().raw_os_error() == Some(libc::ECONNREFUSED))
}

fn open_verified_parent_dir(parent: &Path) -> io::Result<OwnedFd> {
    let parent_c = CString::new(parent.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "socket parent path contains NUL byte"))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_c` is a live NUL-terminated path; `open` returns a new fd or -1.
    let raw = unsafe { libc::open(parent_c.as_ptr(), flags) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened directory descriptor owned exclusively here.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: `st` is valid POD storage populated by `fstat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd.as_raw_fd(), &raw mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(ErrorKind::InvalidInput, "socket parent is not a directory"));
    }
    // SAFETY: `geteuid` takes no arguments and never fails.
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("socket directory '{}' is not owned by current user", parent.display()),
        ));
    }
    if (st.st_mode & 0o022) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "socket directory '{}' has unsafe group/world write permissions ({:04o})",
                parent.display(),
                st.st_mode & 0o7777
            ),
        ));
    }
    Ok(dir_fd)
}

fn fstatat_nofollow(dir_fd: RawFd, name: &CString) -> io::Result<libc::stat> {
    // SAFETY: `st` is valid POD storage and `name` is a live NUL-terminated entry name.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir_fd, name.as_ptr(), &raw mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// Stage both Q35 console listeners beside their destination inside an owner-checked, non-symlink
/// directory. When `replace_socket` is true, replaces only stale Unix sockets (`ECONNREFUSED`)
/// while refusing active listeners and non-sockets.
pub(crate) fn bind_socket_0600<T>(
    path: &Path,
    replace_socket: bool,
    bind: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<(T, u64)> {
    SocketAddr::from_pathname(path)?;
    let filename = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir_fd = open_verified_parent_dir(parent)?;
    let dst_name_c = CString::new(filename.as_encoded_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "socket filename contains NUL byte"))?;

    // Reject an existing non-socket (including symlinks) at the destination up front.
    match fstatat_nofollow(dir_fd.as_raw_fd(), &dst_name_c) {
        Ok(st) if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK => {
            return Err(io::Error::new(ErrorKind::InvalidInput, "refusing to replace non-socket"));
        }
        Ok(_) if !replace_socket => return Err(ErrorKind::AddrInUse.into()),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut random = [0u8; 8];
    get_random_bytes(&mut random)?;
    let name = format!(".s{:016x}", u64::from_ne_bytes(random));
    let mut stage = path.with_file_name(&name);
    if SocketAddr::from_pathname(&stage).is_err() {
        // A long run directory may leave only the final name's worth of sun_path.
        let name_len = filename.as_encoded_bytes().len().max(1);
        stage.set_file_name(&name[name.len().saturating_sub(name_len)..]);
    }
    SocketAddr::from_pathname(&stage)?;
    if stage == path {
        return Err(ErrorKind::AlreadyExists.into());
    }
    let stage_name = stage.file_name().ok_or(ErrorKind::InvalidInput)?;
    let stage_name_c = CString::new(stage_name.as_encoded_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "staged socket filename contains NUL byte"))?;

    // FrameListener::bind would unlink an existing entry at its bind path.
    match fstatat_nofollow(dir_fd.as_raw_fd(), &stage_name_c) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
    }

    let listener = bind(&stage)?;
    let publish = || -> io::Result<u64> {
        let bound = fstatat_nofollow(dir_fd.as_raw_fd(), &stage_name_c)?;
        if (bound.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "invalid staged socket"));
        }
        // SAFETY: `dir_fd` is open and `stage_name_c` is a live NUL-terminated entry name.
        // Never follow a symlink, including one substituted for the temporary socket.
        if unsafe {
            libc::fchmodat(dir_fd.as_raw_fd(), stage_name_c.as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW)
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let meta = fstatat_nofollow(dir_fd.as_raw_fd(), &stage_name_c)?;
        if meta.st_ino != bound.st_ino || meta.st_dev != bound.st_dev || (meta.st_mode & 0o777) != 0o600 {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "staged socket changed"));
        }
        match fstatat_nofollow(dir_fd.as_raw_fd(), &dst_name_c) {
            Ok(dst_st) if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFSOCK => {
                return Err(io::Error::new(ErrorKind::InvalidInput, "refusing to replace non-socket"));
            }
            Ok(_) if replace_socket => {
                if !socket_is_stale(path)? {
                    return Err(ErrorKind::AddrInUse.into());
                }
                // SAFETY: `dir_fd` is open and both entry names are live NUL-terminated strings.
                if unsafe {
                    libc::renameat(
                        dir_fd.as_raw_fd(),
                        stage_name_c.as_ptr(),
                        dir_fd.as_raw_fd(),
                        dst_name_c.as_ptr(),
                    )
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(_) => return Err(ErrorKind::AddrInUse.into()),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Preserve bind's no-clobber semantics if another process
                // creates the destination between the check and publication.
                #[cfg(target_os = "linux")]
                let rc = {
                    // SAFETY: `dir_fd` is open and both entry names are live NUL-terminated strings.
                    unsafe {
                        libc::renameat2(
                            dir_fd.as_raw_fd(),
                            stage_name_c.as_ptr(),
                            dir_fd.as_raw_fd(),
                            dst_name_c.as_ptr(),
                            libc::RENAME_NOREPLACE,
                        )
                    }
                };
                #[cfg(target_os = "macos")]
                let rc = {
                    let stage_c = CString::new(stage.as_os_str().as_encoded_bytes())?;
                    let dst_c = CString::new(path.as_os_str().as_encoded_bytes())?;
                    // SAFETY: both paths are live NUL-terminated strings.
                    unsafe { libc::renamex_np(stage_c.as_ptr(), dst_c.as_ptr(), libc::RENAME_EXCL) }
                };
                if rc != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Err(e) => return Err(e),
        }
        Ok(meta.st_ino)
    };
    match publish() {
        Ok(inode) => Ok((listener, inode)),
        Err(e) => {
            // SAFETY: `dir_fd` is open and `stage_name_c` is our staged entry name.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), stage_name_c.as_ptr(), 0);
            }
            Err(e)
        }
    }
}

impl Com1Serial {
    /// Bind the interactive COM1 Unix stream socket with `0600` permissions without spawning
    /// the poller thread yet.
    pub fn bind_socket(self: &Arc<Self>, path: &Path) -> io::Result<BoundCom1SerialSocket> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && fs::symlink_metadata(parent).is_err_and(|e| e.kind() == ErrorKind::NotFound)
        {
            DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        }
        let hub = Arc::new(SocketHub {
            clients: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
            pending: Mutex::default(),
            wake: WakePipe::new()?,
        });
        let poller = EventPoller::new()?;
        let wake = hub.wake.read_raw();
        poller.register(wake, wake as u64, true, false)?;
        let mut st = self.uart.lock().unwrap();
        if st.socket.is_some() {
            return Err(io::Error::new(ErrorKind::AlreadyExists, "COM1 already has a socket"));
        }
        let (listener, inode) = bind_socket_0600(path, true, |stage| UnixListener::bind(stage))?;
        st.socket = Some(Arc::clone(&hub));
        drop(st);
        let bound = BoundCom1SerialSocket {
            serial: Arc::clone(self),
            hub,
            path: path.to_owned(),
            inode,
            listener: Some(listener),
            poller: Some(poller),
        };
        let listener_ref = bound.listener.as_ref().expect("listener present");
        listener_ref.set_nonblocking(true)?;
        let fd = listener_ref.as_raw_fd();
        bound.poller.as_ref().expect("poller present").register(fd, fd as u64, true, false)?;
        Ok(bound)
    }

    pub fn attach_socket(self: &Arc<Self>, path: &Path) -> io::Result<Com1SerialSocket> {
        self.bind_socket(path)?.start()
    }
}

#[cfg(test)]
mod tests;
