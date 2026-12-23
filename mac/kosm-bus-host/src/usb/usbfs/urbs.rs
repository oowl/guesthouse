// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Transfers that stay with the kernel until the device answers or the guest takes them back.
//!
//! A dongle may say nothing for hours, and `USBDEVFS_BULK` can only wait with a time limit, which loses
//! what a longer read had already got. Each endpoint has at most one transfer here.
//!
//! The kernel has room for a few megabytes of all programs together, so a long transfer goes to it in pieces,
//! and one that finds no room there waits here.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{c_int, c_uint, c_void};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

use super::super::UsbTransferReply;
use super::USB;

const TYPE_INTERRUPT: u8 = 1;
const TYPE_CONTROL: u8 = 2;
const TYPE_BULK: u8 = 3;

/// A control transfer's buffer starts with its setup packet.
const SETUP_BYTES: usize = 8;

/// What all devices of a helper may have with the kernel at once. The kernel's own limit, 16 MiB unless the
/// PC's owner has changed `usbfs_memory_mb`, is for every program and machine together.
///
/// Past this an endpoint still gets one packet, and a control request goes whole. A device may answer none of
/// the others until it has had just that one, so nothing here may wait for them to end.
pub(super) const MAX_KERNEL_BYTES: usize = 4 * 1024 * 1024;
/// The part of the room left that one transfer may take. Reads that never end so leave some for others, and
/// the longest a disk is usually asked for, 1 MiB, still goes in one piece.
const SHARE: usize = 4;

/// `struct usbdevfs_urb`, without the packets of an isochronous one.
#[repr(C)]
pub(super) struct Urb {
    pub(super) kind: u8,
    pub(super) endpoint: u8,
    pub(super) status: c_int,
    pub(super) flags: c_uint,
    pub(super) buffer: *mut c_void,
    pub(super) buffer_length: c_int,
    pub(super) actual_length: c_int,
    pub(super) start_frame: c_int,
    pub(super) number_of_packets: c_int,
    pub(super) error_count: c_int,
    pub(super) signr: c_uint,
    pub(super) usercontext: *mut c_void,
}

pub(super) const USBDEVFS_SUBMITURB: libc::Ioctl = libc::_IOR::<Urb>(USB, 10);
pub(super) const USBDEVFS_DISCARDURB: libc::Ioctl = libc::_IO(USB, 11);
pub(super) const USBDEVFS_REAPURBNDELAY: libc::Ioctl = libc::_IOW::<*mut c_void>(USB, 13);

/// What a transfer asks of an open device. The tests have one of their own.
pub(super) trait Usbfs {
    /// The kernel keeps the pointer until it hands it back from [`Self::reap`], or the file is closed.
    fn submit(&self, urb: *mut Urb) -> io::Result<()>;
    /// Returns once the transfer has ended. It still has to be reaped.
    fn discard(&self, urb: *mut Urb) -> io::Result<()>;
    /// One that has ended. `WouldBlock` with none, and `ENODEV` with none and the device gone.
    fn reap(&self) -> io::Result<*mut Urb>;
}

fn checked(rc: c_int) -> io::Result<()> {
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

impl Usbfs for File {
    fn submit(&self, urb: *mut Urb) -> io::Result<()> {
        // SAFETY: `Transfer` keeps the URB and its buffer until the kernel is done with both.
        checked(unsafe { libc::ioctl(self.as_raw_fd(), USBDEVFS_SUBMITURB, urb) })
    }

    fn discard(&self, urb: *mut Urb) -> io::Result<()> {
        // SAFETY: The kernel only compares the pointer with those it was given.
        checked(unsafe { libc::ioctl(self.as_raw_fd(), USBDEVFS_DISCARDURB, urb) })
    }

    fn reap(&self) -> io::Result<*mut Urb> {
        let mut urb: *mut Urb = std::ptr::null_mut();
        // SAFETY: The kernel writes one pointer to `urb`, and what the transfer gave to a URB and a buffer
        // `Urbs` still has.
        checked(unsafe { libc::ioctl(self.as_raw_fd(), USBDEVFS_REAPURBNDELAY, &raw mut urb) })?;
        Ok(urb)
    }
}

/// How an endpoint is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Control,
    Bulk,
    Interrupt,
}

