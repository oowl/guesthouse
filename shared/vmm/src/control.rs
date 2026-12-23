// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Quiescent `<run_dir>/vmm.sock` Unix-domain JSON-RPC control server ([`EventPoller`] with
//! `timeout = None` when idle -> 0 idle wakeups/s), supporting non-blocking multi-client
//! multiplexing, persistent input sessions with per-client held-key cleanup on disconnect,
//! `0600` socket permissions, peer-UID enforcement via [`verify_peer_euid`], and offloaded blocking
//! barrier/media RPCs (`stop`/`cont`/`disc_change`/`disc_eject`) so slow operations never starve
//! `status`/`quit`.

pub mod held;
pub mod input;
mod ops;
#[cfg(target_os = "linux")]
pub mod qmp_input;
mod scm;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use held::{Held, InputTarget};
pub use input::{MAX_INPUT_EVENTS_PER_RPC, parse_send_input_events, qcode_to_evdev};
use ops::{OpRequest, OpSender, PendingReply, is_offloaded_op, spawn_op_worker};
pub use ops::{dispatch_rpc, dispatch_rpc_with_fd};

use crate::os::{
    EventPoller, PollEvent, create_nonblocking_pipe, disable_sigpipe, drain_raw_fd, get_random_bytes,
    verify_peer_euid, wake_raw_fd,
};
use crate::traits::VmControlTarget;

/// Maximum length of one incoming JSON-RPC request line (64 KiB).
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// Maximum concurrent connected control clients.
pub const MAX_CLIENTS: usize = 16;
/// Idle timeout for non-persistent connected clients (or stalled partial lines).
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum queued outgoing bytes per client before disconnecting a stalled reader.
const MAX_WRITE_BUF_BYTES: usize = 256 * 1024;

struct ClientConn {
    id: u64,
    stream: UnixStream,
    read_buf: Vec<u8>,
    pending_fd: Option<OwnedFd>,
    write_buf: VecDeque<u8>,
    last_activity: Instant,
    in_flight: bool,
    eof: bool,
    close_after_write: bool,
    quit_after_write: bool,
    want_read_event: bool,
    want_write_event: bool,
    /// True once this client has issued a valid `send_input` RPC (e.g. `rmhost` / `mcp-screen`),
    /// allowing it to stay persistently connected with 0 idle wakeups while cleanly idle.
    persistent_input: bool,
    /// Keys and buttons currently held down by this client (auto-released on disconnect).
    held: Held,
}

impl ClientConn {
    fn queue_json(&mut self, val: &Value) -> bool {
        let mut line = val.to_string();
        line.push('\n');
        self.queue_bytes(line.as_bytes())
    }

    fn queue_bytes(&mut self, data: &[u8]) -> bool {
        if self.write_buf.len().saturating_add(data.len()) > MAX_WRITE_BUF_BYTES {
            return false;
        }
        self.write_buf.extend(data);
        true
    }

    fn is_idle_exempt(&self) -> bool {
        self.in_flight || (self.persistent_input && self.read_buf.is_empty() && self.write_buf.is_empty())
    }
}

/// Pre-bound `<run_dir>/vmm.sock` listener and event poller created while single-threaded
/// (prior to entering strict Linux Landlock/seccomp confinement) and started afterwards.
pub struct BoundControlServer {
    socket_path: PathBuf,
    inode: u64,
    listener: Option<UnixListener>,
    poller: Option<EventPoller>,
    wake_read: Option<OwnedFd>,
    wake_write: Option<Arc<OwnedFd>>,
}

impl BoundControlServer {
    /// Path of the bound Unix control socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Spawn the quiescent [`EventPoller`] and offloaded-op worker threads on this bound socket.
    pub fn start(self, target: Arc<dyn VmControlTarget>) -> io::Result<ControlServer> {
        self.start_with_idle_timeout(target, CLIENT_IDLE_TIMEOUT)
    }

