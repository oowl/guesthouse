// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Transfers in a drive's own sectors, for requests whose memory or place the drive can't take as it is.
//!
//! A guest is told of 512-byte sectors, as QEMU's is, and the drive may have 4096-byte ones. A write of a
//! part of one is then a read of the whole, a change and a write back, and another write to the same
//! sector meanwhile would be undone by it. So every write says which sectors it touches ([`SectorLocks`])
//! and one that has to read first has them alone.

use std::io;
use std::sync::{Condvar, Mutex, PoisonError};

/// Direct I/O takes memory aligned to the device's DMA alignment, which no drive has above a page.
const BOUNCE_ALIGNMENT: usize = 4096;
/// The most one bounced transfer carries, so a large request can't make a large buffer.
pub(super) const BOUNCE_BYTES: usize = 1 << 20;

/// Whole-sector transfers through a buffer of ours, for guest memory the drive can't take directly.
pub(super) trait SectorIo {
    fn read_sectors(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()>;
    fn write_sectors(&self, offset: u64, buffer: &[u8]) -> io::Result<()>;
}

/// Zeroed bytes that start on a page.
pub(super) struct Bounce {
    storage: Vec<u8>,
    start: usize,
    len: usize,
}

impl Bounce {
    pub(super) fn new(len: usize) -> Self {
        let storage = vec![0; len + BOUNCE_ALIGNMENT];
        let start = storage.as_ptr().align_offset(BOUNCE_ALIGNMENT);
        Self { storage, start, len }
    }

    pub(super) fn first(&mut self, len: usize) -> &mut [u8] {
        &mut self.storage[self.start..self.start + self.len.min(len)]
    }
}

/// Where in a list of guest spans a copy has got to.
#[derive(Default)]
struct Place {
    span: usize,
    within: usize,
}

impl Place {
    /// Hands `copy` each piece of the next `len` bytes: the span, where in it, where in the buffer, and
    /// how much. The spans hold at least that much more.
    fn advance<P: Copy>(
        &mut self,
        spans: &[(P, usize)],
        len: usize,
        mut copy: impl FnMut(P, usize, usize, usize),
    ) {
        let mut done = 0;
        while done < len {
            let (pointer, size) = spans[self.span];
            let piece = (size - self.within).min(len - done);
            if piece > 0 {
                copy(pointer, self.within, done, piece);
            }
            done += piece;
            self.within += piece;
            if self.within == size {
                self.span += 1;
                self.within = 0;
            }
        }
    }
}

/// # Safety
/// Each span must be writable for its length.
pub(super) unsafe fn read_bounced(
    io: &impl SectorIo,
    offset: u64,
    spans: &[(*mut u8, usize)],
    total: u64,
) -> io::Result<()> {
    let mut bounce = Bounce::new(total.min(BOUNCE_BYTES as u64) as usize);
    let mut place = Place::default();
    let mut done = 0;
    while done < total {
        let part = bounce.first((total - done).min(BOUNCE_BYTES as u64) as usize);
        io.read_sectors(offset + done, part)?;
        place.advance(spans, part.len(), |span, within, at, len| {
            // SAFETY: the caller's span is writable, `advance` keeps inside both, and the buffer is ours.
            unsafe { std::ptr::copy_nonoverlapping(part[at..at + len].as_ptr(), span.add(within), len) };
        });
        done += part.len() as u64;
    }
    Ok(())
}

/// # Safety
/// Each span must be readable for its length.
pub(super) unsafe fn write_bounced(
    io: &impl SectorIo,
    offset: u64,
    spans: &[(*const u8, usize)],
    total: u64,
) -> io::Result<()> {
    let mut bounce = Bounce::new(total.min(BOUNCE_BYTES as u64) as usize);
    let mut place = Place::default();
    let mut done = 0;
    while done < total {
        let part = bounce.first((total - done).min(BOUNCE_BYTES as u64) as usize);
        place.advance(spans, part.len(), |span, within, at, len| {
            // SAFETY: the caller's span is readable, `advance` keeps inside both, and the buffer is ours.
            unsafe { std::ptr::copy_nonoverlapping(span.add(within), part[at..at + len].as_mut_ptr(), len) };
        });
        io.write_sectors(offset + done, part)?;
        done += part.len() as u64;
    }
    Ok(())
}

pub(super) fn write_zero_sectors(io: &impl SectorIo, offset: u64, total: u64) -> io::Result<()> {
    let mut zeroes = Bounce::new(total.min(BOUNCE_BYTES as u64) as usize);
    let mut done = 0;
    while done < total {
        let part = zeroes.first((total - done).min(BOUNCE_BYTES as u64) as usize);
        io.write_sectors(offset + done, part)?;
        done += part.len() as u64;
    }
    Ok(())
}

/// A request in parts of a sector can't be done past the system's cache, and a guest that was told the
/// sector size has no reason to send one.
pub(super) fn check_sectors(sector: u32, offset: u64, len: u64) -> io::Result<()> {
    if (offset | len).is_multiple_of(u64::from(sector)) {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, format!("I/O is not in whole {sector}-byte sectors")))
}

