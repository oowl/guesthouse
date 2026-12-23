// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A port's end on the host: a Unix socket with one client at a time. Who comes while another is there
//! is taken once that one has gone, as with QEMU.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::guest::HostEnd;
use crate::arch::x86_64::serial::bind_socket_0600;
use crate::os::{EventPoller, PollEvent, disable_sigpipe, verify_peer_euid};

/// How long to leave a listener alone that has a client and can't give it to us, as when this process
/// has too many files open.
const ACCEPT_AGAIN: Duration = Duration::from_secs(1);

struct Client {
    stream: UnixStream,
    /// It hung up. What it wrote before is still the guest's to read, until another client comes.
    gone: bool,
    readable: bool,
    writable: bool,
    /// What the poller watches it for, reading and writing. It reports a hang-up whatever that is.
    watched: (bool, bool),
}

pub(super) struct PortSocket {
    path: PathBuf,
    inode: u64,
    listener: UnixListener,
    listening: bool,
    retry: Option<Instant>,
    client: Option<Client>,
}

/// The poller's name for the listener or the client of the port at `at`.
fn token(at: usize, client: bool) -> u64 {
    2 * at as u64 + u64::from(client)
}

impl PortSocket {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let (listener, inode) = bind_socket_0600(path, true, |stage| UnixListener::bind(stage))?;
        let socket =
            Self { path: path.to_owned(), inode, listener, listening: false, retry: None, client: None };
        socket.listener.set_nonblocking(true)?;
        Ok(socket)
    }

    pub fn has_client(&self) -> bool {
        self.client.is_some()
    }

    /// Whether the client only waits for the guest to read its last words.
    pub fn client_is_gone(&self) -> bool {
        self.client.as_ref().is_some_and(|client| client.gone)
    }

    /// When a listener that failed is tried again.
    pub fn retry(&self) -> Option<Instant> {
        self.retry
    }

    pub fn hang_up(&mut self, poller: &EventPoller) {
        if let Some(client) = self.client.take()
            && !client.gone
        {
            let _ = poller.deregister(client.stream.as_raw_fd());
        }
    }

    /// Takes note of what the poller saw at the port's client.
    pub fn client_event(&mut self, event: &PollEvent, at: usize) {
        if event.token == token(at, true)
            && let Some(client) = &mut self.client
        {
            // The rest of its words is read until the end, as nothing else can come.
            client.readable |= event.readable || event.error_or_hup;
            client.writable |= event.writable;
            client.gone |= event.error_or_hup;
        }
    }

    /// Whether a new client may be waiting.
    pub fn is_called(&self, event: &PollEvent, at: usize) -> bool {
        event.token == token(at, false) && self.listening
    }

    /// Takes the next client, if one of this user's is still there. Any other hears nothing.
    pub fn accept(&mut self, poller: &EventPoller, at: usize) {
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => return,
            Err(_) => {
                self.retry = Some(Instant::now() + ACCEPT_AGAIN);
                return;
            }
        };
        let fd = stream.as_raw_fd();
        let usable = verify_peer_euid(fd)
            .and_then(|()| stream.set_nonblocking(true))
            .and_then(|()| poller.register(fd, token(at, true), false, false));
        if usable.is_ok() {
            disable_sigpipe(fd);
            self.client = Some(Client {
                stream,
                gone: false,
                readable: false,
                writable: true,
                watched: (false, false),
            });
        }
    }

    /// Has the poller watch what can move the port on: its client for what the guest would read or has
    /// written, or the listener for another one.
    pub fn watch(&mut self, poller: &EventPoller, at: usize, read: bool, write: bool) -> io::Result<()> {
        if self.retry.is_some_and(|retry| retry <= Instant::now()) {
            self.retry = None;
        }
        if let Some(client) = &mut self.client {
            let fd = client.stream.as_raw_fd();
            if client.gone {
                poller.deregister(fd)?;
            } else if client.watched != (read, write) {
                poller.modify(fd, token(at, true), read, write)?;
                client.watched = (read, write);
            }
        }
        let listens = self.retry.is_none() && self.client.as_ref().is_none_or(|client| client.gone);
        if listens != self.listening {
            let fd: RawFd = self.listener.as_raw_fd();
            if listens {
                poller.register(fd, token(at, false), true, false)?;
            } else {
                poller.deregister(fd)?;
            }
            self.listening = listens;
        }
        Ok(())
    }
}

impl HostEnd for PortSocket {
    fn listens(&self) -> bool {
        self.client.as_ref().is_some_and(|client| !client.gone)
    }

    fn write(&mut self, bytes: &[u8]) -> Option<usize> {
        let client = self.client.as_mut().filter(|client| client.writable && !client.gone)?;
        loop {
            match client.stream.write(bytes) {
                Ok(taken) => return Some(taken),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    client.writable = false;
                    return None;
                }
                Err(_) => {
                    client.gone = true;
                    client.readable = true;
                    return None;
                }
            }
        }
    }

    fn has_input(&self) -> bool {
        self.client.as_ref().is_some_and(|client| client.readable)
    }

    fn read(&mut self, bytes: &mut [u8]) -> Option<usize> {
        let client = self.client.as_mut()?;
        loop {
            match client.stream.read(bytes) {
                Ok(0) => break,
                Ok(read) => return Some(read),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    client.readable = false;
                    // Nothing more can come from one that is gone.
                    if client.gone {
                        break;
                    }
                    return None;
                }
                Err(_) => break,
            }
        }
        // Closing it takes it off the poller.
        self.client = None;
        None
    }
}

impl Drop for PortSocket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|found| found.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