    pub(crate) fn start_with_idle_timeout(
        mut self,
        target: Arc<dyn VmControlTarget>,
        idle_timeout: Duration,
    ) -> io::Result<ControlServer> {
        let listener = self.listener.take().expect("BoundControlServer already started");
        let poller = self.poller.take().expect("BoundControlServer already started");
        let wake_read = self.wake_read.take().expect("BoundControlServer already started");
        let wake_write = self.wake_write.take().expect("BoundControlServer already started");
        let socket_path = std::mem::take(&mut self.socket_path);
        let inode = self.inode;

        let stop = Arc::new(AtomicBool::new(false));
        let pending_replies = Arc::new(Mutex::new(Vec::<PendingReply>::new()));
        let (op_tx, op_handle) = spawn_op_worker(
            Arc::clone(&target),
            Arc::clone(&stop),
            Arc::clone(&pending_replies),
            Arc::clone(&wake_write),
        )
        .inspect_err(|_| {
            remove_owned_socket(&socket_path, inode);
        })?;

        let stop_t = Arc::clone(&stop);
        let handle = match thread::Builder::new().name("vmm-control".into()).spawn(move || {
            control_loop(poller, listener, wake_read, stop_t, target, op_tx, pending_replies, idle_timeout);
        }) {
            Ok(h) => h,
            Err(err) => {
                // `op_tx` was dropped when spawn failed, so `op_handle` exits immediately.
                let _ = op_handle.join();
                remove_owned_socket(&socket_path, inode);
                return Err(err);
            }
        };

        Ok(ControlServer {
            socket_path,
            inode,
            stop,
            wake_write,
            thread: Some(handle),
            op_thread: Some(op_handle),
        })
    }
}

impl Drop for BoundControlServer {
    fn drop(&mut self) {
        if self.listener.take().is_some() && !self.socket_path.as_os_str().is_empty() {
            remove_owned_socket(&self.socket_path, self.inode);
        }
    }
}

/// Running `<run_dir>/vmm.sock` JSON-RPC control server.
///
/// Stops its [`EventPoller`] + blocking-op worker threads and unlinks the socket file cleanly on
/// [`Drop`] or [`Self::shutdown`].
pub struct ControlServer {
    socket_path: PathBuf,
    inode: u64,
    stop: Arc<AtomicBool>,
    wake_write: Arc<OwnedFd>,
    thread: Option<JoinHandle<()>>,
    op_thread: Option<JoinHandle<()>>,
}

impl ControlServer {
    /// Bind `socket_path` with owner-only `0600` permissions and prepare its [`EventPoller`]
    /// without spawning background threads yet.
    pub fn bind(socket_path: PathBuf) -> io::Result<BoundControlServer> {
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
            && fs::symlink_metadata(parent).is_err_and(|e| e.kind() == ErrorKind::NotFound)
        {
            DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        }

        let (listener, inode) = bind_socket_0600(&socket_path)?;
        let (poller, wake_read, wake_write) = match setup_event_fds(&listener) {
            Ok(fds) => fds,
            Err(err) => {
                remove_owned_socket(&socket_path, inode);
                return Err(err);
            }
        };

        Ok(BoundControlServer {
            socket_path,
            inode,
            listener: Some(listener),
            poller: Some(poller),
            wake_read: Some(wake_read),
            wake_write: Some(wake_write),
        })
    }

    /// Bind `socket_path` with owner-only `0600` permissions and spawn the quiescent
    /// non-blocking multi-client [`EventPoller`] server thread.
    pub fn start(socket_path: PathBuf, target: Arc<dyn VmControlTarget>) -> io::Result<Self> {
        Self::start_with_idle_timeout(socket_path, target, CLIENT_IDLE_TIMEOUT)
    }

    pub(crate) fn start_with_idle_timeout(
        socket_path: PathBuf,
        target: Arc<dyn VmControlTarget>,
        idle_timeout: Duration,
    ) -> io::Result<Self> {
        Self::bind(socket_path)?.start_with_idle_timeout(target, idle_timeout)
    }