struct Transfer {
    urb: *mut Urb,
    /// All the guest asked for or sends, and before it a control request's setup packet.
    buffer: Vec<u8>,
    is_in: bool,
    /// Only the last piece may end in the middle of a packet, or the device would send more than it has room
    /// for.
    packet: usize,
    /// How much of the data the device has sent or taken, also before the guest last stopped the endpoint.
    moved: usize,
    /// How much of the rest the kernel has now. With `None` it waits for room there.
    piece: Option<usize>,
}

// SAFETY: The URB is this transfer's own, and its pointer leads to the buffer beside it.
unsafe impl Send for Transfer {}

impl Drop for Transfer {
    fn drop(&mut self) {
        // SAFETY: It came from `Box::into_raw`, and the kernel has given it back or its file is closed.
        drop(unsafe { Box::from_raw(self.urb) });
    }
}

impl Transfer {
    fn new(endpoint: u8, kind: Kind, packet: usize, buffer: Vec<u8>) -> Self {
        let direction = if endpoint == 0 { buffer.first().copied().unwrap_or(0) } else { endpoint };
        let urb = Box::into_raw(Box::new(Urb {
            kind: match kind {
                Kind::Control => TYPE_CONTROL,
                Kind::Bulk => TYPE_BULK,
                Kind::Interrupt => TYPE_INTERRUPT,
            },
            endpoint,
            status: 0,
            flags: 0,
            buffer: std::ptr::null_mut(),
            buffer_length: 0,
            actual_length: 0,
            start_frame: 0,
            number_of_packets: 0,
            error_count: 0,
            signr: 0,
            usercontext: std::ptr::null_mut(),
        }));
        let is_in = direction & 0x80 != 0;
        Self { urb, buffer, is_in, packet: packet.max(1), moved: 0, piece: None }
    }

    /// Gives the kernel a part of the rest, by the `room` there is for this helper. `false` if the kernel has
    /// no room for even the least of it now.
    fn submit(&mut self, io: &impl Usbfs, room: usize) -> io::Result<bool> {
        let mut length = self.next_piece(room / SHARE);
        loop {
            match self.submit_piece(io, length) {
                // Other programs have taken the room, or it is not in one part. A smaller piece may do.
                Err(e) if e.raw_os_error() == Some(libc::ENOMEM) => {
                    let smaller = self.next_piece(length / 2);
                    if smaller >= length {
                        return Ok(false);
                    }
                    length = smaller;
                }
                result => return result.map(|()| true),
            }
        }
    }

    /// How much to give the kernel next: no more than `most`, but at least what it can't be given in parts.
    fn next_piece(&self, most: usize) -> usize {
        let rest = self.rest();
        // The kernel takes a control request only whole.
        if rest <= most || self.head() > 0 {
            return rest;
        }
        (most - most % self.packet).max(self.packet).min(rest)
    }

