//! A raw disk as an export carries it: how long it is, and the parts of it that hold data, each with where
//! it begins. The holes between them are left out, so a disk takes what the guest has written and not what
//! it could write.
//!
//! It is read as untrusted. The length has a most it can be, and the parts must come in order, touch
//! nothing twice and end inside it, so nothing is written anywhere else and no more than the export holds.
//! A part takes whole blocks of the drive, though, however little is in it: what a disk takes can be hundreds
//! of times its size in the export, so each part is held against the room there is before it is written.

use super::whole::{DataParts, Room, data_of};
use crate::failure::{Failure, Result};
use crate::host::GIB;
use crate::library::MAX_DISK_GIB;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;

/// What a packed disk's name in an export ends in, after the disk's own.
pub(crate) const PACKED_SUFFIX: &str = ".packed";
const MAGIC: [u8; 8] = *b"GHRAW\0\0\x01";
/// The magic and the disk's length.
const HEADER_BYTES: usize = 16;
/// Where a part begins and how long it is.
const PART_BYTES: usize = 16;
/// Two parts closer than this are one, with the zeros between them. Saying where another begins isn't worth
/// it, and a disk of many small files has fewer of them.
const NEAR_BYTES: u64 = 64 << 10;
const SECTOR_BYTES: u64 = 512;
const NOT_A_DISK: &str = "A raw disk in the export is damaged, or a newer Guesthouse wrote it.";

fn pair(one: [u8; 8], other: u64) -> [u8; 16] {
    let mut both = [0; 16];
    both[..8].copy_from_slice(&one);
    both[8..].copy_from_slice(&other.to_le_bytes());
    both
}

fn number(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().unwrap_or_default())
}

/// The parts of a disk that hold data, those that are near each other as one.
struct NearParts<'a> {
    data: DataParts<'a>,
    /// The one after the last that was given.
    ahead: Option<(u64, u64)>,
}

impl<'a> NearParts<'a> {
    fn of(disk: &'a File) -> io::Result<Self> {
        Ok(Self { data: data_of(disk)?, ahead: None })
    }
}

impl Iterator for NearParts<'_> {
    type Item = io::Result<(u64, u64)>;

    fn next(&mut self) -> Option<Self::Item> {
        let (begins, mut long) = match self.ahead.take().map(Ok).or_else(|| self.data.next())? {
            Ok(part) => part,
            Err(error) => return Some(Err(error)),
        };
        for next in self.data.by_ref() {
            match next {
                Ok((at, more)) if at - (begins + long) <= NEAR_BYTES => long = at + more - begins,
                Ok(far) => {
                    self.ahead = Some(far);
                    break;
                }
                Err(error) => return Some(Err(error)),
            }
        }
        Some(Ok((begins, long)))
    }
}

/// A raw disk to pack. Nothing may write to it until it is.
pub(crate) struct Packing {
    disk: File,
    length: u64,
    size: u64,
}

impl Packing {
    pub(crate) fn of(disk: File) -> Result<Self> {
        let mut size = HEADER_BYTES as u64;
        for part in NearParts::of(&disk)? {
            size += PART_BYTES as u64 + part?.1;
        }
        Ok(Self { length: disk.metadata()?.len(), size, disk })
    }

    /// How many bytes [`Self::reader`] gives.
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn reader(&self) -> Result<impl Read + '_> {
        let header = io::Cursor::new(pair(MAGIC, self.length));
        let parts = NearParts::of(&self.disk)?;
        Ok(header.chain(Packed { disk: &self.disk, parts, head: None, at: 0, left: 0 }))
    }
}

/// The parts, one after another, each after its words.
struct Packed<'a> {
    disk: &'a File,
    parts: NearParts<'a>,
    /// The words of the part it is at. None before the first.
    head: Option<io::Cursor<[u8; PART_BYTES]>>,
    at: u64,
    left: u64,
}

