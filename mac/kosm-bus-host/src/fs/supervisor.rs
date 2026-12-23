// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `FsdSupervisor` hosting `guesthouse-fsd` spawning/respawning,
//! host-private `CtrlShmRegion`, and filesystem notifications via FSEvents or inotify.

use super::child::{FsdChild, FsdProcess, FsdSpawnSpec, resolve_spawn_spec};
use super::limiter::{RestartDecision, RestartLimiter};
use super::shm::{
    CtrlShmRegion, GHFS_CTRL_FD, GHFS_DB_FLAG_FULL_INVAL, GHFS_MAX_CACHE_MS, canonicalize_share_path,
    move_fd_above,
};
use super::supervisor_proto::{
    RESPAWN_REASON_CRASH, RESPAWN_REASON_RESET, RecvMsgOutcome, SUP_MSG_BYTES, SUP_REQ_HELLO,
    SUP_REQ_NOTIFY_ACK, SUP_REQ_RESPAWN, SendMsgOutcome, SupRepMsg, SupReqMsg, recv_msg_with_fds,
    reject_symlink_socket_path, send_msg_with_fds, set_sock_nosigpipe, validate_pshm_fd,
};
use super::watcher::{FsEventWatcher, InvalEvent, InvalQueue};
use crate::FsConfig;
use crate::os_poll::Poller;
use crate::shm::{PipePair, UnixStreamListener};
use guesthouse_kosm_bus_proto::{KOSM_BUS_BAR4_FS_SIZE, KOSM_FS_INVAL_PATH_MAX, KOSM_FS_INVAL_RING};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TAG_STOP: usize = 1;
const TAG_LISTENER: usize = 2;
const TAG_INVAL: usize = 3;
const TAG_CLIENT: usize = 4;
const TAG_CLIENT_WR: usize = 5;

const SUP_TX_QUEUE_CAP: usize = 256;
const MAX_NOTIFY_ACK_DELTA: u32 = 1024;

/// Configuration for an out-of-process [`FsdSupervisor`].
#[derive(Clone, Debug)]
pub struct FsdSupervisorConfig {
    /// Path for the `0600` Unix stream control socket (e.g. `<run_dir>/fsd-sup.sock`).
    pub socket_path: PathBuf,
    /// Shared folder configuration (`share_path`, `fsd_bin`, `writable`, `project`, `noflush`,
    /// `quarantine`, `cache_ms`, `tag`).
    pub fs: FsConfig,
}

/// Pre-bound out-of-process `FsdSupervisor` ready to enter Landlock/seccomp while
/// still single-threaded before calling [`Self::start`] or [`Self::start_single_session`].
pub struct BoundFsdSupervisor {
    socket_path: PathBuf,
    stop_pipe: Arc<PipePair>,
    spawn_count: Arc<AtomicU64>,
    current_fsd_pid: Arc<AtomicI32>,
    vmm_connected: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    #[cfg(test)]
    active_ctrl_shm: Arc<Mutex<Option<Arc<CtrlShmRegion>>>>,
    loop_state: SupervisorLoop,
}

