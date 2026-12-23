// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The guest's side of the device: its rings, and what it has said of its ports. Everything in here is
//! gone with a reset of the device, while the clients on the host stay.
//!
//! All of it comes from the guest. A chain has at most 1024 parts, a part that isn't in guest RAM ends
//! its chain, a control message is eight bytes whatever comes with it, and one look at a ring takes no
//! more than [`CHAINS_PER_PASS`] chains and [`BYTES_PER_PASS`] bytes, so no guest keeps the thread to
//! itself.

use std::sync::Arc;

use super::control::{DEVICE_READY, HEADER_LEN, PORT_OPEN, PORT_READY, Said, ToGuest};
use super::{CONTROL_FROM_GUEST, CONTROL_TO_GUEST, FIRST_NAMED_PORT_QUEUE, PORT0_TX};
use crate::mem::GuestMemory;
use crate::virtio::pci::{VirtioActivateContext, VirtioInterrupt};
use crate::virtio::queue::{Descriptor, DescriptorChain, Virtqueue};

const CHAINS_PER_PASS: usize = 256;
const BYTES_PER_PASS: usize = 256 << 10;
/// How much goes from a socket to a chain, or from a part of a chain to a socket, at once.
pub(super) const CHUNK: usize = 32 << 10;

/// The host's end of a port, as a pass needs it. `None` from either means that it would have to wait.
pub(super) trait HostEnd {
    /// Whether what the guest writes has somebody to go to.
    fn listens(&self) -> bool;
    /// What of `bytes` it took.
    fn write(&mut self, bytes: &[u8]) -> Option<usize>;
    fn has_input(&self) -> bool;
    /// Never 0 bytes: at its end it hangs up, and then has no input.
    fn read(&mut self, bytes: &mut [u8]) -> Option<usize>;
}

/// The guest's words up to where its client has taken them.
struct Sending {
    chain: DescriptorChain,
    part: usize,
    offset: usize,
}

struct GuestPort {
    name: Arc<str>,
    /// The guest's driver has set it up.
    ready: bool,
    /// A program in the guest has it open.
    open: bool,
    sending: Option<Sending>,
    /// Taken from the ring and not filled yet. A chain can't be put back.
    receiving: Option<DescriptorChain>,
}

struct Rings {
    mem: Arc<GuestMemory>,
    interrupt: Arc<VirtioInterrupt>,
    queues: Vec<Virtqueue>,
}

/// How a look at a ring ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Looked {
    /// The guest knocks when there is more.
    Empty,
    /// Something else has to happen first: a client that reads or writes, or a buffer.
    Waits,
    /// There may be more, for the next pass.
    Paused,
}

impl Rings {
    /// The next chain of queue `q`. `Ok(None)` is an empty ring, after which the guest knocks again.
    /// A chain that breaks the rules is left out, and `budget` counts it too.
    fn next(&mut self, q: usize, budget: &mut usize) -> Result<Option<DescriptorChain>, Looked> {
        let Some(queue) = self.queues.get_mut(q) else { return Ok(None) };
        loop {
            if !queue.has_avail(&self.mem) {
                queue.arm_notification(&self.mem);
                // It may have come between the look and the word that a knock is wanted.
                if !queue.has_avail(&self.mem) {
                    return Ok(None);
                }
            }
            *budget = budget.checked_sub(1).ok_or(Looked::Paused)?;
            if let Some(chain) = queue.pop_avail(&self.mem) {
                return Ok(Some(chain));
            }
        }
    }

    fn done(&mut self, q: usize, chain: &DescriptorChain, written: usize) {
        if self.queues[q].push_used(&self.mem, chain.head, written as u32) {
            self.interrupt.notify_queue(q as u16);
        }
    }

    /// Takes everything the guest offers on `q` and drops it.
    fn discard(&mut self, q: usize) -> Looked {
        let mut budget = CHAINS_PER_PASS;
        loop {
            match self.next(q, &mut budget) {
                Ok(Some(chain)) => self.done(q, &chain, 0),
                Ok(None) => return Looked::Empty,
                Err(looked) => return looked,
            }
        }
    }

    /// Writes `bytes` over the parts of `chain` the device may write, and returns what found room there.
    fn fill(&self, chain: &DescriptorChain, bytes: &[u8]) -> usize {
        let mut done = 0;
        for part in chain.descs.iter().filter(|part| part.write) {
            let now = (part.len as usize).min(bytes.len() - done);
            if self.mem.write_bytes(part.addr, &bytes[done..done + now]).is_none() {
                break;
            }
            done += now;
        }
        done
    }