impl Read for Packed<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            let Some((begins, long)) = self.parts.next().transpose()? else { return Ok(0) };
            self.head = Some(io::Cursor::new(pair(begins.to_le_bytes(), long)));
            (self.at, self.left) = (begins, long);
        }
        let said = self.head.as_mut().map_or(Ok(0), |head| head.read(out))?;
        if said > 0 || out.is_empty() {
            return Ok(said);
        }
        let most = out.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let got = self.disk.read_at(&mut out[..most], self.at)?;
        if got == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the disk got shorter"));
        }
        (self.at, self.left) = (self.at + got as u64, self.left - got as u64);
        Ok(got)
    }
}

/// Writes a packed disk out as the raw one it was, into a new, empty file.
pub(crate) struct Unpacking<'a> {
    disk: &'a File,
    room: &'a mut Room,
    /// Where the last block a part takes ends.
    taken: u64,
    /// The header or a part's words, as far as they have come.
    words: Vec<u8>,
    /// None until the header is in.
    length: Option<u64>,
    /// Where the next byte goes, and how many of this part are still to come.
    at: u64,
    left: u64,
}

impl<'a> Unpacking<'a> {
    pub(crate) fn into(disk: &'a File, room: &'a mut Room) -> Self {
        Self { disk, room, taken: 0, words: Vec::new(), length: None, at: 0, left: 0 }
    }

    /// Takes the room for a part, or refuses it. Parts that share a block take it once.
    fn take_room(&mut self, begins: u64, ends: u64) -> io::Result<()> {
        let from = (begins - begins % self.room.block()).max(self.taken);
        self.taken = ends.next_multiple_of(self.room.block());
        self.room.take(self.taken - from)
    }

    /// Whether all of a disk has come.
    pub(crate) fn finish(self) -> Result<()> {
        if self.length.is_none() || self.left > 0 || !self.words.is_empty() {
            return Err(Failure::new(NOT_A_DISK));
        }
        Ok(())
    }

    /// Takes the header, or a part's words, once all of them are in.
    fn take_words(&mut self) -> io::Result<()> {
        let damaged = || io::Error::other(NOT_A_DISK);
        let (first, second) = (&self.words[..8], number(&self.words[8..]));
        match self.length {
            None => {
                let most = u64::from(MAX_DISK_GIB) * GIB;
                if first != MAGIC || second == 0 || second > most || !second.is_multiple_of(SECTOR_BYTES) {
                    return Err(damaged());
                }
                self.disk.set_len(second)?;
                self.length = Some(second);
            }
            Some(length) => {
                let begins = number(first);
                let ends = begins.checked_add(second).filter(|ends| *ends <= length);
                if begins < self.at || second == 0 || ends.is_none() {
                    return Err(damaged());
                }
                self.take_room(begins, begins + second)?;
                (self.at, self.left) = (begins, second);
            }
        }
        self.words.clear();
        Ok(())
    }
}