/// The sectors writes are at work on, in the order they came. One waits only for those before it, so none
/// waits for ever and no two wait for each other.
#[derive(Default)]
pub(super) struct SectorLocks {
    held: Mutex<Held>,
    freed: Condvar,
}

#[derive(Default)]
struct Held {
    next: u64,
    writes: Vec<Write>,
}

#[derive(Clone, Copy)]
struct Write {
    ticket: u64,
    start: u64,
    end: u64,
    /// It reads what is there first, and writes that back.
    alone: bool,
}

impl Write {
    fn keeps_out(&self, other: &Self) -> bool {
        (self.alone || other.alone) && self.start < other.end && other.start < self.end
    }
}

/// Its sectors, until it is dropped, however the write ended.
pub(super) struct SectorsHeld<'a> {
    locks: &'a SectorLocks,
    ticket: u64,
}

impl SectorLocks {
    /// Waits for the writes before this one that must not overlap it.
    pub(super) fn hold(&self, start: u64, end: u64, alone: bool) -> SectorsHeld<'_> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let ticket = held.next;
        held.next += 1;
        let this = Write { ticket, start, end, alone };
        held.writes.push(this);
        while held.writes.iter().any(|before| before.ticket < ticket && before.keeps_out(&this)) {
            held = self.freed.wait(held).unwrap_or_else(PoisonError::into_inner);
        }
        SectorsHeld { locks: self, ticket }
    }
}

impl Drop for SectorsHeld<'_> {
    fn drop(&mut self) {
        let mut held = self.locks.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.writes.retain(|write| write.ticket != self.ticket);
        drop(held);
        self.locks.freed.notify_all();
    }
}

/// The whole sectors around a range.
pub(super) fn around(sector: u64, offset: u64, total: u64) -> (u64, u64) {
    (offset - offset % sector, (offset + total).next_multiple_of(sector))
}

/// Reads a range that starts or ends within a sector.
///
/// # Safety
/// Each span must be writable for its length, and together they must be `total` long.
pub(super) unsafe fn read_in_parts(
    io: &impl SectorIo,
    sector: u32,
    offset: u64,
    spans: &[(*mut u8, usize)],
    total: u64,
) -> io::Result<()> {
    let (start, end) = around(u64::from(sector), offset, total);
    let mut bounce = Bounce::new((end - start).min(BOUNCE_BYTES as u64) as usize);
    let mut place = Place::default();
    let mut at = start;
    while at < end {
        let part = bounce.first((end - at).min(BOUNCE_BYTES as u64) as usize);
        io.read_sectors(at, part)?;
        let from = offset.saturating_sub(at) as usize;
        let to = (offset + total - at).min(part.len() as u64) as usize;
        let wanted = &part[from..to];
        place.advance(spans, wanted.len(), |span, within, at, len| {
            // SAFETY: the caller's span is writable, `advance` keeps inside both, and the buffer is ours.
            unsafe { std::ptr::copy_nonoverlapping(wanted[at..at + len].as_ptr(), span.add(within), len) };
        });
        at += part.len() as u64;
    }
    Ok(())
}

