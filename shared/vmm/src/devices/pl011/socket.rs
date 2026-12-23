// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Interactive `<run_dir>/serial.sock` Unix stream socket server for PL011 UART0.
//!
//! Uses a single quiescent [`EventPoller`] + wake-pipe thread (`pl011-serial-sock`, 0 idle wakeups/s)
//! with `0600` socket permissions, same-UID enforcement via [`verify_peer_euid`], `FD_CLOEXEC`,
//! [`disable_sigpipe`], and strictly bounded non-blocking TX buffering so slow or stalled clients
//! never stall vCPU MMIO writes.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use super::Pl011;
use crate::os::{
    EventPoller, PollEvent, create_nonblocking_pipe, disable_sigpipe, drain_raw_fd, get_random_bytes,
    verify_peer_euid, wake_raw_fd,
};

/// Maximum concurrent connected serial console clients.
pub const MAX_SERIAL_CLIENTS: usize = 4;
/// Maximum buffered outgoing TX bytes per client (and in the staging queue) before dropping oldest bytes.
pub const MAX_CLIENT_TX_BUF: usize = 64 * 1024;
/// Maximum bytes read from a client socket per poller iteration.
const CLIENT_READ_CHUNK: usize = 1024;

pub(super) struct SerialTxHub {
    active_clients: AtomicUsize,
    wake_pending: AtomicBool,
    wake_write: OwnedFd,
    pending: Mutex<VecDeque<u8>>,
}

impl SerialTxHub {
    fn new(wake_write: OwnedFd) -> Self {
        Self {
            active_clients: AtomicUsize::new(0),
            wake_pending: AtomicBool::new(false),
            wake_write,
            pending: Mutex::new(VecDeque::new()),
        }
    }

    pub(super) fn push_tx_byte(&self, byte: u8) {
        if self.active_clients.load(Ordering::Acquire) == 0 {
            return;
        }
        {
            let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() >= MAX_CLIENT_TX_BUF {
                q.pop_front();
            }
            q.push_back(byte);
        }
        if !self.wake_pending.swap(true, Ordering::SeqCst) {
            wake_raw_fd(self.wake_write.as_raw_fd());
        }
    }

    fn drain_tx_into(&self, dst: &mut Vec<u8>) {
        // Clear wake_pending before taking `pending` so any byte pushed after we release the lock
        // sees `wake_pending == false` and writes a fresh wake byte after our pipe drain.
        self.wake_pending.store(false, Ordering::SeqCst);
        let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let (front, back) = q.as_slices();
        dst.extend_from_slice(front);
        dst.extend_from_slice(back);
        q.clear();
    }

    fn set_active_clients(&self, count: usize) {
        self.active_clients.store(count, Ordering::Release);
    }

    fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::Acquire)
    }

    fn force_wake(&self) {
        wake_raw_fd(self.wake_write.as_raw_fd());
    }
}

struct SerialClient {
    stream: UnixStream,
    tx_buf: VecDeque<u8>,
    want_write_event: bool,
}

/// RAII handle for an interactive PL011 Unix stream socket server (`<run_dir>/serial.sock`).
///
/// Stopping or dropping this guard signals the `pl011-serial-sock` thread to exit, joins it,
/// detaches the TX hook from [`Pl011`], and unlinks `socket_path`.
pub struct Pl011SerialSocket {
    pl011: Arc<Pl011>,
    hub: Arc<SerialTxHub>,
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    stopped: bool,
}

impl Pl011SerialSocket {
    /// Path of the bound Unix serial socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Number of currently connected serial clients.
    pub fn client_count(&self) -> usize {
        self.hub.active_clients()
    }

    /// Stop the serial socket server thread, detach from [`Pl011`], and unlink the socket path.
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop.store(true, Ordering::Release);
        self.hub.force_wake();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        self.pl011.detach_tx_hub(&self.hub);
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl fmt::Debug for Pl011SerialSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pl011SerialSocket")
            .field("socket_path", &self.socket_path)
            .field("client_count", &self.client_count())
            .field("stopped", &self.stopped)
            .finish()
    }
}

