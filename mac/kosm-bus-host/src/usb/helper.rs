// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `usb-helper` Unix-socket server (0600, same-UID peers).

use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::proto::{MAX_USB_MSG_BYTES, UsbRequest, UsbResponse, read_frame, write_frame};
use super::{UsbControlReply, UsbEvent, UsbHostBackend, UsbTransferReply};
use crate::os_fd::set_sock_nosigpipe;
use crate::os_poll::{Event, Poller};
use crate::shm::{PipePair, UnixStreamListener};

const TAG_STOP: usize = 1;
const TAG_SOCKET: usize = 2;
const TAG_DEVICE: usize = 3;
pub(super) const MAX_OPEN_USB_HANDLES: usize = 32;
// UsbResponse::Data includes the response opcode and a little-endian u32 length.
pub(super) const MAX_IN_BYTES: usize = MAX_USB_MSG_BYTES - 1 - size_of::<u32>();

/// Configuration for [`UsbHelperServer`].
pub struct UsbHelperConfig {
    pub socket_path: PathBuf,
    pub backend: Arc<dyn UsbHostBackend>,
}

/// Stop handle invoked by `SignalRelay` on `SIGTERM`/`SIGINT`/parent death.
#[derive(Clone)]
pub struct UsbHelperStop {
    pipe: Arc<PipePair>,
}

impl UsbHelperStop {
    pub fn stop(&self) {
        // Leave the pipe readable so a stop during a session also ends the accept loop.
        self.pipe.kick();
    }
}

/// Check the destination itself before the listener can rename over it.
pub(super) fn check_socket_path(path: &Path, allow_missing: bool) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Err(e) if allow_missing && e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    // SAFETY: geteuid has no preconditions.
    if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("expected an owned USB helper socket at {} (no symlinks)", path.display()),
        ));
    }
    Ok(())
}

/// Pre-bound `usb-helper` listener ready to run.
pub struct BoundUsbHelper {
    socket_path: PathBuf,
    listener: UnixStreamListener,
    poller: Poller,
    stop: UsbHelperStop,
    backend: Arc<dyn UsbHostBackend>,
}

impl BoundUsbHelper {
    /// Prepare all descriptors without spawning threads so the caller can enter its sandbox.
    pub fn bind(cfg: UsbHelperConfig) -> io::Result<Self> {
        let path = &cfg.socket_path;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        }
        check_socket_path(path, true)?;
        // The shared listener needs a parent and room for its ten-byte staging name.
        let bind_path =
            if path.parent() == Some(Path::new("")) { Path::new(".").join(path) } else { path.clone() };
        SocketAddr::from_pathname(bind_path.with_file_name(".s00000000"))?;
        let listener = UnixStreamListener::bind(bind_path)?;
        set_sock_nosigpipe(listener.as_raw_fd())?;
        let stop = UsbHelperStop { pipe: Arc::new(PipePair::new()?) };
        let poller = Poller::new()?;
        poller.add_read(stop.pipe.read_fd(), TAG_STOP)?;
        poller.add_read(listener.as_raw_fd(), TAG_SOCKET)?;
        Ok(Self { socket_path: cfg.socket_path, listener, poller, stop, backend: cfg.backend })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn stop_handle(&self) -> UsbHelperStop {
        self.stop.clone()
    }

    /// Serves one VMM after another until it is stopped.
    pub fn run(self) -> io::Result<()> {
        self.serve(false)
    }

    /// Ends with the first VMM's session, for a helper of one machine that no parent ends. A VMM connects
    /// once and keeps that connection when its guest restarts.
    pub fn run_one_session(self) -> io::Result<()> {
        self.serve(true)
    }

    fn serve(self, one_session: bool) -> io::Result<()> {
        while wait_for_socket(&self.poller)? {
            let Some(peer) = self.listener.accept_nonblocking()? else { continue };
            set_sock_nosigpipe(peer.as_raw_fd())?;
            // One VMM session at a time. A queued connection must not keep the poller awake.
            self.poller.delete_read(self.listener.as_raw_fd());
            self.poller.add_read(peer.as_raw_fd(), TAG_SOCKET)?;
            let mut client = ClientStream { stream: UnixStream::from(peer), poller: &self.poller };
            serve_client(&mut client, self.backend.as_ref());
            if one_session {
                break;
            }
            self.poller.delete_read(client.stream.as_raw_fd());
            self.poller.add_read(self.listener.as_raw_fd(), TAG_SOCKET)?;
        }
        Ok(())
    }
}

/// Spawnable background `UsbHelperServer` (used by tests).
pub struct UsbHelperServer {
    stop: UsbHelperStop,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl UsbHelperServer {
    pub fn start(cfg: UsbHelperConfig) -> io::Result<Self> {
        let bound = BoundUsbHelper::bind(cfg)?;
        let stop = bound.stop_handle();
        let thread = thread::Builder::new().name("usb-helper-srv".into()).spawn(move || bound.run())?;
        Ok(Self { stop, thread: Some(thread) })
    }

    pub fn shutdown(&mut self) {
        self.stop.stop();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for UsbHelperServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Only the stop pipe and one socket interest are registered at a time.
fn wait_for_socket(poller: &Poller) -> io::Result<bool> {
    let mut events = [Event::default(); 4];
    loop {
        let n = poller.wait(&mut events, None)?;
        if events[..n].iter().any(|e| e.tag == TAG_STOP) {
            return Ok(false);
        }
        if n != 0 {
            return Ok(true);
        }
    }
}

/// Keep framing interruptible even if a peer sends half a frame or stops consuming replies.
struct ClientStream<'a> {
    stream: UnixStream,
    poller: &'a Poller,
}

impl Read for ClientStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while wait_for_socket(self.poller)? {
            match self.stream.read(buf) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                result => return result,
            }
        }
        Ok(0)
    }
}

