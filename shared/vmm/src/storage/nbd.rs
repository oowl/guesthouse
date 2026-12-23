// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Some of a host drive's partitions as the guest's disk: a client for the `guesthouse-partitions` at
//! the other end of a socket the launcher handed over, which serves the disk made around them in NBD.
//! It is the same server QEMU's own NBD client uses, so nothing outside the chosen partitions can be
//! written from here either.
//!
//! One request at a time, as the server does them in order anyway. The socket is the only thing used, so
//! confinement needs nothing added for it.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use guesthouse_nbd_server::protocol::*;

use super::sectors::{SectorIo, check_sectors, read_bounced, write_bounced, write_zero_sectors};
use super::{BlockBackend, check_range, checked_len};

/// How long the server gets for each word of the handshake. Afterwards a slow drive may take its time.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);
/// The answers to `NBD_OPT_GO` are two infos and an ack.
const MOST_OPTION_REPLIES: usize = 16;
const MOST_REPLY_BYTES: u32 = 4096;
const FLAG_READ_ONLY: u16 = 1 << 1;
const REP_ERR: u32 = 1 << 31;

fn broken(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the partitions' server broke the protocol: {what}"))
}

fn read_words<const N: usize>(stream: &mut UnixStream) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_u16(stream: &mut UnixStream) -> io::Result<u16> {
    Ok(u16::from_be_bytes(read_words(stream)?))
}

fn read_u32(stream: &mut UnixStream) -> io::Result<u32> {
    Ok(u32::from_be_bytes(read_words(stream)?))
}

fn read_u64(stream: &mut UnixStream) -> io::Result<u64> {
    Ok(u64::from_be_bytes(read_words(stream)?))
}

struct Export {
    bytes: u64,
    flags: u16,
    block: u32,
    preferred: u32,
}

fn handshake(stream: &mut UnixStream) -> io::Result<Export> {
    if read_u64(stream)? != NBDMAGIC || read_u64(stream)? != IHAVEOPT {
        return Err(broken("no greeting"));
    }
    if read_u16(stream)? & FLAG_FIXED_NEWSTYLE == 0 {
        return Err(broken("an old handshake"));
    }
    let mut hello = (CLIENT_FIXED_NEWSTYLE | CLIENT_NO_ZEROES).to_be_bytes().to_vec();
    hello.extend(IHAVEOPT.to_be_bytes());
    hello.extend(OPT_GO.to_be_bytes());
    // The export with no name, and one thing asked of it: its block sizes.
    let mut data = 0u32.to_be_bytes().to_vec();
    data.extend(1u16.to_be_bytes());
    data.extend(INFO_BLOCK_SIZE.to_be_bytes());
    hello.extend((data.len() as u32).to_be_bytes());
    hello.extend(data);
    stream.write_all(&hello)?;

    let mut export = None;
    let mut sizes = None;
    for _ in 0..MOST_OPTION_REPLIES {
        if read_u64(stream)? != OPTION_REPLY_MAGIC || read_u32(stream)? != OPT_GO {
            return Err(broken("an answer to nothing asked"));
        }
        let reply = read_u32(stream)?;
        let length = read_u32(stream)?;
        if length > MOST_REPLY_BYTES {
            return Err(broken("an answer too long"));
        }
        let mut data = vec![0; length as usize];
        stream.read_exact(&mut data)?;
        match reply {
            REP_ACK => {
                let (bytes, flags) = export.ok_or_else(|| broken("a disk with no size"))?;
                let (block, preferred) = sizes.ok_or_else(|| broken("a disk with no block size"))?;
                return Ok(Export { bytes, flags, block, preferred });
            }
            REP_INFO => match data.as_slice() {
                [0, 0, rest @ ..] if rest.len() == 10 => {
                    let bytes = u64::from_be_bytes(rest[..8].try_into().expect("eight bytes"));
                    export = Some((bytes, u16::from_be_bytes([rest[8], rest[9]])));
                }
                [0, 3, rest @ ..] if rest.len() == 12 => {
                    let word = |at: usize| {
                        u32::from_be_bytes(rest[at..at + 4].try_into().expect("four bytes of twelve"))
                    };
                    sizes = Some((word(0), word(4)));
                }
                _ => {}
            },
            _ if reply & REP_ERR != 0 => return Err(broken("the disk was refused")),
            _ => return Err(broken("an unknown answer")),
        }
    }
    Err(broken("answers without end"))
}

pub struct NbdBackend {
    /// `None` once the server has gone or lost the thread, after which every request fails.
    stream: Mutex<Option<UnixStream>>,
    export: Export,
    serial: String,
}