    /// The first eight bytes of a message, which the guest may have spread over parts.
    fn message(&self, chain: &DescriptorChain) -> Option<Said> {
        let mut bytes = [0u8; HEADER_LEN];
        let mut done = 0;
        for part in chain.descs.iter().filter(|part| !part.write) {
            let now = (part.len as usize).min(HEADER_LEN - done);
            self.mem.read_bytes(part.addr, &mut bytes[done..done + now])?;
            done += now;
        }
        (done == HEADER_LEN).then(|| Said::parse(bytes))
    }
}

fn room(chain: &DescriptorChain) -> usize {
    let writable = |part: &Descriptor| if part.write { u64::from(part.len) } else { 0 };
    usize::try_from(chain.descs.iter().map(writable).sum::<u64>()).unwrap_or(usize::MAX)
}

pub(super) struct GuestSide {
    rings: Rings,
    multiport: bool,
    ports: Vec<GuestPort>,
    to_guest: ToGuest,
}

/// The transmit and receive queues of the named port at `at`.
fn queues_of(at: usize) -> (usize, usize) {
    let to_guest = FIRST_NAMED_PORT_QUEUE + 2 * at;
    (to_guest + 1, to_guest)
}

/// Named ports count from 1.
fn id_of(at: usize) -> u32 {
    at as u32 + 1
}

impl GuestSide {
    pub fn new(ctx: VirtioActivateContext, multiport: bool, names: &[Arc<str>]) -> Self {
        let port = |name: &Arc<str>| GuestPort {
            name: Arc::clone(name),
            ready: false,
            open: false,
            sending: None,
            receiving: None,
        };
        Self {
            rings: Rings { mem: ctx.mem, interrupt: ctx.interrupt, queues: ctx.queues },
            multiport,
            // A driver that knows of one port alone knows no name, and can't be on ours.
            ports: if multiport { names.iter().map(port).collect() } else { Vec::new() },
            to_guest: ToGuest::default(),
        }
    }

    /// Tells the guest that the client of the named port at `at` came or went.
    pub fn connected(&mut self, at: usize, connected: bool) {
        if self.ports.get(at).is_some_and(|port| port.ready) {
            self.to_guest.open_port(id_of(at), connected);
        }
    }

    /// Whether a program in the guest has the port open.
    pub fn is_open(&self, at: usize) -> bool {
        self.ports.get(at).is_some_and(|port| port.open)
    }

    /// Whether the guest would take input at the port now, by the last look.
    pub fn takes_input(&self, at: usize) -> bool {
        self.ports.get(at).is_some_and(|port| port.open && port.receiving.is_some())
    }

    /// Whether the guest's words wait for the port's client, by the last look.
    pub fn waits_for_client(&self, at: usize) -> bool {
        self.ports.get(at).is_some_and(|port| port.sending.is_some())
    }

    /// Hears the guest, and drops what it writes to port 0, which nobody has. `connected` says which
    /// named port has a client. True if there is more than one pass takes.
    pub fn hear(&mut self, connected: impl Fn(usize) -> bool) -> bool {
        let mut more = self.rings.discard(PORT0_TX) == Looked::Paused;
        let mut budget = CHAINS_PER_PASS;
        while self.multiport && self.to_guest.has_room() {
            match self.rings.next(CONTROL_FROM_GUEST, &mut budget) {
                Ok(Some(chain)) => {
                    let said = self.rings.message(&chain);
                    self.rings.done(CONTROL_FROM_GUEST, &chain, 0);
                    if let Some(said) = said {
                        self.answer(said, &connected);
                    }
                }
                Ok(None) => break,
                Err(looked) => {
                    more |= looked == Looked::Paused;
                    break;
                }
            }
        }
        more
    }

    fn answer(&mut self, said: Said, connected: &impl Fn(usize) -> bool) {
        if said.event == DEVICE_READY {
            if said.value == 1 {
                (0..self.ports.len()).for_each(|at| self.to_guest.add_port(id_of(at)));
            }
            return;
        }
        let at = (said.port as usize).wrapping_sub(1);
        let Some(port) = self.ports.get_mut(at) else { return };
        match said.event {
            // With 0 the guest says that it couldn't set the port up.
            PORT_READY if said.value == 1 => {
                port.ready = true;
                self.to_guest.name_port(id_of(at), &port.name);
                if connected(at) {
                    self.to_guest.open_port(id_of(at), true);
                }
            }
            PORT_OPEN => port.open = said.value != 0,
            _ => {}
        }
    }

