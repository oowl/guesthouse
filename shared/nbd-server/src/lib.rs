//! A small NBD server with one disk, so QEMU can use a disk the host makes out of anything that
//! reads and writes blocks. The Linux host uses it to give a guest a disk made around some of the
//! PC's partitions (see `guesthouse-drive-layout`), served over a socket QEMU is handed.
//!
//! The fixed newstyle handshake, `NBD_OPT_GO` (and `INFO`, `EXPORT_NAME`, `LIST`, `ABORT`), simple
//! replies only, and reads, writes (with FUA) and flushes. Requests are done one at a time in the
//! order they come. Everything the client asks for that isn't here, such as structured replies or
//! extended headers, is answered as unsupported, which a client must take. The protocol is
//! <https://github.com/NetworkBlockDevice/nbd/blob/master/doc/proto.md>.

mod buffer;
pub mod protocol;

use buffer::Aligned;
use protocol::*;
use std::io::{self, BufReader, BufWriter, Read, Write};

/// The most bytes one read or write may carry. The client is told it, and QEMU splits larger ones.
pub const MAX_TRANSFER: u32 = 8 << 20;
/// How much of the stream is read and written at a time.
const STREAM_BUFFER: usize = 64 << 10;
/// The most an option's data may be. The longest a client has reason to send is a name, which NBD
/// holds to 4096 bytes, and the info requests after it.
const MAX_OPTION: u32 = 8 << 10;

/// What the disk is made of. Reads and writes are whole blocks, in a buffer aligned to 4096 bytes.
pub trait BlockDevice {
    fn block_size(&self) -> u32;
    fn blocks(&self) -> u64;
    fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError>;
    fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError>;
    fn flush(&self) -> Result<(), BlockError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockError {
    OutOfRange,
    /// The blocks can't be written, which the client is told as `EPERM`.
    Refused,
    Failed(String),
}

impl BlockError {
    fn code(&self) -> u32 {
        match self {
            BlockError::OutOfRange => EINVAL,
            BlockError::Refused => EPERM,
            BlockError::Failed(_) => EIO,
        }
    }
}

/// How a connection ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// The client said it was done, in the handshake or after.
    Done,
    /// The stream closed.
    Closed,
}

/// Serves `disk` over the stream, from the server's greeting to the client's last request. An
/// error is the stream's, or a client that broke the protocol, after which nothing more can be said.
pub fn serve<R: Read, W: Write, D: BlockDevice + ?Sized>(
    reader: R,
    writer: W,
    disk: &D,
) -> io::Result<Ended> {
    let mut reader = BufReader::with_capacity(STREAM_BUFFER, reader);
    let mut writer = BufWriter::with_capacity(STREAM_BUFFER, writer);
    let ended = match handshake(&mut reader, &mut writer, disk) {
        Ok(true) => transmission(&mut reader, &mut writer, disk),
        Ok(false) => Ok(Ended::Done),
        Err(error) => Err(error),
    };
    match ended {
        Err(error) if went(&error) => Ok(Ended::Closed),
        ended => ended,
    }
}

/// Whether the client went without a word: the stream ended, or a client that was killed reset it.
fn went(error: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
    matches!(error.kind(), UnexpectedEof | ConnectionReset | BrokenPipe)
}

fn broken(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the client broke the protocol: {what}"))
}

fn read_u16(reader: &mut impl Read) -> io::Result<u16> {
    let mut bytes = [0; 2];
    reader.read_exact(&mut bytes)?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}

fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

fn size_of<D: BlockDevice + ?Sized>(disk: &D) -> u64 {
    disk.blocks() * u64::from(disk.block_size())
}

/// What the client is told of the disk: it takes flushes, and FUA on a write.
const TRANSMISSION_FLAGS: u16 = FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_FUA;

/// The greeting and the options. True once the client goes on to use the disk, false if it ends.
fn handshake<D: BlockDevice + ?Sized>(
    reader: &mut impl Read,
    writer: &mut impl Write,
    disk: &D,
) -> io::Result<bool> {
    writer.write_all(&NBDMAGIC.to_be_bytes())?;
    writer.write_all(&IHAVEOPT.to_be_bytes())?;
    writer.write_all(&(FLAG_FIXED_NEWSTYLE | FLAG_NO_ZEROES).to_be_bytes())?;
    writer.flush()?;
    let client_flags = read_u32(reader)?;
    if client_flags & !(CLIENT_FIXED_NEWSTYLE | CLIENT_NO_ZEROES) != 0 {
        return Err(broken("unknown client flags"));
    }
    loop {
        if read_u64(reader)? != IHAVEOPT {
            return Err(broken("an option without its magic"));
        }
        let option = read_u32(reader)?;
        let length = read_u32(reader)?;
        if length > MAX_OPTION {
            return Err(broken("an option too long"));
        }
        let mut data = vec![0; length as usize];
        reader.read_exact(&mut data)?;
        match option {
            OPT_EXPORT_NAME => {
                writer.write_all(&size_of(disk).to_be_bytes())?;
                writer.write_all(&TRANSMISSION_FLAGS.to_be_bytes())?;
                if client_flags & CLIENT_NO_ZEROES == 0 {
                    writer.write_all(&[0; 124])?;
                }
                writer.flush()?;
                return Ok(true);
            }
            OPT_ABORT => {
                option_reply(writer, option, REP_ACK, &[])?;
                writer.flush()?;
                return Ok(false);
            }
            OPT_LIST => {
                // One disk, with no name: QEMU's default.
                option_reply(writer, option, REP_SERVER, &0u32.to_be_bytes())?;
                option_reply(writer, option, REP_ACK, &[])?;
            }
            OPT_INFO | OPT_GO => {
                if !go_is_whole(&data) {
                    option_reply(writer, option, REP_ERR_INVALID, &[])?;
                } else {
                    let mut export = INFO_EXPORT.to_be_bytes().to_vec();
                    export.extend(size_of(disk).to_be_bytes());
                    export.extend(TRANSMISSION_FLAGS.to_be_bytes());
                    option_reply(writer, option, REP_INFO, &export)?;
                    let block = disk.block_size();
                    let mut sizes = INFO_BLOCK_SIZE.to_be_bytes().to_vec();
                    // The smallest is a block, as a device opened past the system's cache takes
                    // nothing less; the best a page, or the block if that's larger.
                    sizes.extend(block.to_be_bytes());
                    sizes.extend(block.max(4096).to_be_bytes());
                    sizes.extend(MAX_TRANSFER.to_be_bytes());
                    option_reply(writer, option, REP_INFO, &sizes)?;
                    option_reply(writer, option, REP_ACK, &[])?;
                    if option == OPT_GO {
                        writer.flush()?;
                        return Ok(true);
                    }
                }
            }
            _ => option_reply(writer, option, REP_ERR_UNSUP, &[])?,
        }
        writer.flush()?;
    }
}