impl Write for Unpacking<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.left == 0 {
            let took = bytes.len().min(HEADER_BYTES - self.words.len());
            self.words.extend_from_slice(&bytes[..took]);
            if self.words.len() == HEADER_BYTES {
                self.take_words()?;
            }
            return Ok(took);
        }
        let most = bytes.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let wrote = self.disk.write_at(&bytes[..most], self.at)?;
        (self.at, self.left) = (self.at + wrote as u64, self.left - wrote as u64);
        Ok(wrote)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_image::whole::taken_bytes;
    use crate::disk_image::whole::tests::{both_kinds_of_drive, sparse, with_only};
    use crate::testing::Scratch;
    use std::fs;

    const MIB: u64 = 1 << 20;

    fn unpacked(scratch: &Scratch, bytes: &[u8]) -> Result<std::path::PathBuf> {
        let to = scratch.path("unpacked.raw");
        let file = File::create(&to).unwrap();
        // A drive with 1 MiB to use.
        let mut room = with_only(1.0 / 1024.0, || Room::of(scratch.root()))?;
        let mut unpacking = Unpacking::into(&file, &mut room);
        // In pieces that end anywhere.
        for piece in bytes.chunks(4099) {
            unpacking.write_all(piece)?;
        }
        unpacking.finish().map(|()| to)
    }

    #[test]
    fn a_packed_disk_is_as_small_as_what_it_holds_and_the_same_when_it_is_unpacked() {
        for (scratch, _) in both_kinds_of_drive() {
            let disk = scratch.path("disk.raw");
            sparse(&disk, 128, 7);
            let near = File::options().write(true).open(&disk).unwrap();
            near.write_all_at(&[8; 4096], 65536 + 8192).unwrap();
            let packing = Packing::of(File::open(&disk).unwrap()).unwrap();
            let parts = NearParts::of(&packing.disk).unwrap().count();
            assert_eq!(parts, 2, "what is near is one");
            let mut packed = Vec::new();
            packing.reader().unwrap().read_to_end(&mut packed).unwrap();
            assert_eq!(packed.len() as u64, packing.size());
            assert!(packing.size() < MIB);
            let back = unpacked(&scratch, &packed).unwrap();
            assert!(fs::read(&back).unwrap() == fs::read(&disk).unwrap());
            assert!(taken_bytes(&back).unwrap() < MIB);
        }
    }

    #[test]
    fn an_empty_disk_is_only_its_length() {
        let scratch = Scratch::new();
        let disk = scratch.path("disk.raw");
        File::create(&disk).unwrap().set_len(MIB).unwrap();
        let packing = Packing::of(File::open(&disk).unwrap()).unwrap();
        let mut packed = Vec::new();
        packing.reader().unwrap().read_to_end(&mut packed).unwrap();
        assert_eq!(packed.len(), HEADER_BYTES);
        assert_eq!(fs::metadata(unpacked(&scratch, &packed).unwrap()).unwrap().len(), MIB);
    }

    #[test]
    fn one_that_reaches_past_itself_or_says_too_much_is_refused() {
        let scratch = Scratch::new();
        let header = |length: u64| pair(MAGIC, length).to_vec();
        let part = |begins: u64, long: u64| pair(begins.to_le_bytes(), long).to_vec();
        let filled = |begins, long: u64| [part(begins, long), vec![1; long as usize]].concat();
        let good = [header(4096), filled(0, 512), filled(512, 8)].concat();
        unpacked(&scratch, &good).unwrap();
        for (bad, why) in [
            (Vec::new(), "nothing"),
            (good[..good.len() - 1].to_vec(), "cut short"),
            (header(4096)[..15].to_vec(), "half a header"),
            ([b"QFI\xfb".to_vec(), vec![0; 60]].concat(), "something else"),
            (header(0), "no length"),
            (header(4097), "half a sector"),
            (header(u64::from(MAX_DISK_GIB) * GIB + 512), "too long"),
            ([header(4096), filled(4000, 97)].concat(), "past the end"),
            ([header(4096), part(u64::MAX, 2)].concat(), "past every end"),
            ([header(4096), part(0, 0)].concat(), "an empty part"),
            ([header(4096), filled(512, 512), filled(0, 512)].concat(), "out of order"),
            ([header(4096), filled(0, 512), filled(511, 1)].concat(), "twice"),
        ] {
            assert!(unpacked(&scratch, &bad).is_err(), "{why}");
        }
    }

    /// Seventeen bytes of the export for each block of the drive.
    #[test]
    fn a_disk_of_many_tiny_parts_is_held_against_the_room_it_really_takes() {
        let scratch = Scratch::new();
        let mut bytes = pair(MAGIC, 64 * MIB).to_vec();
        for block in 0..1000u64 {
            bytes.extend(pair((block * 2 * 4096).to_le_bytes(), 1));
            bytes.push(1);
        }
        let refused = unpacked(&scratch, &bytes).unwrap_err().0;
        assert!(refused.contains("more room than there is"), "{refused}");
        // Those of one block share it.
        let mut bytes = pair(MAGIC, 64 * MIB).to_vec();
        for at in 0..1000u64 {
            bytes.extend(pair((at * 2).to_le_bytes(), 1));
            bytes.push(1);
        }
        unpacked(&scratch, &bytes).unwrap();
    }
}