    fn submit_piece(&mut self, io: &impl Usbfs, length: usize) -> io::Result<()> {
        let head = self.head();
        let piece = &mut self.buffer[self.moved..self.moved + head + length];
        let buffer_length = c_int::try_from(piece.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: The URB is live, and the kernel doesn't have it now.
        let urb = unsafe { &mut *self.urb };
        urb.buffer = piece.as_mut_ptr().cast();
        (urb.buffer_length, urb.actual_length, urb.status) = (buffer_length, 0, 0);
        io.submit(self.urb)?;
        self.piece = Some(length);
        Ok(())
    }

    /// Takes note of what was moved, once the kernel has given a piece back. Returns whether that is the end
    /// of the whole transfer.
    fn reaped(&mut self) -> bool {
        let piece = self.piece.take().unwrap_or(0);
        // SAFETY: The URB is live, and the kernel wrote it when it was reaped.
        let actual = unsafe { (*self.urb).actual_length };
        let moved = usize::try_from(actual).unwrap_or(0).min(piece);
        self.moved += moved;
        self.status() != 0 || moved < piece || self.rest() == 0
    }

    /// Ends one the kernel doesn't have, as if it had been taken back from there.
    fn give_up(&mut self) {
        // SAFETY: As in `submit_piece`.
        unsafe { (*self.urb).status = -libc::ENOENT };
    }

    /// What the kernel holds for it.
    fn in_kernel(&self) -> usize {
        self.piece.map_or(0, |piece| self.head() + piece)
    }

    /// How it ended. Only for one the kernel doesn't have.
    fn status(&self) -> c_int {
        // SAFETY: As in `reaped`.
        unsafe { (*self.urb).status }
    }

    fn head(&self) -> usize {
        // SAFETY: The URB is live, and the kernel never changes its kind.
        if unsafe { (*self.urb).kind } == TYPE_CONTROL { SETUP_BYTES } else { 0 }
    }

    fn rest(&self) -> usize {
        self.buffer.len() - self.head() - self.moved
    }

    /// Whether one with this buffer may be the same read, asked once more.
    fn is_same_as(&self, buffer: &[u8]) -> bool {
        let head = self.head();
        self.buffer.len() == buffer.len() && self.buffer.get(..head) == buffer.get(..head)
    }

    fn received(mut self) -> UsbTransferReply {
        let head = self.head();
        let mut data = std::mem::take(&mut self.buffer);
        data.truncate(head + self.moved);
        data.drain(..head);
        UsbTransferReply::Data(data)
    }

    fn reply(self) -> UsbTransferReply {
        match self.status() {
            0 if self.is_in => self.received(),
            0 if self.rest() == 0 => UsbTransferReply::Data(Vec::new()),
            _ => UsbTransferReply::Stall,
        }
    }
}

#[derive(Default)]
pub(super) struct Urbs {
    // In order, so that a control request is the first to get room.
    running: BTreeMap<u8, Transfer>,
    ended: VecDeque<(u8, Transfer)>,
    /// Reads that had got something when the guest stopped their endpoint. It may go on with the same read,
    /// and the device won't send that again.
    kept: HashMap<u8, Transfer>,
    /// The kernel never gave these back. It may still write to them, so they stay until the file is closed.
    orphans: Vec<Transfer>,
    unplugged: bool,
}

impl Urbs {
    /// Host memory the guest holds with transfers that haven't ended.
    pub(super) fn bytes(&self) -> usize {
        self.running
            .values()
            .chain(self.ended.iter().map(|(_, transfer)| transfer))
            .chain(self.kept.values())
            .chain(&self.orphans)
            .map(|transfer| transfer.buffer.capacity())
            .sum()
    }

    /// The same with one more on this endpoint, which goes on with what is kept there or drops it.
    pub(super) fn bytes_with(&self, endpoint: u8, length: usize) -> usize {
        self.bytes() - self.kept.get(&endpoint).map_or(0, |kept| kept.buffer.capacity()) + length
    }

    /// What the kernel holds for this device.
    pub(super) fn in_kernel(&self) -> usize {
        self.running.values().chain(&self.orphans).map(Transfer::in_kernel).sum()
    }

    /// Whether a transfer waits for room with the kernel, which nothing tells of.
    pub(super) fn waits_for_room(&self) -> bool {
        !self.unplugged && self.running.values().any(|transfer| transfer.piece.is_none())
    }

    /// Whether the kernel has said that the device is gone.
    pub(super) fn unplugged(&self) -> bool {
        self.unplugged
    }

