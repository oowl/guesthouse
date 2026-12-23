// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `AudioHelperServer` hosting CoreAudio playback, authoritative host-private
//! mixer state, and host-gated `<run_dir>/mic.sock` capture ingest so `guesthouse-vmm`
//! performs zero CoreAudio Mach lookups and zero `mic.sock` binds.

use super::helper_proto::{
    ASUP_HELLO_FDS, ASUP_MSG_BYTES, ASUP_REQ_HELLO, ASUP_REQ_MIXER_GET, ASUP_REQ_MIXER_SET, ASUP_REQ_RESET,
    ASUP_REQ_VM_STATE, AsupRepMsg, AsupReqMsg, RecvMsgOutcome, SendMsgOutcome, recv_msg_with_fds,
    reject_symlink_socket_path, resolve_socket_bind_path, send_msg_with_fds, set_sock_nosigpipe,
    validate_pshm_fd,
};
use super::manager::{
    BackendPreference, ManagerRuntime, SILENCE_TIMEOUT_NS, TAG_DB_CAPTURE, TAG_DB_PLAYBACK, TAG_MIC_CLIENT,
    TAG_MIC_LISTENER, TAG_PB_IRQ, TAG_STOP, handle_mic_client_event, handle_mic_listener_event,
};
use super::mic::MicIngest;
use super::render::{AudioShm, MappedAudioShm, MonotonicClock, PlaybackRenderState, clamp_audio_rate};
use crate::os_fd::{validate_doorbell_fd, validate_pipe_fd};
use crate::os_poll::Poller;
use crate::shm::{
    PipePair, UnixStreamListener, drain_doorbell_fd, set_cloexec, set_nonblock, set_nosigpipe,
    write_wake_byte,
};
use crate::{HostCallbacks, RaiseMsixHandler};
use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_CAP_CAPTURE, KOSM_AUDIO_DEFAULT_CHANNELS, KOSM_AUDIO_DEFAULT_RATE, KOSM_AUDIO_MAX_VOLUME,
    KOSM_BUS_BAR4_AUDIO_SIZE, KOSM_BUS_MSIX_AUDIO_CAPTURE, KOSM_BUS_MSIX_AUDIO_PLAYBACK,
};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

const TAG_HELPER_LISTENER: usize = 8;
const TAG_HELPER_CLIENT: usize = 9;
const TAG_HELPER_CLIENT_WR: usize = 10;

const MAX_TX_QUEUE: usize = 64;

/// Configuration for an out-of-process [`AudioHelperServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioHelperConfig {
    /// Path for the `0600` Unix control socket (e.g. `<run_dir>/audio-sup.sock`).
    pub socket_path: PathBuf,
    /// Optional path for the host-private microphone socket (e.g. `<run_dir>/mic.sock`).
    /// Bound only when `enable_capture == true`.
    pub mic_socket_path: Option<PathBuf>,
    pub sample_rate: u32,
    pub channels: u16,
    pub initial_volume: u8,
    pub initial_muted: bool,
    pub enable_capture: bool,
}

/// Clonable shutdown handle for a [`BoundAudioHelper`] running via [`BoundAudioHelper::run`].
#[derive(Clone)]
pub struct AudioHelperStop {
    stop_pipe: Arc<PipePair>,
}

impl AudioHelperStop {
    /// Requests clean shutdown of the running audio helper loop.
    pub fn stop(&self) {
        self.stop_pipe.kick();
    }
}

/// Pre-bound audio helper with `audio-sup.sock` (and optional `mic.sock`) already created and
/// listening before Seatbelt confinement is entered.
///
/// Typical Seatbelt lifecycle in `guesthouse-kosm-helper audio-helper`:
/// 1. `let bound = AudioHelperServer::bind(cfg)?;`
/// 2. Enter `plans::audio_helper` Seatbelt (no `file-write-create` required).
/// 3. `bound.run()?;`
pub struct BoundAudioHelper {
    cfg: AudioHelperConfig,
    kq: Poller,
    listener: UnixStreamListener,
    mic_ingest: Option<MicIngest>,
    stop_pipe: Arc<PipePair>,
    vmm_connected: Arc<AtomicBool>,
    mic_connected: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    backend_pref: BackendPreference,
    silence_timeout_ns: u64,
}