impl BoundFsdSupervisor {
    /// Validates `cfg.socket_path`, canonicalizes `cfg.fs.share_path`, resolves the
    /// `guesthouse-fsd` spawn specification, and binds the `0600` Unix stream listener
    /// with **zero background threads spawned**.
    pub fn bind(cfg: FsdSupervisorConfig) -> io::Result<Self> {
        reject_symlink_socket_path(&cfg.socket_path, true)?;

        let cache_ms = cfg.fs.cache_ms.min(GHFS_MAX_CACHE_MS);
        let canonical_share = if cfg.fs.share_path.as_os_str().is_empty() {
            None
        } else {
            // A Linux launcher that supplied a share must not silently get a dry
            // session if the confined supervisor can no longer open that directory.
            #[cfg(target_os = "linux")]
            {
                Some(canonicalize_share_path(&cfg.fs.share_path)?)
            }
            #[cfg(target_os = "macos")]
            {
                canonicalize_share_path(&cfg.fs.share_path).ok()
            }
        };
        let spawn_spec = resolve_spawn_spec(&cfg.fs, canonical_share.as_deref(), cache_ms)?;

        let listener = UnixStreamListener::bind(cfg.socket_path.clone())?;
        let _ = set_sock_nosigpipe(listener.as_raw_fd());

        let stop_pipe = Arc::new(PipePair::new()?);
        let inval_pipe = Arc::new(PipePair::new()?);
        let inval_queue = Arc::new(Mutex::new(InvalQueue::default()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let current_fsd_pid = Arc::new(AtomicI32::new(0));
        let vmm_connected = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let fatal_ctrunc = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let active_ctrl_shm = Arc::new(Mutex::new(None));

        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        kq.add_read(listener.as_raw_fd(), TAG_LISTENER)?;
        kq.add_read(inval_pipe.read_fd(), TAG_INVAL)?;

        let loop_state = SupervisorLoop {
            kq,
            listener,
            stop_pipe: Arc::clone(&stop_pipe),
            inval_pipe,
            inval_queue,
            canonical_share,
            project: cfg.fs.project,
            spawn_spec,
            spawn_count: Arc::clone(&spawn_count),
            current_fsd_pid: Arc::clone(&current_fsd_pid),
            vmm_connected: Arc::clone(&vmm_connected),
            fatal_ctrunc: Arc::clone(&fatal_ctrunc),
            #[cfg(test)]
            active_ctrl_shm: Arc::clone(&active_ctrl_shm),
            limiter: RestartLimiter::new(),
            exit_on_session_end: false,
            should_exit: false,
            active: None,
            inval_batch: Vec::with_capacity(64),
        };

        Ok(Self {
            socket_path: cfg.socket_path,
            stop_pipe,
            spawn_count,
            current_fsd_pid,
            vmm_connected,
            finished,
            fatal_ctrunc,
            #[cfg(test)]
            active_ctrl_shm,
            loop_state,
        })
    }

    /// Returns a thread-safe closure that wakes and stops the supervisor cleanly.
    pub fn stop_notifier(&self) -> impl Fn() + Send + Sync + 'static {
        let pipe = Arc::clone(&self.stop_pipe);
        move || pipe.kick()
    }

    /// Spawns the background supervisor thread keeping the listener active across sessions.
    pub fn start(self) -> io::Result<FsdSupervisor> {
        self.start_inner(false)
    }

    /// Spawns the background supervisor thread with single-session exit enabled.
    pub fn start_single_session(self) -> io::Result<FsdSupervisor> {
        self.start_inner(true)
    }

    fn start_inner(mut self, exit_on_session_end: bool) -> io::Result<FsdSupervisor> {
        self.loop_state.exit_on_session_end = exit_on_session_end;
        let loop_state = self.loop_state;
        let worker_finished = Arc::clone(&self.finished);
        let worker = thread::Builder::new().name("kosm-fs-sup".to_owned()).spawn(move || {
            loop_state.run();
            worker_finished.store(true, Ordering::Release);
        })?;

        Ok(FsdSupervisor {
            socket_path: self.socket_path,
            stop_pipe: self.stop_pipe,
            spawn_count: self.spawn_count,
            current_fsd_pid: self.current_fsd_pid,
            vmm_connected: self.vmm_connected,
            finished: self.finished,
            fatal_ctrunc: self.fatal_ctrunc,
            #[cfg(test)]
            active_ctrl_shm: self.active_ctrl_shm,
            worker: Some(worker),
        })
    }
}

/// Out-of-process `guesthouse-fsd` & `FSEvents` supervisor running in an unconfined host
/// process (e.g. `guesthouse-agent`) while `guesthouse-vmm` runs inside strict Seatbelt.
pub struct FsdSupervisor {
    socket_path: PathBuf,
    stop_pipe: Arc<PipePair>,
    spawn_count: Arc<AtomicU64>,
    current_fsd_pid: Arc<AtomicI32>,
    vmm_connected: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    #[cfg(test)]
    active_ctrl_shm: Arc<Mutex<Option<Arc<CtrlShmRegion>>>>,
    worker: Option<JoinHandle<()>>,
}

impl FsdSupervisor {
    /// Starts the supervisor thread, binds its race-free `0600` Unix stream listener on
    /// `cfg.socket_path`, and prepares the `guesthouse-fsd` spawn specification.
    ///
    /// Keeps accepting new VMM sessions after a disconnect until dropped (use
    /// [`Self::start_single_session`] for one-VM helper processes that should exit as soon
    /// as their authenticated VMM session disconnects).
    pub fn start(cfg: FsdSupervisorConfig) -> io::Result<Self> {
        Self::start_inner(cfg, false)
    }