impl Drop for Pl011SerialSocket {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(super) fn attach_serial_socket(pl011: &Arc<Pl011>, socket_path: &Path) -> io::Result<Pl011SerialSocket> {
    if pl011.has_tx_hub() {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "a serial socket is already attached to this PL011",
        ));
    }

    let listener = bind_socket_0600(socket_path)?;
    let (poller, wake_read, wake_write) = match setup_event_fds(&listener) {
        Ok(fds) => fds,
        Err(err) => {
            let _ = fs::remove_file(socket_path);
            return Err(err);
        }
    };

    let hub = Arc::new(SerialTxHub::new(wake_write));
    if let Err(err) = pl011.install_tx_hub(Arc::clone(&hub)) {
        let _ = fs::remove_file(socket_path);
        return Err(err);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let pl011_t = Arc::clone(pl011);
    let hub_t = Arc::clone(&hub);
    let stop_t = Arc::clone(&stop);

    let handle = match thread::Builder::new().name("pl011-serial-sock".into()).spawn(move || {
        serial_socket_loop(poller, listener, wake_read, stop_t, pl011_t, hub_t);
    }) {
        Ok(h) => h,
        Err(err) => {
            pl011.detach_tx_hub(&hub);
            let _ = fs::remove_file(socket_path);
            return Err(err);
        }
    };

    Ok(Pl011SerialSocket {
        pl011: Arc::clone(pl011),
        hub,
        socket_path: socket_path.to_path_buf(),
        stop,
        thread: Some(handle),
        stopped: false,
    })
}

fn bind_socket_0600(socket_path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    }

    if let Ok(meta) = fs::symlink_metadata(socket_path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("refusing to bind serial socket over symlink: {}", socket_path.display()),
            ));
        }
        if meta.file_type().is_dir() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("serial socket path is a directory: {}", socket_path.display()),
            ));
        }
    }

    // Prefer binding a short sibling temp path -> chmod 0600 -> atomic rename so `socket_path`
    // is never visible with permissive mode, while respecting macOS's 104-byte `sun_path` limit.
    let sibling_tmp = socket_path.parent().and_then(|parent| {
        let mut rnd = [0u8; 4];
        get_random_bytes(&mut rnd).ok()?;
        let candidate = parent.join(format!(".s{:08x}", u32::from_ne_bytes(rnd)));
        (candidate.as_os_str().len() <= 96).then_some(candidate)
    });

    let bind_target = sibling_tmp.as_deref().unwrap_or(socket_path);
    if sibling_tmp.is_none() {
        let _ = fs::remove_file(bind_target);
    }
    let listener = UnixListener::bind(bind_target)?;
    configure_socket_fd(listener.as_raw_fd());
    if let Err(err) = fs::set_permissions(bind_target, Permissions::from_mode(0o600))
        .and_then(|()| sibling_tmp.as_ref().map_or(Ok(()), |tmp| fs::rename(tmp, socket_path)))
    {
        let _ = fs::remove_file(bind_target);
        return Err(err);
    }
    Ok(listener)
}

fn setup_event_fds(listener: &UnixListener) -> io::Result<(EventPoller, OwnedFd, OwnedFd)> {
    listener.set_nonblocking(true)?;
    configure_socket_fd(listener.as_raw_fd());

    let (wake_read, wake_write) = create_nonblocking_pipe()?;
    let poller = EventPoller::new()?;
    let listener_fd = listener.as_raw_fd();
    let wake_read_fd = wake_read.as_raw_fd();
    poller.register(listener_fd, listener_fd as u64, true, false)?;
    poller.register(wake_read_fd, wake_read_fd as u64, true, false)?;
    Ok((poller, wake_read, wake_write))
}

fn configure_socket_fd(fd: RawFd) {
    // SAFETY: `fd` is a live socket descriptor.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    disable_sigpipe(fd);
}

pub(super) fn push_bounded(buf: &mut VecDeque<u8>, data: &[u8], cap: usize) {
    if data.is_empty() || cap == 0 {
        return;
    }
    if data.len() >= cap {
        buf.clear();
        buf.extend(&data[data.len() - cap..]);
        return;
    }
    let new_len = buf.len() + data.len();
    if new_len > cap {
        buf.drain(..new_len - cap);
    }
    buf.extend(data);
}