impl NbdBackend {
    pub fn connect(mut stream: UnixStream, serial: String) -> io::Result<Self> {
        // This also fails on anything that is no socket.
        stream.set_read_timeout(Some(HANDSHAKE_WAIT))?;
        stream.set_write_timeout(Some(HANDSHAKE_WAIT))?;
        let export = handshake(&mut stream)?;
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(None)?;
        if !export.block.is_power_of_two() || !(512..=4096).contains(&export.block) {
            return Err(broken("a block size no guest takes"));
        }
        if export.bytes == 0 || !export.bytes.is_multiple_of(u64::from(export.block)) {
            return Err(broken("a size that is not whole blocks"));
        }
        // Without it a guest would be told its data is safe when it isn't.
        if export.flags & FLAG_SEND_FLUSH == 0 {
            return Err(broken("no flush"));
        }
        Ok(Self { stream: Mutex::new(Some(stream)), export, serial })
    }

    /// One request and its answer, with `out` sent after it and `back` filled from what follows.
    fn ask(&self, kind: u16, offset: u64, length: u32, out: &[u8], back: &mut [u8]) -> io::Result<()> {
        let mut held = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        let stream = held.as_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "the program that serves the partitions has gone")
        })?;
        match exchange(stream, kind, offset, length, out, back) {
            Ok(0) => Ok(()),
            // The protocol's numbers for these are Linux's.
            Ok(code) => Err(io::Error::from_raw_os_error(code.min(4095) as i32)),
            Err(error) => {
                *held = None;
                Err(error)
            }
        }
    }
}