    /// Starts the supervisor with single-session exit enabled: as soon as an authenticated
    /// VMM session (that completed `HELLO`) disconnects, or if `MSG_CTRUNC` occurs, the
    /// supervisor loop terminates immediately, reaps `guesthouse-fsd`, and unlinks
    /// `cfg.socket_path`. On Linux the launcher can supply the canonical share
    /// and explicit fsd executable before restricting filesystem access.
    pub fn start_single_session(cfg: FsdSupervisorConfig) -> io::Result<Self> {
        Self::start_inner(cfg, true)
    }

    fn start_inner(cfg: FsdSupervisorConfig, exit_on_session_end: bool) -> io::Result<Self> {
        BoundFsdSupervisor::bind(cfg)?.start_inner(exit_on_session_end)
    }

    /// Returns a thread-safe closure that wakes and stops the supervisor cleanly.
    pub fn stop_notifier(&self) -> impl Fn() + Send + Sync + 'static {
        let pipe = Arc::clone(&self.stop_pipe);
        move || pipe.kick()
    }

    /// Returns a flag that stays `true` while an authenticated VMM session is connected.
    pub fn vmm_connected_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.vmm_connected)
    }

    /// Blocks until the supervisor thread exits (via `stop_notifier`, single-session
    /// disconnect, or fatal `MSG_CTRUNC`). Returns `Err(InvalidData)` if terminated by
    /// `MSG_CTRUNC`.
    pub fn wait(mut self) -> io::Result<()> {
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if self.fatal_ctrunc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SCM_RIGHTS MSG_CTRUNC: terminating fs-supervisor",
            ));
        }
        Ok(())
    }

    /// Returns `true` once the supervisor loop has exited and unlinked its control socket.
    #[inline]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Returns `true` if the supervisor terminated because a peer triggered `MSG_CTRUNC`.
    #[inline]
    pub fn exited_due_to_ctrunc(&self) -> bool {
        self.fatal_ctrunc.load(Ordering::Acquire)
    }

    /// Path of the bound supervisor Unix control socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Total number of `guesthouse-fsd` children spawned by this supervisor.
    #[inline]
    pub fn spawn_count(&self) -> u64 {
        self.spawn_count.load(Ordering::Acquire)
    }

    /// PID of the currently running `guesthouse-fsd` child (`0` when none is running).
    #[inline]
    pub fn current_fsd_pid(&self) -> i32 {
        self.current_fsd_pid.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn ctrl_shm_notify_consumed(&self) -> u64 {
        self.active_ctrl_shm
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.hdr().notify_consumed.load(Ordering::Acquire)))
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(super) fn ctrl_shm_host_epoch(&self) -> u64 {
        self.active_ctrl_shm
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.hdr().host_epoch.load(Ordering::Acquire)))
            .unwrap_or(0)
    }
}