fn serial_socket_loop(
    poller: EventPoller,
    listener: UnixListener,
    wake_read: OwnedFd,
    stop: Arc<AtomicBool>,
    pl011: Arc<Pl011>,
    hub: Arc<SerialTxHub>,
) {
    let mut events = [PollEvent::default(); 16];
    let mut clients: BTreeMap<RawFd, SerialClient> = BTreeMap::new();
    let mut tx_scratch = Vec::new();
    let mut readable_fds = Vec::new();
    let mut writable_fds = Vec::new();
    let mut client_fds = Vec::new();
    let wake_token = wake_read.as_raw_fd() as u64;
    let listener_token = listener.as_raw_fd() as u64;

    while !stop.load(Ordering::Acquire) {
        // Block with `timeout = None` -> 0 idle wakeups/s.
        let n = match poller.wait(&mut events, None) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };

        let mut woke = false;
        let mut accept_ready = false;
        readable_fds.clear();
        writable_fds.clear();

        for ev in &events[..n] {
            if ev.token == wake_token {
                woke = true;
            } else if ev.token == listener_token {
                accept_ready = true;
            } else {
                let fd = ev.token as RawFd;
                if ev.readable || ev.error_or_hup {
                    readable_fds.push(fd);
                }
                if ev.writable {
                    writable_fds.push(fd);
                }
            }
        }

        if woke {
            drain_raw_fd(wake_read.as_raw_fd());
            if stop.load(Ordering::Acquire) {
                break;
            }
            tx_scratch.clear();
            hub.drain_tx_into(&mut tx_scratch);
            if !tx_scratch.is_empty() && !clients.is_empty() {
                client_fds.clear();
                client_fds.extend(clients.keys().copied());
                for &fd in &client_fds {
                    if let Some(client) = clients.get_mut(&fd) {
                        push_bounded(&mut client.tx_buf, &tx_scratch, MAX_CLIENT_TX_BUF);
                    }
                    if flush_client_tx(&poller, fd, &mut clients) {
                        hub.set_active_clients(clients.len());
                    }
                }
            }
        }

        for &fd in &readable_fds {
            if handle_client_read(&poller, fd, &mut clients, &pl011) {
                hub.set_active_clients(clients.len());
            }
        }

        for &fd in &writable_fds {
            if flush_client_tx(&poller, fd, &mut clients) {
                hub.set_active_clients(clients.len());
            }
        }

        if accept_ready {
            accept_new_clients(&poller, &listener, &mut clients, &hub);
        }
    }

    for fd in clients.keys().copied() {
        let _ = poller.deregister(fd);
    }
    clients.clear();
    hub.set_active_clients(0);
}

fn accept_new_clients(
    poller: &EventPoller,
    listener: &UnixListener,
    clients: &mut BTreeMap<RawFd, SerialClient>,
    hub: &SerialTxHub,
) {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let fd = stream.as_raw_fd();
                if verify_peer_euid(fd).is_err() {
                    continue;
                }
                if clients.len() >= MAX_SERIAL_CLIENTS {
                    continue;
                }
                if stream.set_nonblocking(true).is_err() {
                    continue;
                }
                configure_socket_fd(fd);
                if poller.register(fd, fd as u64, true, false).is_err() {
                    continue;
                }
                clients.insert(fd, SerialClient { stream, tx_buf: VecDeque::new(), want_write_event: false });
                hub.set_active_clients(clients.len());
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Read up to [`CLIENT_READ_CHUNK`] bytes from a readable client and inject into PL011 RX FIFO.
/// Returns `true` if the client disconnected or errored and was removed.
fn handle_client_read(
    poller: &EventPoller,
    fd: RawFd,
    clients: &mut BTreeMap<RawFd, SerialClient>,
    pl011: &Pl011,
) -> bool {
    let mut buf = [0u8; CLIENT_READ_CHUNK];
    let mut remove = false;
    let mut read_len = 0usize;

    if let Some(client) = clients.get_mut(&fd) {
        loop {
            match client.stream.read(&mut buf) {
                Ok(0) => {
                    remove = true;
                    break;
                }
                Ok(n) => {
                    read_len = n;
                    break;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    remove = true;
                    break;
                }
            }
        }
    }

    if read_len > 0 {
        pl011.inject_rx(&buf[..read_len]);
    }
    if remove {
        let _ = poller.deregister(fd);
        clients.remove(&fd);
    }
    remove
}

/// Drain queued TX bytes to a single client, arming write readiness on `WouldBlock` and disarming
/// when empty. Returns `true` if the client errored and was removed.
fn flush_client_tx(poller: &EventPoller, fd: RawFd, clients: &mut BTreeMap<RawFd, SerialClient>) -> bool {
    let mut remove = false;
    if let Some(client) = clients.get_mut(&fd) {
        while !client.tx_buf.is_empty() {
            let (front, _) = client.tx_buf.as_slices();
            match client.stream.write(front) {
                Ok(0) => {
                    remove = true;
                    break;
                }
                Ok(n) => {
                    client.tx_buf.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    remove = true;
                    break;
                }
            }
        }

        if !remove {
            if client.tx_buf.is_empty() {
                if client.want_write_event {
                    let _ = poller.modify(fd, fd as u64, true, false);
                    client.want_write_event = false;
                }
            } else if !client.want_write_event {
                if poller.modify(fd, fd as u64, true, true).is_ok() {
                    client.want_write_event = true;
                } else {
                    remove = true;
                }
            }
        }
    }
    if remove {
        let _ = poller.deregister(fd);
        clients.remove(&fd);
    }
    remove
}