impl BoundAudioHelper {
    /// Path of the bound `audio-sup.sock` control socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.cfg.socket_path
    }

    /// Path of the bound `mic.sock` socket, if capture ingest was enabled and bound.
    #[inline]
    pub fn mic_socket_path(&self) -> Option<&Path> {
        self.mic_ingest.as_ref().map(MicIngest::path)
    }

    /// Returns a handle that can stop [`BoundAudioHelper::run`] from another thread or signal
    /// handler.
    pub fn stop_handle(&self) -> AudioHelperStop {
        AudioHelperStop { stop_pipe: Arc::clone(&self.stop_pipe) }
    }

    /// Returns a flag that stays `true` while an authenticated VMM client is connected.
    pub fn vmm_connected_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.vmm_connected)
    }

    #[cfg(test)]
    pub(super) fn with_backend(mut self, pref: BackendPreference) -> Self {
        self.backend_pref = pref;
        self
    }

    #[cfg(test)]
    pub(super) fn with_silence_timeout_ns(mut self, ns: u64) -> Self {
        self.silence_timeout_ns = ns;
        self
    }

    /// Runs the audio helper event loop synchronously on the current thread.
    ///
    /// Returns cleanly once [`AudioHelperStop::stop`] is called or after an authenticated VMM
    /// session (that completed `HELLO`) disconnects. Returns `Err(InvalidData)` and terminates
    /// immediately if `MSG_CTRUNC` is observed on the control socket. On return, all sockets
    /// are unlinked and CoreAudio is stopped and disposed.
    pub fn run(self) -> io::Result<()> {
        let finished = Arc::clone(&self.finished);
        let fatal_ctrunc = Arc::clone(&self.fatal_ctrunc);
        let loop_state = HelperLoop::from_bound(self, true);
        loop_state.run();
        finished.store(true, Ordering::Release);
        if fatal_ctrunc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SCM_RIGHTS MSG_CTRUNC: terminating audio helper",
            ));
        }
        Ok(())
    }

    /// Spawns the audio helper event loop on a dedicated background thread (`kosm-audio-hlp`)
    /// that keeps accepting VMM sessions cleanly until the returned [`AudioHelperServer`] is
    /// dropped (or terminates immediately on fatal `MSG_CTRUNC`).
    pub fn spawn(self) -> io::Result<AudioHelperServer> {
        let socket_path = self.cfg.socket_path.clone();
        let mic_socket_path = self.mic_ingest.as_ref().map(|m| m.path().to_path_buf());
        let stop_pipe = Arc::clone(&self.stop_pipe);
        let vmm_connected = Arc::clone(&self.vmm_connected);
        let mic_connected = Arc::clone(&self.mic_connected);
        let finished = Arc::clone(&self.finished);
        let fatal_ctrunc = Arc::clone(&self.fatal_ctrunc);

        let worker_finished = Arc::clone(&finished);
        let worker = thread::Builder::new().name("kosm-audio-hlp".to_owned()).spawn(move || {
            HelperLoop::from_bound(self, false).run();
            worker_finished.store(true, Ordering::Release);
        })?;

        Ok(AudioHelperServer {
            socket_path,
            mic_socket_path,
            stop_pipe,
            vmm_connected,
            mic_connected,
            finished,
            fatal_ctrunc,
            worker: Some(worker),
        })
    }
}