/// The server's error code, 0 for none. An `Err` leaves the stream of no use.
fn exchange(
    stream: &mut UnixStream,
    kind: u16,
    offset: u64,
    length: u32,
    out: &[u8],
    back: &mut [u8],
) -> io::Result<u32> {
    let mut request = [0u8; 28];
    request[..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
    request[6..8].copy_from_slice(&kind.to_be_bytes());
    // With one request at a time, the offset tells an answer to the last one from this one's well enough.
    request[8..16].copy_from_slice(&offset.to_be_bytes());
    request[16..24].copy_from_slice(&offset.to_be_bytes());
    request[24..28].copy_from_slice(&length.to_be_bytes());
    stream.write_all(&request)?;
    stream.write_all(out)?;
    if read_u32(stream)? != SIMPLE_REPLY_MAGIC {
        return Err(broken("an answer without its magic"));
    }
    let code = read_u32(stream)?;
    if read_u64(stream)? != offset {
        return Err(broken("an answer to another request"));
    }
    if code == 0 {
        stream.read_exact(back)?;
    }
    Ok(code)
}

impl Drop for NbdBackend {
    fn drop(&mut self) {
        // Said for its log's sake: the closed socket ends it too.
        if let Some(stream) = self.stream.get_mut().unwrap_or_else(PoisonError::into_inner) {
            let mut request = [0u8; 28];
            request[..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
            request[6..8].copy_from_slice(&CMD_DISC.to_be_bytes());
            let _ = stream.write_all(&request);
        }
    }
}

impl SectorIo for NbdBackend {
    fn read_sectors(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.ask(CMD_READ, offset, buffer.len() as u32, &[], buffer)
    }

    fn write_sectors(&self, offset: u64, buffer: &[u8]) -> io::Result<()> {
        self.ask(CMD_WRITE, offset, buffer.len() as u32, buffer, &mut [])
    }
}

impl BlockBackend for NbdBackend {
    fn capacity_bytes(&self) -> u64 {
        self.export.bytes
    }

    /// The made disk's own, unlike a whole drive's: its table was made for this one, and one of 4096-byte
    /// blocks has never been readable at the 512 QEMU's `ide-hd` tells its guest.
    fn logical_block_size(&self) -> u32 {
        self.export.block
    }

    fn physical_block_size(&self) -> u32 {
        let preferred = self.export.preferred;
        if preferred.is_power_of_two() { preferred.clamp(self.export.block, 4096) } else { self.export.block }
    }

    fn discard_granularity(&self) -> u32 {
        self.physical_block_size()
    }

    fn writeback(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        self.export.flags & FLAG_READ_ONLY != 0
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        let total = checked_len(self.export.bytes, offset, slices)?;
        check_sectors(self.export.block, offset, total)?;
        // SAFETY: the caller's spans are writable.
        unsafe { read_bounced(self, offset, slices, total) }
    }

    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        let total = checked_len(self.export.bytes, offset, slices)?;
        check_sectors(self.export.block, offset, total)?;
        // SAFETY: the caller's spans are readable.
        unsafe { write_bounced(self, offset, slices, total) }
    }

    fn flush(&self) -> io::Result<()> {
        self.ask(CMD_FLUSH, 0, 0, &[], &mut [])
    }

    /// The server offers no trim, as QEMU finds too, and discard is only advice.
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        check_range(self.export.bytes, offset, len)
    }

    fn write_zeroes(&self, offset: u64, len: u64, _unmap: bool) -> io::Result<()> {
        check_range(self.export.bytes, offset, len)?;
        check_sectors(self.export.block, offset, len)?;
        write_zero_sectors(self, offset, len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_nbd_server::{BlockDevice, BlockError, Ended, serve};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    const BLOCKS: u64 = 1024;

    /// A disk whose first eight blocks can't be written, as a made disk's table can't.
    struct Disk {
        block: u32,
        bytes: Mutex<Vec<u8>>,
        flushes: Mutex<u32>,
    }

    impl BlockDevice for Disk {
        fn block_size(&self) -> u32 {
            self.block
        }

        fn blocks(&self) -> u64 {
            BLOCKS
        }

        fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            let at = (lba * u64::from(self.block)) as usize;
            buffer.copy_from_slice(&self.bytes.lock().unwrap()[at..at + buffer.len()]);
            Ok(())
        }

        fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
            if lba < 8 {
                return Err(BlockError::Refused);
            }
            let at = (lba * u64::from(self.block)) as usize;
            self.bytes.lock().unwrap()[at..at + buffer.len()].copy_from_slice(buffer);
            Ok(())
        }

        fn flush(&self) -> Result<(), BlockError> {
            *self.flushes.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn served(block: u32) -> (Arc<Disk>, NbdBackend, JoinHandle<Ended>) {
        let bytes = Mutex::new(vec![7; (BLOCKS * u64::from(block)) as usize]);
        let disk = Arc::new(Disk { block, bytes, flushes: Mutex::new(0) });
        let (ours, theirs) = UnixStream::pair().unwrap();
        let serving = disk.clone();
        let server =
            thread::spawn(move || serve(theirs.try_clone().unwrap(), theirs, serving.as_ref()).unwrap());
        (disk, NbdBackend::connect(ours, "gh1".into()).unwrap(), server)
    }

    #[test]
    fn the_real_server_s_disk_is_read_written_and_flushed_in_its_own_blocks() {
        for block in [512u32, 4096] {
            let (disk, drive, server) = served(block);
            assert_eq!(drive.capacity_bytes(), BLOCKS * u64::from(block));
            assert_eq!((drive.logical_block_size(), drive.physical_block_size()), (block, 4096));
            assert!(drive.writeback() && !drive.read_only());

            let bytes: Vec<u8> = (0..4 * block as usize).map(|at| (at / 3) as u8).collect();
            let (one, other) = bytes.split_at(100);
            let offset = 16 * u64::from(block);
            // SAFETY: the spans are pieces of `bytes`.
            unsafe { drive.writev(offset, &[(one.as_ptr(), 100), (other.as_ptr(), other.len())]) }.unwrap();
            drive.write_zeroes(offset + u64::from(block), u64::from(block), true).unwrap();
            drive.discard(offset, u64::from(block)).unwrap();
            drive.flush().unwrap();
            assert_eq!(*disk.flushes.lock().unwrap(), 1);

            let mut back = vec![9u8; bytes.len()];
            // SAFETY: the span is all of `back`.
            unsafe { drive.readv(offset, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
            let mut wanted = bytes.clone();
            wanted[block as usize..2 * block as usize].fill(0);
            assert!(back == wanted, "{block}-byte blocks");
            drop(drive);
            assert_eq!(server.join().unwrap(), Ended::Done);
        }
    }

    #[test]
    fn a_refused_write_fails_alone_and_a_server_that_goes_fails_everything_after() {
        let (_disk, drive, server) = served(512);
        let sector = [1u8; 512];
        // SAFETY: the span is live and readable.
        let refused = unsafe { drive.writev(0, &[(sector.as_ptr(), 512)]) }.unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
        // SAFETY: as above.
        unsafe { drive.writev(8 * 512, &[(sector.as_ptr(), 512)]) }.unwrap();
        // SAFETY: as above, and refused before anything is sent.
        assert!(unsafe { drive.writev(100, &[(sector.as_ptr(), 512)]) }.is_err());

        let held = drive.stream.lock().unwrap();
        held.as_ref().unwrap().shutdown(std::net::Shutdown::Both).unwrap();
        drop(held);
        assert!(drive.flush().is_err());
        assert!(drive.stream.lock().unwrap().is_none());
        assert_eq!(drive.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        drop(server);
    }

    #[test]
    fn a_stream_that_is_no_nbd_server_is_refused() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(&[0x41; 64]).unwrap();
        assert!(NbdBackend::connect(ours, "gh1".into()).is_err());
    }
}