impl Write for ClientStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match self.stream.write(buf) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                result => return result,
            }
            let fd = self.stream.as_raw_fd();
            self.poller.delete_read(fd);
            self.poller.add_write(fd, TAG_SOCKET)?;
            let ready = wait_for_socket(self.poller);
            self.poller.delete_write(fd);
            if !ready? {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            self.poller.add_read(fd, TAG_SOCKET)?;
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// The next thing a backend has to tell. Another request ends the wait, and `None` is a helper that stops.
fn wait_for_event(
    stream: &ClientStream<'_>,
    backend: &dyn UsbHostBackend,
    wait: Duration,
) -> io::Result<Option<UsbEvent>> {
    let poller = stream.poller;
    let deadline = Instant::now() + wait;
    loop {
        if let Some(event) = backend.next_event() {
            return Ok(Some(event));
        }
        // Only while it waits: a finished transfer would keep the reads of requests from sleeping.
        let watched = backend.watched();
        let added = watched.iter().try_for_each(|fd| poller.add_write(*fd, TAG_DEVICE));
        let mut events = [Event::default(); 4];
        let left = deadline.saturating_duration_since(Instant::now());
        let again = backend.ask_again().filter(|again| *again < left);
        let ready = added.and_then(|()| poller.wait(&mut events, Some(again.unwrap_or(left))));
        for fd in watched {
            poller.delete_write(fd);
        }
        let events = &events[..ready?];
        if events.iter().any(|e| e.tag == TAG_STOP) {
            return Ok(None);
        }
        if (events.is_empty() && again.is_none()) || events.iter().any(|e| e.tag == TAG_SOCKET) {
            return Ok(Some(UsbEvent::Idle));
        }
    }
}

fn serve_client(stream: &mut ClientStream<'_>, backend: &dyn UsbHostBackend) {
    let mut open_handles = Vec::new();
    // ClientStream checks the stop pipe before every read, including the next frame's
    // header when the peer has already pipelined more requests.
    while let Ok(Some(raw)) = read_frame(stream) {
        let req = match UsbRequest::decode(&raw) {
            Ok(r) => r,
            Err(e) => {
                let _ = UsbResponse::Err(e.to_string()).encode().and_then(|b| write_frame(stream, &b));
                break;
            }
        };
        let resp = match req {
            UsbRequest::Open { device_id, vendor_id, product_id } => {
                let key = (device_id, vendor_id, product_id);
                if open_handles.iter().any(|(_, id)| id == &key) {
                    UsbResponse::Err("USB device already open in this session".to_owned())
                } else if open_handles.len() >= MAX_OPEN_USB_HANDLES {
                    UsbResponse::Err("USB session handle limit reached".to_owned())
                } else {
                    match backend.open(&key.0, vendor_id, product_id) {
                        Ok((handle, speed)) => {
                            open_handles.push((handle, key));
                            UsbResponse::Opened { handle, speed }
                        }
                        Err(e) => UsbResponse::Err(e),
                    }
                }
            }
            UsbRequest::Close { handle }
            | UsbRequest::Reset { handle }
            | UsbRequest::Control { handle, .. }
            | UsbRequest::Cancel { handle, .. }
            | UsbRequest::Transfer { handle, .. }
                if !open_handles.iter().any(|(h, _)| *h == handle) =>
            {
                UsbResponse::Err("USB handle not open in this session".to_owned())
            }
            UsbRequest::Close { handle } => {
                backend.close(handle);
                open_handles.retain(|(h, _)| *h != handle);
                UsbResponse::Ok
            }
            UsbRequest::Reset { handle } => match backend.reset(handle) {
                Ok(()) => UsbResponse::Ok,
                Err(e) => UsbResponse::Err(e),
            },
            UsbRequest::Control { handle, setup, data_out } => {
                match backend.control(handle, setup, &data_out) {
                    Ok(UsbControlReply::DataIn(d)) => UsbResponse::Data(d),
                    Ok(UsbControlReply::Ack) => UsbResponse::Ok,
                    Ok(UsbControlReply::Stall) => UsbResponse::Stall,
                    Ok(UsbControlReply::Pending) => UsbResponse::Pending,
                    Ok(UsbControlReply::Gone) => UsbResponse::Gone,
                    Err(e) => UsbResponse::Err(e),
                }
            }
            UsbRequest::Transfer { handle, ep_addr, data_out, max_in_len } => {
                let len = (max_in_len as usize).min(MAX_IN_BYTES);
                match backend.transfer(handle, ep_addr, &data_out, len) {
                    Ok(UsbTransferReply::Data(d)) => UsbResponse::Data(d),
                    Ok(UsbTransferReply::Nak) => UsbResponse::Nak,
                    Ok(UsbTransferReply::Stall) => UsbResponse::Stall,
                    Ok(UsbTransferReply::Pending) => UsbResponse::Pending,
                    Ok(UsbTransferReply::Gone) => UsbResponse::Gone,
                    Err(e) => UsbResponse::Err(e),
                }
            }
            UsbRequest::Cancel { handle, ep_addr, keep } => {
                backend.cancel(handle, ep_addr, keep);
                UsbResponse::Ok
            }
            UsbRequest::Wait { millis } => {
                match wait_for_event(stream, backend, Duration::from_millis(u64::from(millis))) {
                    Ok(Some(event)) => UsbResponse::Event(event),
                    Ok(None) | Err(_) => break,
                }
            }
            // It came too late for the wait it was meant for.
            UsbRequest::Kick => continue,
        };
        if resp.encode().and_then(|b| write_frame(stream, &b)).is_err() {
            break;
        }
    }
    for (handle, _) in open_handles {
        backend.close(handle);
    }
}