    /// Path of the bound Unix control socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Stop the control server threads and unlink the Unix socket file.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake_pipe(&self.wake_write);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.op_thread.take() {
            let _ = h.join();
        }
        remove_owned_socket(&self.socket_path, self.inode);
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn remove_owned_socket(path: &Path, inode: u64) {
    if !path.as_os_str().is_empty()
        && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket() && m.ino() == inode)
    {
        let _ = fs::remove_file(path);
    }
}

fn setup_event_fds(listener: &UnixListener) -> io::Result<(EventPoller, OwnedFd, Arc<OwnedFd>)> {
    listener.set_nonblocking(true)?;
    // SAFETY: `listener` is a live socket descriptor.
    unsafe {
        libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let (wake_read, wake_write) = create_nonblocking_pipe()?;
    let wake_write = Arc::new(wake_write);
    let poller = EventPoller::new()?;
    let listener_fd = listener.as_raw_fd();
    let wake_read_fd = wake_read.as_raw_fd();
    poller.register(listener_fd, listener_fd as u64, true, false)?;
    poller.register(wake_read_fd, wake_read_fd as u64, true, false)?;
    Ok((poller, wake_read, wake_write))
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

/// Bind `socket_path` via an unpredictable sibling staging path inside an owner-checked,
/// non-symlink directory, apply `0o600` permissions via `fchmodat(..., AT_SYMLINK_NOFOLLOW)`,
/// verify inode/device/mode, and publish atomically onto `socket_path` without ever following a
/// symlink or unlinking/clobbering a non-socket entry.
fn bind_socket_0600(socket_path: &Path) -> io::Result<(UnixListener, u64)> {
    SocketAddr::from_pathname(socket_path)?;
    let filename = socket_path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let parent = match socket_path.parent() {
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
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut random = [0u8; 8];
    get_random_bytes(&mut random)?;
    let full_name = format!(".v{:016x}", u64::from_ne_bytes(random));
    let mut stage = socket_path.with_file_name(&full_name);
    if SocketAddr::from_pathname(&stage).is_err() {
        // A long run directory may leave only the final name's worth of `sun_path`.
        let name_len = filename.as_encoded_bytes().len().max(1);
        stage.set_file_name(&full_name[full_name.len().saturating_sub(name_len)..]);
    }
    SocketAddr::from_pathname(&stage)?;
    if stage == socket_path {
        return Err(ErrorKind::AlreadyExists.into());
    }
    let stage_name = stage.file_name().ok_or(ErrorKind::InvalidInput)?;
    let stage_name_c = CString::new(stage_name.as_encoded_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "staged socket filename contains NUL byte"))?;

    // Never unlink or clobber a pre-existing staging path.
    match fstatat_nofollow(dir_fd.as_raw_fd(), &stage_name_c) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
    }

    let listener = UnixListener::bind(&stage)?;
    let publish = || -> io::Result<u64> {
        let bound = fstatat_nofollow(dir_fd.as_raw_fd(), &stage_name_c)?;
        if (bound.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "invalid staged socket"));
        }
        // SAFETY: `dir_fd` is open and `stage_name_c` is NUL-terminated. `AT_SYMLINK_NOFOLLOW`
        // prevents following a symlink substituted at the staged path.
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
        // Re-verify destination without following symlinks right before atomic publication.
        match fstatat_nofollow(dir_fd.as_raw_fd(), &dst_name_c) {
            Ok(dst_st) if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFSOCK => {
                return Err(io::Error::new(ErrorKind::InvalidInput, "refusing to replace non-socket"));
            }
            Ok(_) => {
                // Atomically replace a stale Unix socket with our 0600 staged socket.
                // SAFETY: `dir_fd` is open and both entry names are NUL-terminated.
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
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Preserve no-clobber semantics if another process creates a non-socket entry
                // between the check and publication.
                #[cfg(target_os = "linux")]
                let rc = unsafe {
                    libc::renameat2(
                        dir_fd.as_raw_fd(),
                        stage_name_c.as_ptr(),
                        dir_fd.as_raw_fd(),
                        dst_name_c.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                #[cfg(target_os = "macos")]
                let rc = {
                    let stage_c = CString::new(stage.as_os_str().as_encoded_bytes())?;
                    let dst_c = CString::new(socket_path.as_os_str().as_encoded_bytes())?;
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
        Err(err) => {
            // SAFETY: `dir_fd` is open and `stage_name_c` is our staged entry name.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), stage_name_c.as_ptr(), 0);
            }
            Err(err)
        }
    }
}

fn configure_client_socket(stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let fd = stream.as_raw_fd();
    // SAFETY: `fd` is an open accepted socket descriptor.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    disable_sigpipe(fd);
    Ok(())
}

#[inline]
pub(super) fn wake_pipe(fd: &OwnedFd) {
    wake_raw_fd(fd.as_raw_fd());
}

fn remove_client(
    poller: &EventPoller,
    clients: &mut BTreeMap<RawFd, ClientConn>,
    fd: RawFd,
    target: &InputTarget<'_>,
) {
    if let Some(client) = clients.remove(&fd) {
        let _ = poller.deregister(fd);
        target.let_go(client.held);
    }
}

#[allow(clippy::too_many_arguments)]
fn control_loop(
    poller: EventPoller,
    listener: UnixListener,
    wake_read: OwnedFd,
    stop: Arc<AtomicBool>,
    target: Arc<dyn VmControlTarget>,
    op_tx: OpSender,
    pending_replies: Arc<Mutex<Vec<PendingReply>>>,
    idle_timeout: Duration,
) {
    let target = InputTarget::new(target.as_ref());
    let mut events = [PollEvent::default(); 32];
    let mut clients: BTreeMap<RawFd, ClientConn> = BTreeMap::new();
    let mut next_client_id = 1u64;
    let wake_token = wake_read.as_raw_fd() as u64;
    let listener_token = listener.as_raw_fd() as u64;

    while !stop.load(Ordering::Acquire) {
        reap_idle_clients(&poller, &mut clients, &target, idle_timeout);
        target.settle();
        let timeout = next_idle_timeout(&clients, idle_timeout).into_iter().chain(target.next_try()).min();

        // Sleep with `timeout = None` when no idle-tracked clients exist -> 0 idle wakeups/s!
        let n = match poller.wait(&mut events, timeout) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };

        let mut woke = false;
        let mut accept_ready = false;
        let mut readable_fds = Vec::new();
        let mut writable_fds = Vec::new();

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
                if ev.writable || ev.error_or_hup {
                    writable_fds.push(fd);
                }
            }
        }

        if woke {
            drain_raw_fd(wake_read.as_raw_fd());
            if stop.load(Ordering::Acquire) {
                break;
            }
            deliver_pending_replies(&poller, &mut clients, &pending_replies, &target, &op_tx);
        }

        if accept_ready {
            accept_new_clients(&poller, &listener, &mut clients, &mut next_client_id, &target, idle_timeout);
        }

        for fd in readable_fds {
            handle_client_read(&poller, fd, &mut clients, &target, &op_tx);
        }

        for fd in writable_fds {
            flush_client_writes(&poller, fd, &mut clients, &target);
        }
    }

    for (fd, client) in clients {
        let _ = poller.deregister(fd);
        target.let_go(client.held);
    }
}

