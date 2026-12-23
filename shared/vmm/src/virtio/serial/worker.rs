// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The one thread behind all ports. It sleeps until the guest knocks or a socket has something, and never
//! waits for either: a client that doesn't read has its port's chains wait in the guest's ring.

use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::Shared;
use super::guest::CHUNK;
use super::socket::PortSocket;
use crate::os::{EventPoller, PollEvent};

const WAKE: u64 = u64::MAX;
/// Enough for each socket of every port, and the wake.
const EVENTS: usize = 64;

pub(super) struct Worker {
    shared: Arc<Shared>,
    sockets: Vec<PortSocket>,
    poller: EventPoller,
    chunk: Box<[u8]>,
}

impl Worker {
    pub fn new(shared: Arc<Shared>, sockets: Vec<PortSocket>) -> io::Result<Self> {
        let poller = EventPoller::new()?;
        poller.register(shared.wake.read_raw(), WAKE, true, false)?;
        let mut worker = Self { shared, sockets, poller, chunk: vec![0; CHUNK].into() };
        worker.watch(|_| (false, false))?;
        Ok(worker)
    }

    pub fn run(mut self) {
        let mut events = [PollEvent::default(); EVENTS];
        let mut more = false;
        loop {
            let retry = self.sockets.iter().filter_map(PortSocket::retry).min();
            let timeout = match retry {
                _ if more => Some(Duration::ZERO),
                Some(retry) => Some(retry.saturating_duration_since(Instant::now())),
                None => None,
            };
            let seen = match self.poller.wait(&mut events, timeout) {
                Ok(count) => &events[..count],
                Err(e) if e.kind() == ErrorKind::Interrupted => &[],
                Err(e) => return eprintln!("guesthouse-vmm: virtio-serial ends: {e}"),
            };
            if seen.iter().any(|event| event.token == WAKE) {
                self.shared.wake.drain();
            }
            // Not before, as the wake that came with it may just have been drained.
            if self.shared.stopped.load(Ordering::Acquire) {
                return;
            }
            more = match self.pass(seen) {
                Ok(more) => more,
                Err(e) => return eprintln!("guesthouse-vmm: virtio-serial ends: {e}"),
            };
        }
    }

    /// One look at everything. True if there is more to do at once.
    fn pass(&mut self, events: &[PollEvent]) -> io::Result<bool> {
        let shared = Arc::clone(&self.shared);
        let mut guest = shared.guest();
        for (at, socket) in self.sockets.iter_mut().enumerate() {
            for event in events {
                socket.client_event(event, at);
            }
            if !events.iter().any(|event| socket.is_called(event, at)) {
                continue;
            }
            // What a client left unread makes room for the next one.
            if socket.has_client() {
                socket.hang_up(&self.poller);
                if let Some(guest) = guest.as_mut() {
                    guest.connected(at, false);
                }
            }
            socket.accept(&self.poller, at);
            if socket.has_client()
                && let Some(guest) = guest.as_mut()
            {
                guest.connected(at, true);
            }
        }

        let mut more = false;
        if let Some(guest) = guest.as_mut() {
            let sockets = &self.sockets;
            more |= guest.hear(|at| sockets[at].has_client());
        }
        for (at, socket) in self.sockets.iter_mut().enumerate() {
            let had_client = socket.has_client();
            if let Some(guest) = guest.as_mut() {
                more |= guest.exchange(at, socket, &mut self.chunk);
            }
            // Its last words are for a program that has the port open now, and not for a later one.
            if socket.client_is_gone() && !guest.as_ref().is_some_and(|guest| guest.is_open(at)) {
                socket.hang_up(&self.poller);
            }
            if had_client
                && !socket.has_client()
                && let Some(guest) = guest.as_mut()
            {
                guest.connected(at, false);
            }
        }
        if let Some(guest) = guest.as_mut() {
            more |= guest.tell();
        }
        self.watch(|at| {
            guest.as_ref().map_or((false, false), |guest| (guest.takes_input(at), guest.waits_for_client(at)))
        })?;
        Ok(more)
    }

    fn watch(&mut self, wanted: impl Fn(usize) -> (bool, bool)) -> io::Result<()> {
        for (at, socket) in self.sockets.iter_mut().enumerate() {
            let (read, write) = wanted(at);
            socket.watch(&self.poller, at, read, write)?;
        }
        Ok(())
    }
}