/// Writes a range that starts or ends within a sector, keeping the rest of it. The caller holds
/// [`around`] the range alone. What is kept is read before anything is written, so a drive that can't be
/// read there is left as it was.
///
/// # Safety
/// Each span must be readable for its length, and together they must be `total` long.
pub(super) unsafe fn write_in_parts(
    io: &impl SectorIo,
    sector: u32,
    offset: u64,
    spans: &[(*const u8, usize)],
    total: u64,
) -> io::Result<()> {
    let size = sector as usize;
    let (start, end) = around(u64::from(sector), offset, total);
    let last = end - u64::from(sector);
    let mut kept = Bounce::new(2 * size);
    let (first, second) = kept.first(2 * size).split_at_mut(size);
    if start < offset {
        io.read_sectors(start, first)?;
    }
    let ends_within = offset + total < end;
    if ends_within && (last > start || start == offset) {
        io.read_sectors(last, second)?;
    } else if ends_within {
        // It is all in one sector, which is read already.
        second.copy_from_slice(first);
    }
    let mut bounce = Bounce::new((end - start).min(BOUNCE_BYTES as u64) as usize);
    let mut place = Place::default();
    let mut at = start;
    while at < end {
        let part = bounce.first((end - at).min(BOUNCE_BYTES as u64) as usize);
        let from = offset.saturating_sub(at) as usize;
        let to = (offset + total - at).min(part.len() as u64) as usize;
        part[..from].copy_from_slice(&first[..from]);
        let rest = part.len() - to;
        part[to..].copy_from_slice(&second[size - rest..]);
        let given = &mut part[from..to];
        place.advance(spans, given.len(), |span, within, at, len| {
            // SAFETY: the caller's span is readable, `advance` keeps inside both, and the buffer is ours.
            unsafe { std::ptr::copy_nonoverlapping(span.add(within), given[at..at + len].as_mut_ptr(), len) };
        });
        io.write_sectors(at, part)?;
        at += part.len() as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;

    const SECTOR: u32 = 4096;
    const SIZE: usize = 3 << 20;

    /// A drive that takes whole sectors only, slowly enough that a careless write undoes another's.
    struct Slow {
        bytes: Mutex<Vec<u8>>,
        pause: Duration,
        /// The sector that can't be read, and the write that fails, counted from 1.
        unreadable: Option<u64>,
        failing_write: u64,
        writes: AtomicU64,
    }

    impl Slow {
        fn new(pause: Duration) -> Self {
            let bytes = (0..SIZE).map(|at| (at / 512 % 251) as u8).collect();
            let writes = AtomicU64::new(0);
            Self { bytes: Mutex::new(bytes), pause, unreadable: None, failing_write: 0, writes }
        }

        fn copy(&self) -> Vec<u8> {
            self.bytes.lock().unwrap().clone()
        }
    }

    impl SectorIo for Slow {
        fn read_sectors(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
            check_sectors(SECTOR, offset, buffer.len() as u64)?;
            assert_eq!(buffer.as_ptr().addr() % 4096, 0);
            let end = offset + buffer.len() as u64;
            if self.unreadable.is_some_and(|bad| offset <= bad && bad < end) {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            buffer.copy_from_slice(&self.bytes.lock().unwrap()[offset as usize..end as usize]);
            thread::sleep(self.pause);
            Ok(())
        }

        fn write_sectors(&self, offset: u64, buffer: &[u8]) -> io::Result<()> {
            check_sectors(SECTOR, offset, buffer.len() as u64)?;
            if self.writes.fetch_add(1, Ordering::SeqCst) + 1 == self.failing_write {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let at = offset as usize;
            self.bytes.lock().unwrap()[at..at + buffer.len()].copy_from_slice(buffer);
            Ok(())
        }
    }

    fn write(drive: &Slow, offset: u64, bytes: &[u8]) -> io::Result<()> {
        // In two uneven pieces, as a guest's memory may be.
        let (one, other) = bytes.split_at(bytes.len() / 3);
        let spans = [(one.as_ptr(), one.len()), (other.as_ptr(), other.len())];
        // SAFETY: the spans are all of `bytes`.
        unsafe { write_in_parts(drive, SECTOR, offset, &spans, bytes.len() as u64) }
    }

    #[test]
    fn every_place_and_length_keeps_what_is_around_it_and_reads_back() {
        let drive = Slow::new(Duration::ZERO);
        let whole = BOUNCE_BYTES as u64;
        let mut cases: Vec<(u64, usize)> = Vec::new();
        for first in 0..9 {
            cases.extend((1..=17).map(|count| (4096 * 3 + first * 512, count * 512)));
        }
        // Over the edge of a buffer, ending just before, at and after it.
        cases.extend([
            (512, BOUNCE_BYTES),
            (whole - 512, 1024),
            (whole - 512, BOUNCE_BYTES + 1024),
            (3584, 2 * BOUNCE_BYTES),
            (SIZE as u64 - 512, 512),
        ]);
        for (turn, (offset, len)) in cases.into_iter().enumerate() {
            let before = drive.copy();
            let bytes: Vec<u8> = (0..len).map(|at| (at * 7 + turn) as u8 ^ 0x80).collect();
            write(&drive, offset, &bytes).unwrap();
            let mut wanted = before;
            wanted[offset as usize..offset as usize + len].copy_from_slice(&bytes);
            assert!(drive.copy() == wanted, "{len} at {offset}");

            let mut back = vec![0u8; len];
            let (one, other) = back.split_at_mut(len / 5);
            let spans = [(one.as_mut_ptr(), one.len()), (other.as_mut_ptr(), other.len())];
            // SAFETY: the spans are all of `back`.
            unsafe { read_in_parts(&drive, SECTOR, offset, &spans, len as u64) }.unwrap();
            assert!(back == bytes, "{len} at {offset} back");
        }
    }

    #[test]
    fn writes_to_parts_of_one_sector_at_a_time_all_stay() {
        let drive = Arc::new(Slow::new(Duration::from_micros(50)));
        let locks = Arc::new(SectorLocks::default());
        // Eight guests' sectors in one of the drive's, and a ninth write that spans it and the next.
        let mut threads = Vec::new();
        for part in 0..8u64 {
            let (drive, locks) = (drive.clone(), locks.clone());
            threads.push(thread::spawn(move || {
                for round in 0..60u8 {
                    let offset = 8192 + part * 512;
                    let (start, end) = around(4096, offset, 512);
                    let _held = locks.hold(start, end, true);
                    write(&drive, offset, &[round ^ part as u8; 512]).unwrap();
                    // Only this thread writes it, so any other value here was put back by someone else.
                    let now = drive.copy()[offset as usize];
                    assert_eq!(now, round ^ part as u8);
                }
            }));
        }
        let (whole, whole_locks) = (drive.clone(), locks.clone());
        threads.push(thread::spawn(move || {
            for round in 0..60u8 {
                let _held = whole_locks.hold(12_288, 16_384, false);
                whole.write_sectors(12_288, &[round; 4096]).unwrap();
            }
        }));
        for thread in threads {
            thread.join().unwrap();
        }
        let bytes = drive.copy();
        for part in 0..8 {
            assert!(bytes[8192 + part * 512..][..512].iter().all(|byte| *byte == 59 ^ part as u8), "{part}");
        }
        assert!(bytes[12_288..16_384].iter().all(|byte| *byte == 59));
        assert!(locks.held.lock().unwrap().writes.is_empty());
    }

    #[test]
    fn a_whole_write_waits_for_one_that_reads_first_and_whole_ones_not_for_each_other() {
        let locks = Arc::new(SectorLocks::default());
        let part = locks.hold(0, 4096, true);
        let (sent, came) = std::sync::mpsc::channel();
        let others: Vec<_> = [(0, 8192, "over it"), (4096, 8192, "beside it"), (8192, 12_288, "far from it")]
            .into_iter()
            .map(|(start, end, name)| {
                let (theirs, sent) = (locks.clone(), sent.clone());
                let handle = thread::spawn(move || {
                    let _held = theirs.hold(start, end, false);
                    sent.send(name).unwrap();
                });
                // In this order, so that who waits for whom is known.
                while locks
                    .held
                    .lock()
                    .unwrap()
                    .writes
                    .iter()
                    .all(|write| write.start != start || write.alone)
                    && !handle.is_finished()
                {
                    thread::yield_now();
                }
                handle
            })
            .collect();
        let wait = Duration::from_secs(5);
        let mut free = [came.recv_timeout(wait).unwrap(), came.recv_timeout(wait).unwrap()];
        free.sort_unstable();
        assert_eq!(free, ["beside it", "far from it"]);
        assert!(came.recv_timeout(Duration::from_millis(50)).is_err());
        drop(part);
        assert_eq!(came.recv_timeout(wait).unwrap(), "over it");
        for other in others {
            other.join().unwrap();
        }
    }

    #[test]
    fn a_failure_changes_nothing_beside_the_request_and_lets_go() {
        // The sector at either end can't be read: nothing is written, not even the parts that could be.
        for bad in [4096, 4096 + BOUNCE_BYTES as u64] {
            let drive = Slow { unreadable: Some(bad), ..Slow::new(Duration::ZERO) };
            let before = drive.copy();
            assert!(write(&drive, 4096 + 512, &vec![0xff; BOUNCE_BYTES]).is_err());
            assert!(drive.copy() == before, "sector {bad}");
            assert_eq!(drive.writes.load(Ordering::SeqCst), 0);
        }
        // The second of two writes fails: the first stands, and what was to be kept is as it was.
        let drive = Slow { failing_write: 2, ..Slow::new(Duration::ZERO) };
        let before = drive.copy();
        let locks = SectorLocks::default();
        {
            let _held = locks.hold(4096, 4096 + 2 * BOUNCE_BYTES as u64, true);
            assert!(write(&drive, 4096 + 512, &vec![0xff; BOUNCE_BYTES + 4096]).is_err());
        }
        let after = drive.copy();
        assert!(after[..4608] == before[..4608]);
        assert!(after[4096 + BOUNCE_BYTES..] == before[4096 + BOUNCE_BYTES..]);
        drop(locks.hold(0, u64::MAX, true));

        // One that panics lets go as well.
        let locks = Arc::new(SectorLocks::default());
        let theirs = locks.clone();
        let ended = thread::spawn(move || {
            let _held = theirs.hold(0, 4096, true);
            panic!("in the middle of a write");
        });
        assert!(ended.join().is_err());
        drop(locks.hold(0, 4096, true));
    }
}