impl Drop for FsdSupervisor {
    fn drop(&mut self) {
        self.stop_pipe.kick();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct QueuedReply {
    msg: SupRepMsg,
    fds: Option<[OwnedFd; 2]>,
}

struct ActiveSession {
    sock: OwnedFd,
    rx_buf: [u8; SUP_MSG_BYTES],
    rx_used: usize,
    rx_fds: Vec<OwnedFd>,
    tx_queue: VecDeque<QueuedReply>,
    tx_write_armed: bool,
    hello_done: bool,
    shm_fd: Option<OwnedFd>,
    ctrl_shm: Option<Arc<CtrlShmRegion>>,
    watcher: Option<FsEventWatcher>,
    child: Option<FsdProcess>,
    spawn_epoch: u64,
    inval_prod: u64,
    respawn_at: Option<Instant>,
    pending_overflow_inval: bool,
}

impl ActiveSession {
    fn new(sock: OwnedFd) -> Self {
        Self {
            sock,
            rx_buf: [0u8; SUP_MSG_BYTES],
            rx_used: 0,
            rx_fds: Vec::new(),
            tx_queue: VecDeque::with_capacity(64),
            tx_write_armed: false,
            hello_done: false,
            shm_fd: None,
            ctrl_shm: None,
            watcher: None,
            child: None,
            spawn_epoch: 0,
            inval_prod: 0,
            respawn_at: None,
            pending_overflow_inval: false,
        }
    }
}

struct SupervisorLoop {
    kq: Poller,
    listener: UnixStreamListener,
    stop_pipe: Arc<PipePair>,
    inval_pipe: Arc<PipePair>,
    inval_queue: Arc<Mutex<InvalQueue>>,
    canonical_share: Option<PathBuf>,
    project: bool,
    spawn_spec: Option<FsdSpawnSpec>,
    spawn_count: Arc<AtomicU64>,
    current_fsd_pid: Arc<AtomicI32>,
    vmm_connected: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    #[cfg(test)]
    active_ctrl_shm: Arc<Mutex<Option<Arc<CtrlShmRegion>>>>,
    limiter: RestartLimiter,
    exit_on_session_end: bool,
    should_exit: bool,
    active: Option<ActiveSession>,
    inval_batch: Vec<InvalEvent>,
}

impl SupervisorLoop {
    fn run(mut self) {
        let mut events = [crate::os_poll::Event::default(); 16];

        loop {
            let wait_budget = self.next_respawn_timeout();
            if self.should_exit {
                break;
            }

            let n = match self.kq.wait_deadline(&mut events, wait_budget) {
                Ok(n) => n,
                Err(_) => break,
            };

            for ev in &events[..n] {
                match ev.tag {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        self.should_exit = true;
                        break;
                    }
                    TAG_LISTENER => self.accept_clients(),
                    TAG_INVAL => {
                        self.inval_pipe.drain();
                        self.drain_inval_queue();
                    }
                    TAG_CLIENT => {
                        let is_cur = self
                            .active
                            .as_ref()
                            .is_some_and(|s| s.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.read_client_requests();
                        }
                    }
                    TAG_CLIENT_WR => {
                        let is_cur = self
                            .active
                            .as_ref()
                            .is_some_and(|s| s.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.flush_client_tx();
                        }
                    }
                    _ => {}
                }
                if self.should_exit {
                    break;
                }
            }

            if self.should_exit {
                break;
            }
        }

        // Clean shutdown: stop watcher, reap child, drop client, then listener unlinks socket.
        self.teardown_active_session();
    }

    fn next_respawn_timeout(&mut self) -> Option<Duration> {
        let deadline = self.active.as_ref().and_then(|s| s.respawn_at)?;
        let now = Instant::now();
        if now >= deadline {
            self.handle_respawn_timer(now);
            self.active
                .as_ref()
                .and_then(|s| s.respawn_at)
                .map(|d| d.saturating_duration_since(Instant::now()))
        } else {
            Some(deadline.saturating_duration_since(now))
        }
    }

    fn accept_clients(&mut self) {
        while let Ok(Some(peer_fd)) = self.listener.accept_nonblocking() {
            if self.active.is_some() {
                // Single active VMM client connection at a time: reject additional peers.
                drop(peer_fd);
                continue;
            }
            if set_sock_nosigpipe(peer_fd.as_raw_fd()).is_err()
                || self.kq.add_read(peer_fd.as_raw_fd(), TAG_CLIENT).is_err()
            {
                drop(peer_fd);
                continue;
            }
            self.active = Some(ActiveSession::new(peer_fd));
        }
    }

    fn read_client_requests(&mut self) {
        loop {
            let Some(ref mut sess) = self.active else {
                return;
            };
            let dst = &mut sess.rx_buf[sess.rx_used..];
            match recv_msg_with_fds(sess.sock.as_raw_fd(), dst, 1) {
                Ok(RecvMsgOutcome::WouldBlock) => return,
                Ok(RecvMsgOutcome::FatalCtrunc) => {
                    self.fatal_ctrunc.store(true, Ordering::Release);
                    self.should_exit = true;
                    self.teardown_active_session();
                    return;
                }
                Ok(RecvMsgOutcome::Eof) | Err(_) => {
                    self.teardown_active_session();
                    return;
                }
                Ok(RecvMsgOutcome::Data { bytes, fds }) => {
                    sess.rx_used += bytes;
                    sess.rx_fds.extend(fds);
                    if sess.rx_fds.len() > 1 {
                        self.teardown_active_session();
                        return;
                    }
                    if sess.rx_used == SUP_MSG_BYTES {
                        let req = SupReqMsg::from_bytes(&sess.rx_buf);
                        let req_fds = std::mem::take(&mut sess.rx_fds);
                        sess.rx_used = 0;
                        if !self.handle_client_req(req, req_fds) {
                            self.teardown_active_session();
                            return;
                        }
                    }
                }
            }
        }
    }

    fn handle_client_req(&mut self, req: SupReqMsg, req_fds: Vec<OwnedFd>) -> bool {
        if !req.has_valid_header() {
            return false;
        }
        match req.op {
            SUP_REQ_HELLO => self.handle_hello(req, req_fds),
            SUP_REQ_RESPAWN => {
                if !req_fds.is_empty() {
                    return false;
                }
                self.handle_respawn_req(req.arg0)
            }
            SUP_REQ_NOTIFY_ACK => {
                if !req_fds.is_empty() {
                    return false;
                }
                self.handle_notify_ack(req)
            }
            _ => false,
        }
    }

    fn handle_hello(&mut self, req: SupReqMsg, mut req_fds: Vec<OwnedFd>) -> bool {
        let Some(ref mut sess) = self.active else {
            return false;
        };
        if sess.hello_done || req_fds.len() != 1 || req.arg0 != KOSM_BUS_BAR4_FS_SIZE {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::EINVAL).to_bytes(), &[]);
            return false;
        }
        let raw_shm = req_fds.pop().expect("len == 1");
        if validate_pshm_fd(raw_shm.as_raw_fd(), KOSM_BUS_BAR4_FS_SIZE).is_err() {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::EINVAL).to_bytes(), &[]);
            return false;
        }
        let Ok(shm_fd) = move_fd_above(raw_shm, GHFS_CTRL_FD + 1) else {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::EMFILE).to_bytes(), &[]);
            return false;
        };

        // Rate-limit every HELLO-triggered spawn through the supervisor-wide RestartLimiter
        // (persisted across sessions) so rapid disconnect/HELLO loops cannot bypass backoff.
        let spawn_now = if self.spawn_spec.is_some() {
            let now = Instant::now();
            match self.limiter.check_hello_spawn(now) {
                RestartDecision::Now => Some(now),
                RestartDecision::Backoff(_) => {
                    let _ = send_msg_with_fds(
                        sess.sock.as_raw_fd(),
                        &SupRepMsg::error(libc::EAGAIN).to_bytes(),
                        &[],
                    );
                    return false;
                }
                RestartDecision::Throttled(_) => {
                    let _ = send_msg_with_fds(
                        sess.sock.as_raw_fd(),
                        &SupRepMsg::error(libc::EBUSY).to_bytes(),
                        &[],
                    );
                    return false;
                }
            }
        } else {
            None
        };

        let Ok(ctrl_shm) = CtrlShmRegion::create() else {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::ENOMEM).to_bytes(), &[]);
            return false;
        };
        let ctrl_shm = Arc::new(ctrl_shm);
        let shm_raw = shm_fd.as_raw_fd();
        let ctrl_raw = ctrl_shm.as_raw_fd();

        let Some(ref spec) = self.spawn_spec else {
            sess.hello_done = true;
            self.vmm_connected.store(true, Ordering::Release);
            sess.shm_fd = Some(shm_fd);
            sess.ctrl_shm = Some(Arc::clone(&ctrl_shm));
            #[cfg(test)]
            if let Ok(mut g) = self.active_ctrl_shm.lock() {
                *g = Some(Arc::clone(&ctrl_shm));
            }
            sess.tx_queue.push_back(QueuedReply { msg: SupRepMsg::dry(), fds: None });
            self.flush_client_tx();
            return true;
        };

        self.limiter.record_spawn(spawn_now.expect("checked when spawn_spec is Some"));
        let child = match FsdChild::spawn(spec, shm_raw, ctrl_raw) {
            Ok(c) => c,
            Err(err) => {
                let code = err.raw_os_error().unwrap_or(libc::EIO);
                let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(code).to_bytes(), &[]);
                return false;
            }
        };

        sess.hello_done = true;
        self.vmm_connected.store(true, Ordering::Release);
        sess.shm_fd = Some(shm_fd);
        sess.ctrl_shm = Some(Arc::clone(&ctrl_shm));
        #[cfg(test)]
        if let Ok(mut g) = self.active_ctrl_shm.lock() {
            *g = Some(Arc::clone(&ctrl_shm));
        }
        let (proc, req_tx, rep_rx) = child.into_process_and_pipes();
        let pid = proc.pid();
        sess.spawn_epoch = 1;
        sess.child = Some(proc);
        self.current_fsd_pid.store(pid, Ordering::Release);
        self.spawn_count.fetch_add(1, Ordering::AcqRel);

        // Start FSEvents watcher feeding supervisor-private CtrlShmRegion.
        sess.watcher = self.canonical_share.as_deref().and_then(|root| {
            FsEventWatcher::start(
                root,
                self.project,
                Arc::clone(&ctrl_shm),
                Arc::clone(&self.inval_queue),
                Arc::clone(&self.inval_pipe),
            )
        });

        sess.tx_queue.push_back(QueuedReply {
            msg: SupRepMsg::spawned(sess.spawn_epoch, pid),
            fds: Some([req_tx, rep_rx]),
        });
        self.flush_client_tx();
        true
    }

    fn handle_respawn_req(&mut self, reason: u64) -> bool {
        let is_reset = match reason {
            RESPAWN_REASON_CRASH => false,
            RESPAWN_REASON_RESET => true,
            _ => return false,
        };
        let Some(ref mut sess) = self.active else {
            return false;
        };
        if !sess.hello_done {
            return false;
        }
        if self.spawn_spec.is_none() {
            if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                sess.tx_queue.push_back(QueuedReply { msg: SupRepMsg::dry(), fds: None });
            }
            self.flush_client_tx();
            return true;
        }

        if let Some(old_proc) = sess.child.take() {
            self.current_fsd_pid.store(0, Ordering::Release);
            let uptime = old_proc.started_at.elapsed();
            self.limiter.note_uptime(uptime);
            old_proc.terminate_and_reap();
        }

        // Reset CtrlShmRegion counters and advance host_epoch before spawning the replacement.
        if let Some(ref ctrl) = sess.ctrl_shm {
            ctrl.reset_for_restart();
            ctrl.hdr().host_epoch.fetch_add(1, Ordering::Release);
        }
        sess.inval_prod = 0;
        sess.pending_overflow_inval = false;
        let respawn_already_armed = sess.respawn_at.is_some();
        self.clear_inval_queue();

        // Coalesce concurrent resets while a backoff respawn timer is already armed.
        if respawn_already_armed {
            return true;
        }

        let now = Instant::now();
        match self.limiter.schedule_restart(now, is_reset) {
            RestartDecision::Now => self.spawn_replacement(now),
            RestartDecision::Backoff(delay) => {
                if let Some(ref mut sess) = self.active {
                    sess.respawn_at = Some(now + delay);
                }
            }
            RestartDecision::Throttled(wait) => {
                let retry_ms = wait.as_millis().clamp(1, u64::MAX as u128) as u64;
                if let Some(ref mut sess) = self.active
                    && sess.tx_queue.len() < SUP_TX_QUEUE_CAP
                {
                    sess.tx_queue.push_back(QueuedReply {
                        msg: SupRepMsg::throttled(sess.spawn_epoch, retry_ms),
                        fds: None,
                    });
                }
                self.flush_client_tx();
            }
        }
        true
    }

    fn handle_respawn_timer(&mut self, now: Instant) {
        let Some(ref mut sess) = self.active else {
            return;
        };
        sess.respawn_at = None;
        if let Some(wait) = self.limiter.throttle_remaining(now) {
            let retry_ms = wait.as_millis().clamp(1, u64::MAX as u128) as u64;
            if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                sess.tx_queue.push_back(QueuedReply {
                    msg: SupRepMsg::throttled(sess.spawn_epoch, retry_ms),
                    fds: None,
                });
            }
            self.flush_client_tx();
            return;
        }
        self.spawn_replacement(now);
    }

    fn spawn_replacement(&mut self, now: Instant) {
        let Some(ref spec) = self.spawn_spec else {
            return;
        };
        let Some(ref mut sess) = self.active else {
            return;
        };
        let (Some(shm_fd), Some(ctrl_shm)) = (sess.shm_fd.as_ref(), sess.ctrl_shm.as_ref()) else {
            return;
        };

        ctrl_shm.reset_for_restart();
        self.limiter.record_spawn(now);

        match FsdChild::spawn(spec, shm_fd.as_raw_fd(), ctrl_shm.as_raw_fd()) {
            Ok(child) => {
                let (proc, req_tx, rep_rx) = child.into_process_and_pipes();
                let pid = proc.pid();
                sess.spawn_epoch = sess.spawn_epoch.wrapping_add(1).max(1);
                sess.inval_prod = 0;
                sess.child = Some(proc);
                self.current_fsd_pid.store(pid, Ordering::Release);
                self.spawn_count.fetch_add(1, Ordering::AcqRel);

                // Make sure SPAWNED always fits by dropping any stale INVAL_READY tail entries.
                while sess.tx_queue.len() >= SUP_TX_QUEUE_CAP {
                    let _ = sess.tx_queue.pop_back();
                }
                sess.tx_queue.push_back(QueuedReply {
                    msg: SupRepMsg::spawned(sess.spawn_epoch, pid),
                    fds: Some([req_tx, rep_rx]),
                });
                self.flush_client_tx();
                self.drain_inval_queue();
            }
            Err(_) => {
                let retry_now = Instant::now();
                match self.limiter.schedule_restart(retry_now, false) {
                    RestartDecision::Now => {
                        sess.respawn_at = Some(retry_now + Duration::from_millis(50));
                    }
                    RestartDecision::Backoff(delay) => {
                        sess.respawn_at = Some(retry_now + delay);
                    }
                    RestartDecision::Throttled(wait) => {
                        let retry_ms = wait.as_millis().clamp(1, u64::MAX as u128) as u64;
                        if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                            sess.tx_queue.push_back(QueuedReply {
                                msg: SupRepMsg::throttled(sess.spawn_epoch, retry_ms),
                                fds: None,
                            });
                        }
                        self.flush_client_tx();
                    }
                }
            }
        }
    }

    fn handle_notify_ack(&mut self, req: SupReqMsg) -> bool {
        let Some(ref sess) = self.active else {
            return false;
        };
        if !sess.hello_done {
            return false;
        }
        let (credit, dropped, ack_epoch) = req.decode_notify_ack();
        if credit > MAX_NOTIFY_ACK_DELTA || dropped > MAX_NOTIFY_ACK_DELTA {
            return false;
        }
        if sess.child.is_some()
            && ack_epoch == sess.spawn_epoch
            && let Some(ref ctrl) = sess.ctrl_shm
        {
            if credit > 0 {
                ctrl.hdr().notify_consumed.fetch_add(u64::from(credit), Ordering::Release);
            }
            if dropped > 0 {
                ctrl.hdr().notify_dropped.fetch_add(u64::from(dropped), Ordering::Relaxed);
            }
        }
        true
    }

    fn drain_inval_queue(&mut self) {
        let ready =
            self.active.as_ref().is_some_and(|s| s.hello_done && s.child.is_some() && s.ctrl_shm.is_some());
        if !ready {
            return;
        }

        self.inval_batch.clear();
        let mut overflow = false;
        if let Ok(mut q) = self.inval_queue.lock() {
            overflow = q.overflow;
            q.overflow = false;
            while let Some(ev) = q.events.pop_front() {
                self.inval_batch.push(ev);
            }
        }

        if self.inval_batch.is_empty() && !overflow {
            return;
        }

        let Some(ref mut sess) = self.active else {
            self.inval_batch.clear();
            return;
        };
        let Some(ctrl_shm) = sess.ctrl_shm.as_ref().map(Arc::clone) else {
            self.inval_batch.clear();
            return;
        };

        let ghfs_hdr = ctrl_shm.hdr();
        let host_epoch = ghfs_hdr.host_epoch.load(Ordering::Acquire);
        let spawn_epoch = sess.spawn_epoch;
        let mut need_full = overflow || sess.pending_overflow_inval;
        sess.pending_overflow_inval = false;
        let mut queued_any = false;

        for ev in &self.inval_batch {
            let consumed = ghfs_hdr.inval_consumed.load(Ordering::Acquire);
            if sess.inval_prod.wrapping_sub(consumed) >= u64::from(KOSM_FS_INVAL_RING) {
                ghfs_hdr.inval_dropped.fetch_add(1, Ordering::Relaxed);
                need_full = true;
                break;
            }
            if sess.tx_queue.len() + 2 >= SUP_TX_QUEUE_CAP {
                need_full = true;
                break;
            }
            let slot = (sess.inval_prod % u64::from(KOSM_FS_INVAL_RING)) as u16;
            let Some(dst) = ctrl_shm.inval_path_ptr(slot) else {
                need_full = true;
                break;
            };
            let len = ev.path.len();
            if len == 0 || len >= KOSM_FS_INVAL_PATH_MAX as usize {
                need_full = true;
                break;
            }
            // SAFETY: `dst` points to `KOSM_FS_INVAL_PATH_MAX` bytes in supervisor-private
            // `ctrl_shm` (never mapped into guest BAR 4 or sent to `guesthouse-vmm`) and
            // `len + 1 <= 1024`.
            unsafe {
                std::ptr::copy_nonoverlapping(ev.path.as_ptr(), dst, len);
                *dst.add(len) = 0;
            }
            fence(Ordering::Release);
            sess.inval_prod = sess.inval_prod.wrapping_add(1);

            sess.tx_queue.push_back(QueuedReply {
                msg: SupRepMsg::inval_ready(ev.flags, slot, len as u32, spawn_epoch, host_epoch),
                fds: None,
            });
            queued_any = true;
        }
        self.inval_batch.clear();

        if need_full {
            if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                sess.tx_queue.push_back(QueuedReply {
                    msg: SupRepMsg::inval_ready(GHFS_DB_FLAG_FULL_INVAL, 0, 0, spawn_epoch, host_epoch),
                    fds: None,
                });
                queued_any = true;
            } else {
                sess.pending_overflow_inval = true;
            }
        }

        if queued_any {
            self.flush_client_tx();
        }
    }

    fn flush_client_tx(&mut self) {
        let mut disconnect = false;
        let mut need_drain_overflow = false;

        if let Some(ref mut sess) = self.active {
            let sock_fd = sess.sock.as_raw_fd();
            while let Some(front) = sess.tx_queue.front() {
                let bytes = front.msg.to_bytes();
                let raw_fds: [i32; 2];
                let fd_slice: &[i32] = match &front.fds {
                    Some([a, b]) => {
                        raw_fds = [a.as_raw_fd(), b.as_raw_fd()];
                        &raw_fds
                    }
                    None => &[],
                };
                match send_msg_with_fds(sock_fd, &bytes, fd_slice) {
                    Ok(SendMsgOutcome::Sent) => {
                        // Immediately drops supervisor's copies of `[req_tx, rep_rx]` after send.
                        let _ = sess.tx_queue.pop_front();
                    }
                    Ok(SendMsgOutcome::WouldBlock) => break,
                    Ok(SendMsgOutcome::Closed) | Err(_) => {
                        disconnect = true;
                        break;
                    }
                }
            }

            if !disconnect {
                let want_write = !sess.tx_queue.is_empty();
                if want_write && !sess.tx_write_armed {
                    if self.kq.add_write(sock_fd, TAG_CLIENT_WR).is_ok() {
                        sess.tx_write_armed = true;
                    } else {
                        disconnect = true;
                    }
                } else if !want_write && sess.tx_write_armed {
                    self.kq.delete_write(sock_fd);
                    sess.tx_write_armed = false;
                }
                if !want_write && sess.pending_overflow_inval {
                    need_drain_overflow = true;
                }
            }
        }

        if disconnect {
            self.teardown_active_session();
        } else if need_drain_overflow {
            self.drain_inval_queue();
        }
    }

    fn clear_inval_queue(&self) {
        if let Ok(mut q) = self.inval_queue.lock() {
            q.events.clear();
            q.overflow = false;
        }
    }

    fn teardown_active_session(&mut self) {
        let Some(mut sess) = self.active.take() else {
            return;
        };
        let had_hello = sess.hello_done;
        self.vmm_connected.store(false, Ordering::Release);
        // Stop FSEvents first so no GCD callback touches CtrlShmRegion during teardown.
        sess.watcher.take();
        self.kq.delete_read(sess.sock.as_raw_fd());
        if sess.tx_write_armed {
            self.kq.delete_write(sess.sock.as_raw_fd());
        }
        if let Some(child) = sess.child.take() {
            self.current_fsd_pid.store(0, Ordering::Release);
            self.limiter.note_uptime(child.started_at.elapsed());
            child.terminate_and_reap();
        }
        #[cfg(test)]
        if let Ok(mut g) = self.active_ctrl_shm.lock() {
            *g = None;
        }
        self.clear_inval_queue();
        drop(sess);
        if self.exit_on_session_end && had_hello {
            self.should_exit = true;
        }
    }
}