/// Whether `NBD_OPT_GO`'s data holds what it says: a name, then a count of info requests and that
/// many of them. Any name is this disk.
fn go_is_whole(data: &[u8]) -> bool {
    let Some(name) = data.get(..4) else { return false };
    let name = u32::from_be_bytes([name[0], name[1], name[2], name[3]]) as usize;
    let Some(count) = data.get(4 + name..6 + name) else { return false };
    let count = u16::from_be_bytes([count[0], count[1]]) as usize;
    data.len() == 6 + name + 2 * count
}

fn option_reply(writer: &mut impl Write, option: u32, reply: u32, data: &[u8]) -> io::Result<()> {
    writer.write_all(&OPTION_REPLY_MAGIC.to_be_bytes())?;
    writer.write_all(&option.to_be_bytes())?;
    writer.write_all(&reply.to_be_bytes())?;
    writer.write_all(&(data.len() as u32).to_be_bytes())?;
    writer.write_all(data)
}

fn simple_reply(writer: &mut impl Write, error: u32, cookie: u64) -> io::Result<()> {
    writer.write_all(&SIMPLE_REPLY_MAGIC.to_be_bytes())?;
    writer.write_all(&error.to_be_bytes())?;
    writer.write_all(&cookie.to_be_bytes())
}

/// The first block and the count of a request, if it's whole blocks within the disk and not more
/// than the client was told.
fn blocks_of<D: BlockDevice + ?Sized>(disk: &D, offset: u64, length: u32) -> Option<u64> {
    let block = u64::from(disk.block_size());
    let whole = offset.is_multiple_of(block) && u64::from(length).is_multiple_of(block);
    let within = offset.checked_add(u64::from(length)).is_some_and(|end| end <= size_of(disk));
    (whole && within && length <= MAX_TRANSFER).then_some(offset / block)
}

fn transmission<D: BlockDevice + ?Sized>(
    reader: &mut impl Read,
    writer: &mut impl Write,
    disk: &D,
) -> io::Result<Ended> {
    let mut buffer = Aligned::new();
    loop {
        if read_u32(reader)? != REQUEST_MAGIC {
            return Err(broken("a request without its magic"));
        }
        let flags = read_u16(reader)?;
        let kind = read_u16(reader)?;
        let cookie = read_u64(reader)?;
        let offset = read_u64(reader)?;
        let length = read_u32(reader)?;
        match kind {
            CMD_READ => {
                let Some(lba) = blocks_of(disk, offset, length) else {
                    simple_reply(writer, EINVAL, cookie)?;
                    writer.flush()?;
                    continue;
                };
                let data = buffer.get(length as usize);
                match disk.read(lba, data) {
                    Ok(()) => {
                        simple_reply(writer, 0, cookie)?;
                        writer.write_all(data)?;
                    }
                    Err(error) => simple_reply(writer, error.code(), cookie)?,
                }
            }
            CMD_WRITE => {
                // The data comes whatever the request, so a request too long to take ends the
                // connection rather than be read.
                if length > MAX_TRANSFER {
                    return Err(broken("a write longer than the client was told"));
                }
                let data = buffer.get(length as usize);
                reader.read_exact(data)?;
                let done = match blocks_of(disk, offset, length) {
                    None => Err(BlockError::OutOfRange),
                    Some(lba) => disk
                        .write(lba, data)
                        .and_then(|()| if flags & CMD_FLAG_FUA != 0 { disk.flush() } else { Ok(()) }),
                };
                simple_reply(writer, done.err().map_or(0, |error| error.code()), cookie)?;
            }
            CMD_FLUSH => {
                let done = disk.flush();
                simple_reply(writer, done.err().map_or(0, |error| error.code()), cookie)?;
            }
            CMD_DISC => {
                writer.flush()?;
                return Ok(Ended::Done);
            }
            // Nothing else was offered. None of these carries data, so the next request follows.
            CMD_WRITE_ZEROES | CMD_TRIM | CMD_CACHE | CMD_BLOCK_STATUS => {
                simple_reply(writer, EINVAL, cookie)?;
            }
            _ => return Err(broken("an unknown request")),
        }
        writer.flush()?;
    }
}

#[cfg(test)]
mod tests;