    /// Hands a transfer to the kernel. `endpoint` is 0 for a control one, whose `buffer` starts with the
    /// setup packet. `limit` is how much the kernel may hold for this device.
    pub(super) fn start(
        &mut self,
        io: &impl Usbfs,
        endpoint: u8,
        kind: Kind,
        packet: usize,
        buffer: Vec<u8>,
        limit: usize,
    ) -> io::Result<UsbTransferReply> {
        if self.running.contains_key(&endpoint) || self.ended.iter().any(|(ep, _)| *ep == endpoint) {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, "the endpoint has a transfer already"));
        }
        let mut transfer = match self.kept.remove(&endpoint) {
            Some(kept) if kept.is_same_as(&buffer) => {
                if kept.status() == 0 || kept.rest() == 0 {
                    return Ok(kept.received());
                }
                kept
            }
            _ => Transfer::new(endpoint, kind, packet, buffer),
        };
        transfer.submit(io, limit.saturating_sub(self.in_kernel()))?;
        self.running.insert(endpoint, transfer);
        Ok(UsbTransferReply::Pending)
    }

    fn collect(&mut self, io: &impl Usbfs) {
        loop {
            match io.reap() {
                Ok(urb) => {
                    let endpoint =
                        self.running.iter().find(|(_, t)| std::ptr::eq(t.urb, urb)).map(|(ep, _)| *ep);
                    let Some(endpoint) = endpoint else {
                        self.orphans.retain(|t| !std::ptr::eq(t.urb, urb));
                        continue;
                    };
                    if self.running.get_mut(&endpoint).is_some_and(Transfer::reaped) {
                        self.ended.extend(self.running.remove(&endpoint).map(|t| (endpoint, t)));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.unplugged |= super::is_gone(&e);
                    return;
                }
            }
        }
    }

    /// Goes on with those that wait for room, or have more than the piece that has just ended.
    fn go_on(&mut self, io: &impl Usbfs, limit: usize) {
        let waiting: Vec<u8> =
            self.running.iter().filter(|(_, t)| t.piece.is_none()).map(|(ep, _)| *ep).collect();
        for endpoint in waiting {
            let room = limit.saturating_sub(self.in_kernel());
            let Some(transfer) = self.running.get_mut(&endpoint) else { continue };
            match transfer.submit(io, room) {
                Ok(_) => {}
                Err(e) if super::is_gone(&e) => self.unplugged = true,
                Err(_) => self.end(io, endpoint),
            }
        }
    }

    /// The next transfer that has ended. `limit` is as in [`Self::start`].
    pub(super) fn next(&mut self, io: &impl Usbfs, limit: usize) -> Option<(u8, UsbTransferReply)> {
        self.collect(io);
        self.go_on(io, limit);
        self.ended.pop_front().map(|(endpoint, transfer)| (endpoint, transfer.reply()))
    }

    fn end(&mut self, io: &impl Usbfs, endpoint: u8) {
        let Some(transfer) = self.running.get(&endpoint) else { return };
        if transfer.piece.is_some() {
            // This fails for one that has just ended, which is reaped all the same.
            let _ = io.discard(transfer.urb);
            self.collect(io);
        }
        let Some(mut transfer) = self.running.remove(&endpoint) else { return };
        if transfer.piece.is_some() {
            // With the device gone the kernel has dropped it by itself. Otherwise it still has the pointer.
            self.orphans.push(transfer);
        } else {
            transfer.give_up();
            self.ended.push_back((endpoint, transfer));
        }
    }

    /// Takes a transfer back, so that nothing of it is told any more. With `keep` the guest may go on with
    /// the same read, which then starts with what this one had got.
    pub(super) fn cancel(&mut self, io: &impl Usbfs, endpoint: u8, keep: bool) {
        self.end(io, endpoint);
        if !keep {
            self.kept.remove(&endpoint);
        }
        let Some(at) = self.ended.iter().position(|(ep, _)| *ep == endpoint) else { return };
        let Some((_, transfer)) = self.ended.remove(at) else { return };
        let whole = transfer.status() == 0;
        // The device answers a control request from its start each time, so a part of an answer is of no use.
        let part = endpoint != 0
            && transfer.moved > 0
            && matches!(-transfer.status(), libc::ENOENT | libc::ECONNRESET);
        if keep && transfer.is_in && (whole || part) {
            self.kept.insert(endpoint, transfer);
        }
    }

    /// Ends the transfers of endpoints the kernel is about to take away with all their transfers, which it
    /// would never give back. The guest is told of each as of any other that failed.
    pub(super) fn end_where(&mut self, io: &impl Usbfs, which: impl Fn(u8) -> bool) {
        let endpoints: Vec<u8> = self.running.keys().copied().filter(|ep| *ep != 0 && which(*ep)).collect();
        for endpoint in endpoints {
            self.end(io, endpoint);
        }
        self.kept.retain(|ep, _| !which(*ep));
    }
}

#[cfg(test)]
pub(super) mod tests;