fn reap_idle_clients(
    poller: &EventPoller,
    clients: &mut BTreeMap<RawFd, ClientConn>,
    target: &InputTarget<'_>,
    idle_timeout: Duration,
) {
    let now = Instant::now();
    let expired: Vec<RawFd> = clients
        .iter()
        .filter(|(_, c)| !c.is_idle_exempt() && now.duration_since(c.last_activity) >= idle_timeout)
        .map(|(&fd, _)| fd)
        .collect();
    for fd in expired {
        remove_client(poller, clients, fd, target);
    }
}

fn next_idle_timeout(clients: &BTreeMap<RawFd, ClientConn>, idle_timeout: Duration) -> Option<Duration> {
    let now = Instant::now();
    let mut min_rem: Option<Duration> = None;
    for c in clients.values() {
        if c.is_idle_exempt() {
            continue;
        }
        let rem =
            idle_timeout.saturating_sub(now.duration_since(c.last_activity)).max(Duration::from_millis(1));
        min_rem = Some(match min_rem {
            Some(cur) => cur.min(rem),
            None => rem,
        });
    }
    min_rem
}

fn accept_new_clients(
    poller: &EventPoller,
    listener: &UnixListener,
    clients: &mut BTreeMap<RawFd, ClientConn>,
    next_client_id: &mut u64,
    target: &InputTarget<'_>,
    idle_timeout: Duration,
) {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let fd = stream.as_raw_fd();
                if verify_peer_euid(fd).is_err() {
                    continue;
                }
                if clients.len() >= MAX_CLIENTS {
                    reap_idle_clients(poller, clients, target, idle_timeout);
                    if clients.len() >= MAX_CLIENTS {
                        continue;
                    }
                }
                if configure_client_socket(&stream).is_err() {
                    continue;
                }
                if poller.register(fd, fd as u64, true, false).is_err() {
                    continue;
                }
                let id = *next_client_id;
                *next_client_id = next_client_id.wrapping_add(1);
                clients.insert(
                    fd,
                    ClientConn {
                        id,
                        stream,
                        read_buf: Vec::new(),
                        pending_fd: None,
                        write_buf: VecDeque::new(),
                        last_activity: Instant::now(),
                        in_flight: false,
                        eof: false,
                        close_after_write: false,
                        quit_after_write: false,
                        want_read_event: true,
                        want_write_event: false,
                        persistent_input: false,
                        held: Held::default(),
                    },
                );
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn deliver_pending_replies(
    poller: &EventPoller,
    clients: &mut BTreeMap<RawFd, ClientConn>,
    pending_replies: &Mutex<Vec<PendingReply>>,
    target: &InputTarget<'_>,
    op_tx: &OpSender,
) {
    let replies = std::mem::take(&mut *pending_replies.lock().unwrap_or_else(|e| e.into_inner()));
    for rep in replies {
        let mut should_remove = false;
        if let Some(client) = clients.get_mut(&rep.fd)
            && client.id == rep.client_id
        {
            client.in_flight = false;
            client.last_activity = Instant::now();
            if !client.queue_bytes(&rep.bytes) {
                should_remove = true;
            } else {
                process_buffered_lines(rep.fd, client, target, op_tx);
            }
        }
        if should_remove {
            remove_client(poller, clients, rep.fd, target);
        } else {
            flush_client_writes(poller, rep.fd, clients, target);
        }
    }
}

fn handle_client_read(
    poller: &EventPoller,
    fd: RawFd,
    clients: &mut BTreeMap<RawFd, ClientConn>,
    target: &InputTarget<'_>,
    op_tx: &OpSender,
) {
    let mut should_remove = false;
    if let Some(client) = clients.get_mut(&fd) {
        if client.close_after_write {
            return;
        }
        let mut chunk = [0u8; 4096];
        loop {
            match scm::recv_with_fd(client.stream.as_raw_fd(), &mut chunk) {
                scm::RecvOutcome::Eof => {
                    client.eof = true;
                    break;
                }
                scm::RecvOutcome::Data { len, fd: attached_fd } => {
                    client.last_activity = Instant::now();
                    if let Some(new_fd) = attached_fd {
                        if client.pending_fd.is_some() {
                            client.pending_fd = None;
                            drop(new_fd);
                            let _ = client.queue_json(
                                &json!({"ok": false, "error": "multiple SCM_RIGHTS file descriptors are not allowed"}),
                            );
                            client.read_buf.clear();
                            client.close_after_write = true;
                            break;
                        }
                        client.pending_fd = Some(new_fd);
                    }
                    if !append_checked_input(client, &chunk[..len]) {
                        client.pending_fd = None;
                        break;
                    }
                    process_buffered_lines(fd, client, target, op_tx);
                    if client.close_after_write || client.in_flight {
                        break;
                    }
                }
                scm::RecvOutcome::ControlError(msg) => {
                    client.pending_fd = None;
                    let _ = client.queue_json(&json!({"ok": false, "error": msg}));
                    client.read_buf.clear();
                    client.close_after_write = true;
                    break;
                }
                scm::RecvOutcome::WouldBlock => break,
                scm::RecvOutcome::IoError => {
                    client.pending_fd = None;
                    should_remove = true;
                    break;
                }
            }
        }
        if !should_remove && client.eof {
            process_buffered_lines(fd, client, target, op_tx);
            client.pending_fd = None;
            if !client.in_flight && client.write_buf.is_empty() {
                should_remove = true;
            } else {
                client.close_after_write = true;
            }
        }
    }
    if should_remove {
        remove_client(poller, clients, fd, target);
    } else {
        flush_client_writes(poller, fd, clients, target);
    }
}

/// Append incoming bytes while strictly capping total buffered unread input per client
/// (and any single JSON-RPC line) at [`MAX_REQUEST_BYTES`].
fn append_checked_input(client: &mut ClientConn, incoming: &[u8]) -> bool {
    if client.read_buf.len().saturating_add(incoming.len()) > MAX_REQUEST_BYTES {
        let _ = client.queue_json(&json!({"ok": false, "error": "request exceeds maximum line length"}));
        client.read_buf.clear();
        client.close_after_write = true;
        return false;
    }
    client.read_buf.extend_from_slice(incoming);
    true
}

fn process_buffered_lines(fd: RawFd, client: &mut ClientConn, target: &InputTarget<'_>, op_tx: &OpSender) {
    while !client.in_flight && !client.close_after_write {
        let line_bytes = if let Some(nl) = client.read_buf.iter().position(|&b| b == b'\n') {
            client.read_buf.drain(..=nl).collect::<Vec<u8>>()
        } else if client.eof && !client.read_buf.is_empty() {
            std::mem::take(&mut client.read_buf)
        } else {
            break;
        };

        let attached_fd = client.pending_fd.take();

        let line = match String::from_utf8(line_bytes) {
            Ok(s) => s,
            Err(err) => {
                drop(attached_fd);
                let _ = client.queue_json(&json!({"ok": false, "error": format!("invalid utf-8: {err}")}));
                client.close_after_write = true;
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            drop(attached_fd);
            continue;
        }

        let req = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => v,
            Err(err) => {
                drop(attached_fd);
                let _ = client.queue_json(&json!({"ok": false, "error": format!("invalid json: {err}")}));
                continue;
            }
        };

        if is_offloaded_op(&req) {
            let op_fd = if req["op"].as_str() == Some("disc_change") && req["use_fd"].as_bool() == Some(true)
            {
                attached_fd
            } else {
                drop(attached_fd);
                None
            };
            match op_tx.try_send(OpRequest { client_id: client.id, fd, req, attached_fd: op_fd }) {
                Ok(()) => {
                    client.in_flight = true;
                    break;
                }
                Err(err) => {
                    drop(err);
                    let _ = client.queue_json(&json!({"ok": false, "error": "control op queue busy"}));
                    continue;
                }
            }
        }

        if req["op"].as_str() == Some("send_input") {
            drop(attached_fd);
            let reply = match parse_send_input_events(&req) {
                Ok(events) => {
                    client.persistent_input = true;
                    if events.is_empty() {
                        json!({"ok": true})
                    } else {
                        match target.send(&events) {
                            Ok(()) => {
                                client.held.update(&events);
                                json!({"ok": true})
                            }
                            Err(err) => json!({"ok": false, "error": err}),
                        }
                    }
                }
                Err(err) => json!({"ok": false, "error": err}),
            };
            if !client.queue_json(&reply) {
                client.close_after_write = true;
                break;
            }
            continue;
        }

        let (reply, is_quit) = op_tx.answer(&req, attached_fd, target.vm);
        if !client.queue_json(&reply) {
            client.close_after_write = true;
            break;
        }
        if is_quit {
            client.quit_after_write = true;
            client.close_after_write = true;
            break;
        }
    }
}

fn flush_client_writes(
    poller: &EventPoller,
    fd: RawFd,
    clients: &mut BTreeMap<RawFd, ClientConn>,
    target: &InputTarget<'_>,
) {
    let mut remove = false;
    let mut invoke_quit = false;

    if let Some(client) = clients.get_mut(&fd) {
        while !client.write_buf.is_empty() {
            let (front, _) = client.write_buf.as_slices();
            match client.stream.write(front) {
                Ok(0) => {
                    remove = true;
                    break;
                }
                Ok(n) => {
                    client.write_buf.drain(..n);
                    client.last_activity = Instant::now();
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    remove = true;
                    break;
                }
            }
        }

        if client.write_buf.is_empty() {
            if client.quit_after_write {
                client.quit_after_write = false;
                invoke_quit = true;
            }
            if client.close_after_write && !client.in_flight {
                remove = true;
            }
        }

        if !remove {
            let want_read = !client.close_after_write;
            let want_write = !client.write_buf.is_empty();
            if want_read != client.want_read_event || want_write != client.want_write_event {
                let had_any = client.want_read_event || client.want_write_event;
                let res = match (had_any, want_read || want_write) {
                    (true, false) => {
                        let _ = poller.deregister(fd);
                        Ok(())
                    }
                    (false, true) => poller.register(fd, fd as u64, want_read, want_write),
                    (true, true) => poller.modify(fd, fd as u64, want_read, want_write),
                    (false, false) => Ok(()),
                };
                if res.is_ok() {
                    client.want_read_event = want_read;
                    client.want_write_event = want_write;
                } else {
                    remove = true;
                }
            }
        }

        if remove && client.quit_after_write {
            invoke_quit = true;
        }
    }

    if remove {
        remove_client(poller, clients, fd, target);
    }
    if invoke_quit {
        target.vm.quit();
    }
}

#[cfg(test)]
mod bind_hardening_tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn bind_socket_0600_refuses_regular_files_symlinks_and_unsafe_dirs_and_replaces_stale_socket() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();

        // 1. Existing regular file at destination MUST NOT be unlinked or replaced.
        let reg = dir.path().join("regular.sock");
        fs::write(&reg, b"precious").unwrap();
        let err = ControlServer::bind(reg.clone()).err().expect("regular file must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "unexpected err: {err}");
        assert_eq!(fs::read(&reg).unwrap(), b"precious");

        // 2. Existing symlink at destination MUST NOT be followed or replaced.
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, b"untouched").unwrap();
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let err = ControlServer::bind(link.clone()).err().expect("symlink dest must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "unexpected err: {err}");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");

        // 3. Symlink parent directory MUST be rejected via O_NOFOLLOW.
        let real_sub = dir.path().join("real-sub");
        DirBuilder::new().mode(0o700).create(&real_sub).unwrap();
        let link_sub = dir.path().join("link-sub");
        std::os::unix::fs::symlink(&real_sub, &link_sub).unwrap();
        assert!(ControlServer::bind(link_sub.join("vmm.sock")).is_err());

        // 4. Group/world-writable parent directory MUST be rejected.
        let wide_dir = dir.path().join("wide");
        DirBuilder::new().mode(0o700).create(&wide_dir).unwrap();
        fs::set_permissions(&wide_dir, Permissions::from_mode(0o777)).unwrap();
        let err =
            ControlServer::bind(wide_dir.join("vmm.sock")).err().expect("0777 parent dir must be rejected");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied, "unexpected err: {err}");

        // 5. Stale Unix socket in a 0700 owner-only dir is atomically replaced with a 0600 socket.
        let stale = real_sub.join("vmm.sock");
        let stale_listener = UnixListener::bind(&stale).unwrap();
        let stale_ino = fs::symlink_metadata(&stale).unwrap().ino();
        drop(stale_listener);
        let bound = ControlServer::bind(stale.clone()).expect("stale socket replacement must succeed");
        let meta = fs::symlink_metadata(&stale).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_ne!(meta.ino(), stale_ino);
        drop(bound);
        assert!(!stale.exists(), "dropping BoundControlServer must unlink its own socket");
    }
}