    /// Hands the guest what it is to be told, as far as it has buffers for it. True if there is more than
    /// one pass takes.
    pub fn tell(&mut self) -> bool {
        let was_full = !self.to_guest.has_room();
        let mut budget = CHAINS_PER_PASS;
        while !self.to_guest.is_empty() {
            match self.rings.next(CONTROL_TO_GUEST, &mut budget) {
                Ok(Some(chain)) => {
                    let message = self.to_guest.pop().unwrap_or_default();
                    let written = self.rings.fill(&chain, &message);
                    self.rings.done(CONTROL_TO_GUEST, &chain, written);
                }
                Ok(None) => break,
                Err(looked) => return looked == Looked::Paused,
            }
        }
        // What it said meanwhile was left unheard, and it won't knock for that again.
        was_full && self.to_guest.has_room()
    }

    /// Moves what can go between the named port at `at` and its client, both ways. True if there is more
    /// than one pass takes.
    pub fn exchange(&mut self, at: usize, host: &mut dyn HostEnd, chunk: &mut [u8]) -> bool {
        if at >= self.ports.len() {
            return false;
        }
        let sent = self.send(at, host, chunk);
        let received = self.receive(at, host, chunk);
        sent == Looked::Paused || received == Looked::Paused
    }

    fn send(&mut self, at: usize, host: &mut dyn HostEnd, chunk: &mut [u8]) -> Looked {
        let (q, _) = queues_of(at);
        let mut chains = CHAINS_PER_PASS;
        let mut bytes = BYTES_PER_PASS;
        loop {
            if !host.listens() {
                if let Some(sending) = self.ports[at].sending.take() {
                    self.rings.done(q, &sending.chain, 0);
                }
                return self.rings.discard(q);
            }
            let mut sending = match self.ports[at].sending.take() {
                Some(sending) => sending,
                None => match self.rings.next(q, &mut chains) {
                    Ok(Some(chain)) => Sending { chain, part: 0, offset: 0 },
                    Ok(None) => return Looked::Empty,
                    Err(looked) => return looked,
                },
            };
            let looked = loop {
                if bytes == 0 {
                    break Some(Looked::Paused);
                }
                let Some(read) = sending.read(&self.rings.mem, &mut chunk[..CHUNK.min(bytes)]) else {
                    break None;
                };
                match host.write(&chunk[..read]) {
                    Some(taken) => {
                        sending.offset += taken;
                        bytes -= taken;
                    }
                    None => break Some(Looked::Waits),
                }
            };
            match looked {
                Some(looked) => {
                    self.ports[at].sending = Some(sending);
                    // It may have hung up, and then what it left goes the way of all without a client.
                    if looked == Looked::Paused || host.listens() {
                        return looked;
                    }
                }
                None => self.rings.done(q, &sending.chain, 0),
            }
        }
    }

    fn receive(&mut self, at: usize, host: &mut dyn HostEnd, chunk: &mut [u8]) -> Looked {
        let (_, q) = queues_of(at);
        let mut chains = CHAINS_PER_PASS;
        let mut bytes = BYTES_PER_PASS;
        // While no program has the port open, input waits in the client's socket.
        while self.ports[at].open {
            let chain = match self.ports[at].receiving.take() {
                Some(chain) => chain,
                None => match self.rings.next(q, &mut chains) {
                    Ok(Some(chain)) => chain,
                    Ok(None) => return Looked::Empty,
                    Err(looked) => return looked,
                },
            };
            let room = room(&chain).min(CHUNK);
            if room == 0 {
                self.rings.done(q, &chain, 0);
                continue;
            }
            let read =
                if bytes != 0 && host.has_input() { host.read(&mut chunk[..room.min(bytes)]) } else { None };
            let Some(read) = read else {
                self.ports[at].receiving = Some(chain);
                return if bytes == 0 && host.has_input() { Looked::Paused } else { Looked::Waits };
            };
            bytes -= read;
            let written = self.rings.fill(&chain, &chunk[..read]);
            self.rings.done(q, &chain, written);
        }
        Looked::Waits
    }
}

impl Sending {
    /// The next bytes to go, or `None` at the chain's end. One that names memory that isn't there ends
    /// where it does.
    fn read(&mut self, mem: &GuestMemory, chunk: &mut [u8]) -> Option<usize> {
        loop {
            let part = self.chain.descs.get(self.part)?;
            let left = (part.len as usize).saturating_sub(self.offset);
            if part.write || left == 0 {
                self.part += 1;
                self.offset = 0;
                continue;
            }
            let now = left.min(chunk.len());
            mem.read_bytes(part.addr.checked_add(self.offset as u64)?, &mut chunk[..now])?;
            return Some(now);
        }
    }
}