/// Out-of-process Kosm-Audio helper running CoreAudio + `mic.sock` on a background thread.
pub struct AudioHelperServer {
    socket_path: PathBuf,
    mic_socket_path: Option<PathBuf>,
    stop_pipe: Arc<PipePair>,
    vmm_connected: Arc<AtomicBool>,
    mic_connected: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioHelperServer {
    /// Binds `cfg.socket_path` (and `cfg.mic_socket_path` when `cfg.enable_capture == true`)
    /// with race-free `0600` sibling-temp rename and returns a [`BoundAudioHelper`] ready to
    /// enter Seatbelt before calling [`BoundAudioHelper::run`].
    pub fn bind(cfg: AudioHelperConfig) -> io::Result<BoundAudioHelper> {
        let bind_path = resolve_socket_bind_path(&cfg.socket_path);
        reject_symlink_socket_path(&bind_path, "audio helper socket", true)?;

        let listener = UnixStreamListener::bind(bind_path)?;
        set_sock_nosigpipe(listener.as_raw_fd())?;

        let mic_ingest = if cfg.enable_capture {
            match cfg.mic_socket_path {
                Some(ref mic_path) if !mic_path.as_os_str().is_empty() => {
                    Some(MicIngest::bind(mic_path.clone())?)
                }
                _ => None,
            }
        } else {
            None
        };

        let stop_pipe = Arc::new(PipePair::new()?);
        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        kq.add_read(listener.as_raw_fd(), TAG_HELPER_LISTENER)?;
        if let Some(ref mic) = mic_ingest {
            kq.add_read(mic.listener_fd(), TAG_MIC_LISTENER)?;
        }

        Ok(BoundAudioHelper {
            cfg,
            kq,
            listener,
            mic_ingest,
            stop_pipe,
            vmm_connected: Arc::new(AtomicBool::new(false)),
            mic_connected: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
            fatal_ctrunc: Arc::new(AtomicBool::new(false)),
            backend_pref: BackendPreference::default(),
            silence_timeout_ns: SILENCE_TIMEOUT_NS,
        })
    }

    /// Binds sockets and spawns the background audio helper thread immediately.
    pub fn start(cfg: AudioHelperConfig) -> io::Result<Self> {
        Self::bind(cfg)?.spawn()
    }

    #[cfg(test)]
    pub(super) fn start_with_backend(
        cfg: AudioHelperConfig,
        backend_pref: BackendPreference,
        silence_timeout_ns: u64,
    ) -> io::Result<Self> {
        Self::bind(cfg)?.with_backend(backend_pref).with_silence_timeout_ns(silence_timeout_ns).spawn()
    }

    /// Path of the bound `audio-sup.sock` control socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Path of the bound `mic.sock` socket, if enabled.
    #[inline]
    pub fn mic_socket_path(&self) -> Option<&Path> {
        self.mic_socket_path.as_deref()
    }

    /// Whether an authenticated VMM client has completed `HELLO` and is currently connected.
    #[inline]
    pub fn is_vmm_connected(&self) -> bool {
        self.vmm_connected.load(Ordering::Acquire)
    }

    /// Whether an authenticated host viewer currently holds `mic.sock` open.
    #[inline]
    pub fn is_mic_connected(&self) -> bool {
        self.mic_connected.load(Ordering::Acquire)
    }

    /// Whether the audio helper event loop has exited and unlinked its sockets.
    #[inline]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Whether the audio helper terminated because a peer triggered `MSG_CTRUNC`.
    #[inline]
    pub fn exited_due_to_ctrunc(&self) -> bool {
        self.fatal_ctrunc.load(Ordering::Acquire)
    }
}

impl Drop for AudioHelperServer {
    fn drop(&mut self) {
        self.stop_pipe.kick();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveAudio {
    pb_db_rd: OwnedFd,
    cap_db_rd: OwnedFd,
    rt: ManagerRuntime,
}

struct ClientSession {
    sock: OwnedFd,
    rx_buf: [u8; ASUP_MSG_BYTES],
    rx_used: usize,
    rx_fds: Vec<OwnedFd>,
    tx_queue: VecDeque<AsupRepMsg>,
    tx_write_armed: bool,
    active: Option<ActiveAudio>,
}

impl ClientSession {
    fn new(sock: OwnedFd) -> Self {
        Self {
            sock,
            rx_buf: [0u8; ASUP_MSG_BYTES],
            rx_used: 0,
            rx_fds: Vec::new(),
            tx_queue: VecDeque::with_capacity(8),
            tx_write_armed: false,
            active: None,
        }
    }
}

struct HelperLoop {
    cfg: AudioHelperConfig,
    kq: Poller,
    listener: UnixStreamListener,
    mic_ingest: Option<MicIngest>,
    stop_pipe: Arc<PipePair>,
    vmm_connected: Arc<AtomicBool>,
    mic_connected: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    backend_pref: BackendPreference,
    silence_timeout_ns: u64,
    exit_on_vmm_disconnect: bool,
    client: Option<ClientSession>,
}

impl HelperLoop {
    fn from_bound(bound: BoundAudioHelper, exit_on_vmm_disconnect: bool) -> Self {
        Self {
            cfg: bound.cfg,
            kq: bound.kq,
            listener: bound.listener,
            mic_ingest: bound.mic_ingest,
            stop_pipe: bound.stop_pipe,
            vmm_connected: bound.vmm_connected,
            mic_connected: bound.mic_connected,
            fatal_ctrunc: bound.fatal_ctrunc,
            backend_pref: bound.backend_pref,
            silence_timeout_ns: bound.silence_timeout_ns,
            exit_on_vmm_disconnect,
            client: None,
        }
    }

    fn run(mut self) {
        let mut events = [crate::os_poll::Event::default(); 16];

        loop {
            let timeout =
                self.client.as_ref().and_then(|c| c.active.as_ref()).and_then(|a| a.rt.next_timeout());
            let Ok(n) = self.kq.wait(&mut events, timeout) else {
                break;
            };

            let mut should_stop = false;
            let mut saw_pb_db = false;
            let mut saw_cap_db = false;
            let mut saw_pb_irq = false;
            let mut db_eof = false;

            for ev in &events[..n] {
                match ev.tag {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        should_stop = true;
                        break;
                    }
                    TAG_HELPER_LISTENER => self.accept_vmm_clients(),
                    TAG_HELPER_CLIENT => {
                        let is_cur = self
                            .client
                            .as_ref()
                            .is_some_and(|c| c.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                        if is_cur && self.read_client_requests() {
                            should_stop = true;
                            break;
                        }
                    }
                    TAG_HELPER_CLIENT_WR => {
                        let is_cur = self
                            .client
                            .as_ref()
                            .is_some_and(|c| c.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                        if is_cur && self.flush_client_tx() {
                            should_stop = true;
                            break;
                        }
                    }
                    TAG_MIC_LISTENER => {
                        if let Some(ref mut mic) = self.mic_ingest {
                            handle_mic_listener_event(&self.kq, mic);
                            self.mic_connected.store(mic.is_host_connected(), Ordering::Release);
                        }
                    }
                    TAG_MIC_CLIENT => {
                        if let Some(ref mut mic) = self.mic_ingest {
                            handle_mic_client_event(ev.ident, mic);
                            self.mic_connected.store(mic.is_host_connected(), Ordering::Release);
                        }
                    }
                    TAG_DB_PLAYBACK => {
                        if let Some(active) = self.client.as_ref().and_then(|c| c.active.as_ref())
                            && active.pb_db_rd.as_raw_fd() as libc::uintptr_t == ev.ident
                        {
                            let (_, eof) = drain_doorbell_fd(active.pb_db_rd.as_raw_fd());
                            if eof {
                                db_eof = true;
                            } else {
                                saw_pb_db = true;
                            }
                        }
                    }
                    TAG_DB_CAPTURE => {
                        if let Some(active) = self.client.as_ref().and_then(|c| c.active.as_ref())
                            && active.cap_db_rd.as_raw_fd() as libc::uintptr_t == ev.ident
                        {
                            let (_, eof) = drain_doorbell_fd(active.cap_db_rd.as_raw_fd());
                            if eof {
                                db_eof = true;
                            } else {
                                saw_cap_db = true;
                            }
                        }
                    }
                    TAG_PB_IRQ => {
                        if let Some(active) = self.client.as_ref().and_then(|c| c.active.as_ref())
                            && active.rt.render_state.pb_irq_pipe.read_fd() as libc::uintptr_t == ev.ident
                        {
                            active.rt.render_state.pb_irq_pipe.drain();
                            saw_pb_irq = true;
                        }
                    }
                    _ => {}
                }
            }

            if should_stop {
                break;
            }

            if db_eof {
                let had_hello = self.teardown_client();
                if self.exit_on_vmm_disconnect && had_hello {
                    break;
                }
                continue;
            }

            if let Some(active) = self.client.as_mut().and_then(|c| c.active.as_mut()) {
                if saw_pb_irq && active.rt.render_state.take_playback_irq_pending() {
                    active.rt.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_AUDIO_PLAYBACK));
                }
                if saw_pb_db {
                    active.rt.handle_playback_doorbell();
                }
                if saw_cap_db {
                    active.rt.handle_capture_doorbell();
                }
                active.rt.tick_active(self.mic_ingest.as_mut());
            }
        }

        let _ = self.teardown_client();
        self.mic_connected.store(false, Ordering::Release);
    }

    fn accept_vmm_clients(&mut self) {
        while let Ok(Some(peer_fd)) = self.listener.accept_nonblocking() {
            if self.client.is_some() {
                // Single active VMM client connection at a time: close extra peers cleanly.
                drop(peer_fd);
                continue;
            }
            if set_sock_nosigpipe(peer_fd.as_raw_fd()).is_err()
                || self.kq.add_read(peer_fd.as_raw_fd(), TAG_HELPER_CLIENT).is_err()
            {
                drop(peer_fd);
                continue;
            }
            self.client = Some(ClientSession::new(peer_fd));
        }
    }

    /// Reads and dispatches queued RPC frames from the active VMM client.
    /// Returns `true` if `self.exit_on_vmm_disconnect` triggered loop exit.
    fn read_client_requests(&mut self) -> bool {
        loop {
            let Some(ref mut sess) = self.client else {
                return false;
            };
            let max_fds = if sess.active.is_none() { ASUP_HELLO_FDS } else { 0 };
            let dst = &mut sess.rx_buf[sess.rx_used..];
            match recv_msg_with_fds(sess.sock.as_raw_fd(), dst, max_fds) {
                Ok(RecvMsgOutcome::WouldBlock) => return false,
                Ok(RecvMsgOutcome::FatalCtrunc) => {
                    let _ = self.teardown_client();
                    self.fatal_ctrunc.store(true, Ordering::Release);
                    return true;
                }
                Ok(RecvMsgOutcome::Eof) | Err(_) => {
                    let had_hello = self.teardown_client();
                    return self.exit_on_vmm_disconnect && had_hello;
                }
                Ok(RecvMsgOutcome::Data { bytes, fds }) => {
                    sess.rx_used += bytes;
                    sess.rx_fds.extend(fds);
                    if sess.rx_fds.len() > max_fds {
                        let had_hello = self.teardown_client();
                        return self.exit_on_vmm_disconnect && had_hello;
                    }
                    if sess.rx_used == ASUP_MSG_BYTES {
                        let req = AsupReqMsg::from_bytes(&sess.rx_buf);
                        let req_fds = std::mem::take(&mut sess.rx_fds);
                        sess.rx_used = 0;
                        if !self.handle_client_req(req, req_fds) {
                            let had_hello = self.teardown_client();
                            return self.exit_on_vmm_disconnect && had_hello;
                        }
                    }
                }
            }
        }
    }

    fn handle_client_req(&mut self, req: AsupReqMsg, req_fds: Vec<OwnedFd>) -> bool {
        if !req.has_valid_header() {
            self.send_immediate_error(libc::EINVAL);
            return false;
        }
        match req.op {
            ASUP_REQ_HELLO => self.handle_hello(req, req_fds),
            ASUP_REQ_MIXER_GET => {
                if !req_fds.is_empty() {
                    self.send_immediate_error(libc::EINVAL);
                    return false;
                }
                self.handle_mixer_get()
            }
            ASUP_REQ_MIXER_SET => {
                if !req_fds.is_empty() {
                    self.send_immediate_error(libc::EINVAL);
                    return false;
                }
                self.handle_mixer_set(req)
            }
            ASUP_REQ_VM_STATE => {
                if !req_fds.is_empty() {
                    self.send_immediate_error(libc::EINVAL);
                    return false;
                }
                self.handle_vm_state(req)
            }
            ASUP_REQ_RESET => {
                if !req_fds.is_empty() {
                    self.send_immediate_error(libc::EINVAL);
                    return false;
                }
                self.handle_reset()
            }
            _ => {
                self.send_immediate_error(libc::ENOSYS);
                false
            }
        }
    }

    fn handle_hello(&mut self, req: AsupReqMsg, req_fds: Vec<OwnedFd>) -> bool {
        if self.client.as_ref().is_none_or(|c| c.active.is_some()) {
            self.send_immediate_error(libc::EINVAL);
            return false;
        }
        let hello = req.decode_hello();
        if req_fds.len() != ASUP_HELLO_FDS || hello.shm_size != KOSM_BUS_BAR4_AUDIO_SIZE {
            self.send_immediate_error(libc::EINVAL);
            return false;
        }

        let mut iter = req_fds.into_iter();
        let shm_fd = iter.next().expect("shm_fd");
        let pb_db_rd = iter.next().expect("pb_db_rd");
        let cap_db_rd = iter.next().expect("cap_db_rd");
        let irq_wr = iter.next().expect("irq_wr");

        if validate_pshm_fd(shm_fd.as_raw_fd(), KOSM_BUS_BAR4_AUDIO_SIZE).is_err()
            || validate_doorbell_fd(pb_db_rd.as_raw_fd()).is_err()
            || validate_doorbell_fd(cap_db_rd.as_raw_fd()).is_err()
            || validate_pipe_fd(irq_wr.as_raw_fd(), true).is_err()
        {
            self.send_immediate_error(libc::EINVAL);
            return false;
        }

        if set_cloexec(pb_db_rd.as_raw_fd()).is_err()
            || set_nonblock(pb_db_rd.as_raw_fd()).is_err()
            || set_cloexec(cap_db_rd.as_raw_fd()).is_err()
            || set_nonblock(cap_db_rd.as_raw_fd()).is_err()
            || set_cloexec(irq_wr.as_raw_fd()).is_err()
            || set_nonblock(irq_wr.as_raw_fd()).is_err()
            || set_nosigpipe(irq_wr.as_raw_fd()).is_err()
        {
            self.send_immediate_error(libc::EIO);
            return false;
        }

        let Ok(mapped) = MappedAudioShm::from_owned_fd(shm_fd, KOSM_BUS_BAR4_AUDIO_SIZE as usize) else {
            self.send_immediate_error(libc::ENOMEM);
            return false;
        };
        let shm = AudioShm::Mapped(Arc::new(mapped));

        let fallback_rate = clamp_audio_rate(self.cfg.sample_rate, KOSM_AUDIO_DEFAULT_RATE);
        let rate = clamp_audio_rate(hello.sample_rate, fallback_rate);
        let fallback_ch = match self.cfg.channels {
            1 | 2 => self.cfg.channels,
            _ => KOSM_AUDIO_DEFAULT_CHANNELS,
        };
        let channels = match hello.channels {
            1 | 2 => hello.channels,
            _ => fallback_ch,
        };
        // Host config authority: VMM can never escalate capture above host `cfg.enable_capture`.
        let enable_capture = self.cfg.enable_capture && hello.enable_capture;

        let hdr = shm.audio_header();
        hdr.mixer_volume.store(u32::from(hello.initial_volume), Ordering::Release);
        hdr.mixer_muted.store(u32::from(hello.initial_muted), Ordering::Release);
        if !enable_capture {
            let caps = hdr.capabilities.load(Ordering::Acquire) & !KOSM_AUDIO_CAP_CAPTURE;
            hdr.capabilities.store(caps, Ordering::Release);
        }

        let Ok(pb_irq_pipe) = PipePair::new().map(Arc::new) else {
            self.send_immediate_error(libc::EMFILE);
            return false;
        };

        if self.kq.add_read(pb_db_rd.as_raw_fd(), TAG_DB_PLAYBACK).is_err() {
            self.send_immediate_error(libc::EIO);
            return false;
        }
        if self.kq.add_read(cap_db_rd.as_raw_fd(), TAG_DB_CAPTURE).is_err() {
            self.kq.delete_read(pb_db_rd.as_raw_fd());
            self.send_immediate_error(libc::EIO);
            return false;
        }
        if self.kq.add_read(pb_irq_pipe.read_fd(), TAG_PB_IRQ).is_err() {
            self.kq.delete_read(pb_db_rd.as_raw_fd());
            self.kq.delete_read(cap_db_rd.as_raw_fd());
            self.send_immediate_error(libc::EIO);
            return false;
        }

        let irq_wr = Arc::new(irq_wr);
        let irq_wr_cb = Arc::clone(&irq_wr);
        let callbacks = Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
                if vec == u32::from(KOSM_BUS_MSIX_AUDIO_PLAYBACK)
                    || vec == u32::from(KOSM_BUS_MSIX_AUDIO_CAPTURE)
                {
                    write_wake_byte(irq_wr_cb.as_raw_fd(), vec as u8);
                }
            })),
            ..HostCallbacks::default()
        });

        let clock = MonotonicClock::new();
        let now_ns = clock.now_ns();
        let render_state = Arc::new(PlaybackRenderState::new(
            shm.clone(),
            Arc::clone(&callbacks),
            pb_irq_pipe,
            clock,
            rate,
            u32::from(channels),
            hello.initial_volume,
            hello.initial_muted,
        ));
        let rt = ManagerRuntime::new(
            shm,
            callbacks,
            render_state,
            enable_capture,
            self.backend_pref,
            self.silence_timeout_ns,
            now_ns,
        );

        if let Some(ref mut sess) = self.client {
            sess.active = Some(ActiveAudio { pb_db_rd, cap_db_rd, rt });
            self.vmm_connected.store(true, Ordering::Release);
            return self.queue_reply(AsupRepMsg::ok());
        }
        false
    }

    fn handle_mixer_get(&mut self) -> bool {
        let Some(active) = self.client.as_ref().and_then(|c| c.active.as_ref()) else {
            self.send_immediate_error(libc::EINVAL);
            return false;
        };
        let vol =
            active.rt.render_state.mixer_volume.load(Ordering::Acquire).min(KOSM_AUDIO_MAX_VOLUME) as u8;
        let muted = active.rt.render_state.mixer_muted.load(Ordering::Acquire);
        self.queue_reply(AsupRepMsg::mixer_state(vol, muted))
    }

    fn handle_mixer_set(&mut self, req: AsupReqMsg) -> bool {
        let Some(active) = self.client.as_ref().and_then(|c| c.active.as_ref()) else {
            self.send_immediate_error(libc::EINVAL);
            return false;
        };
        let (vol, muted) = req.decode_mixer_set();
        active.rt.render_state.mixer_volume.store(u32::from(vol), Ordering::Release);
        active.rt.render_state.mixer_muted.store(muted, Ordering::Release);
        let hdr = active.rt.shm.audio_header();
        hdr.mixer_volume.store(u32::from(vol), Ordering::Release);
        hdr.mixer_muted.store(u32::from(muted), Ordering::Release);
        self.queue_reply(AsupRepMsg::mixer_state(vol, muted))
    }

    fn handle_vm_state(&mut self, req: AsupReqMsg) -> bool {
        let Some(active) = self.client.as_mut().and_then(|c| c.active.as_mut()) else {
            self.send_immediate_error(libc::EINVAL);
            return false;
        };
        let paused = req.decode_vm_state_paused();
        active.rt.render_state.vm_paused.store(paused, Ordering::Release);
        active.rt.handle_ctrl();
        self.queue_reply(AsupRepMsg::ok())
    }

    fn handle_reset(&mut self) -> bool {
        let Some(active) = self.client.as_mut().and_then(|c| c.active.as_mut()) else {
            self.send_immediate_error(libc::EINVAL);
            return false;
        };
        let hdr = active.rt.shm.audio_header();
        hdr.playback_active.store(0, Ordering::Release);
        hdr.capture_active.store(0, Ordering::Release);
        active.rt.render_state.reset_requested.store(true, Ordering::Release);
        active.rt.handle_ctrl();
        self.queue_reply(AsupRepMsg::ok())
    }

    fn queue_reply(&mut self, rep: AsupRepMsg) -> bool {
        let Some(ref mut sess) = self.client else {
            return false;
        };
        if sess.tx_queue.len() >= MAX_TX_QUEUE {
            return false;
        }
        sess.tx_queue.push_back(rep);
        !self.flush_client_tx() && self.client.is_some()
    }

    fn send_immediate_error(&self, errno: i32) {
        if let Some(ref sess) = self.client {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &AsupRepMsg::error(errno).to_bytes(), &[]);
        }
    }

    /// Flushes queued reply frames. Returns `true` if `exit_on_vmm_disconnect` triggered loop exit.
    fn flush_client_tx(&mut self) -> bool {
        let mut disconnect = false;
        if let Some(ref mut sess) = self.client {
            let sock_fd = sess.sock.as_raw_fd();
            while let Some(front) = sess.tx_queue.front() {
                let bytes = front.to_bytes();
                match send_msg_with_fds(sock_fd, &bytes, &[]) {
                    Ok(SendMsgOutcome::Sent) => {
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
                    if self.kq.add_write(sock_fd, TAG_HELPER_CLIENT_WR).is_ok() {
                        sess.tx_write_armed = true;
                    } else {
                        disconnect = true;
                    }
                } else if !want_write && sess.tx_write_armed {
                    self.kq.delete_write(sock_fd);
                    sess.tx_write_armed = false;
                }
            }
        }
        if disconnect {
            let had_hello = self.teardown_client();
            return self.exit_on_vmm_disconnect && had_hello;
        }
        false
    }

    fn teardown_client(&mut self) -> bool {
        let Some(mut sess) = self.client.take() else {
            return false;
        };
        self.vmm_connected.store(false, Ordering::Release);
        let had_hello = sess.active.is_some();
        if let Some(mut active) = sess.active.take() {
            // Stop playback/capture and dispose CoreAudio BEFORE unregistering/dropping SHM.
            active.rt.shutdown();
            self.kq.delete_read(active.pb_db_rd.as_raw_fd());
            self.kq.delete_read(active.cap_db_rd.as_raw_fd());
            self.kq.delete_read(active.rt.render_state.pb_irq_pipe.read_fd());
            drop(active);
        }
        self.kq.delete_read(sess.sock.as_raw_fd());
        if sess.tx_write_armed {
            self.kq.delete_write(sess.sock.as_raw_fd());
        }
        drop(sess);
        had_hello
    }
}
