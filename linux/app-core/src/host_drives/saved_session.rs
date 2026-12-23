//! Whether a Windows left its session on a drive: it hibernated, or shut down with Fast Startup on. The
//! next boot takes that session up before anything can be asked of it, so it's looked for on the drive
//! itself, in the first bytes of `hiberfil.sys`. NTFS is only read here, and only as far as that file.

use super::SECTOR_BYTES;
use crate::context::Context;
use crate::machine::sorted_names;
use crate::usb::sysfs_text;
use std::fs::File;
use std::os::unix::fs::FileExt;

const FILE_NAME: &str = "hiberfil.sys";
/// What the file starts with while there is a session in it, in capitals since Windows 8.
const SESSION: &[u8] = b"hibr";
const OEM_AT: usize = 3;
const NTFS: &[u8] = b"NTFS    ";
/// NTFS keeps the last two bytes of each of these apart, whatever the drive's sectors are.
const STRIDE: usize = 512;
/// The records of the table of files itself, and of the root folder.
const FILE_TABLE: u64 = 0;
const ROOT_FOLDER: u64 = 5;
const RECORD_BITS: u64 = (1 << 48) - 1;
const ATTRIBUTE_LIST: u32 = 0x20;
const DATA: u32 = 0x80;
const INDEX_ROOT: u32 = 0x90;
const INDEX_ALLOCATION: u32 = 0xa0;
const ATTRIBUTES_END: u32 = 0xffff_ffff;
/// More than any of these has, so that a damaged drive can't have everything read.
const LARGEST_READ: u64 = 1 << 20;
const MOST_BLOCKS: usize = 4096;
/// The drive is open for direct reads, which need whole sectors to an address of their size.
const PAGE: usize = 4096;

#[repr(align(4096))]
struct Page([u8; PAGE]);

fn number(bytes: &[u8], at: usize, width: usize) -> Option<u64> {
    let mut wide = [0; 8];
    wide.get_mut(..width)?.copy_from_slice(bytes.get(at..at.checked_add(width)?)?);
    Some(u64::from_le_bytes(wide))
}

/// `number` as a length or a place in `bytes`.
fn place(bytes: &[u8], at: usize, width: usize) -> Option<usize> {
    usize::try_from(number(bytes, at, width)?).ok()
}

/// Clusters of a file that are together on the drive: where in the file, and where on the drive.
struct Run {
    at: u64,
    on_drive: u64,
    clusters: u64,
}

struct Volume<'a> {
    file: &'a File,
    /// Where the partition is on the drive, in bytes.
    start: u64,
    cluster: u64,
    record: usize,
    file_table: Vec<Run>,
}

/// Whether a partition of the drive the kernel calls `name`, open as `file`, holds a saved session. One
/// that can't be read, as BitLocker's can't, holds none that is seen here.
pub(super) fn is_on(context: &Context, name: &str, file: &File) -> bool {
    let folder = context.block_devices.join(name);
    sorted_names(&folder).into_iter().filter(|part| part.starts_with(name)).any(|part| {
        let start = sysfs_text(&folder.join(part).join("start")).parse::<u64>().ok();
        let start = start.and_then(|sectors| sectors.checked_mul(SECTOR_BYTES));
        start.and_then(|start| has_session(file, start)) == Some(true)
    })
}

/// None if there is no NTFS at `start`, or it can't be followed as far as the file.
fn has_session(file: &File, start: u64) -> Option<bool> {
    let volume = Volume::open(file, start)?;
    let Some(record) = volume.find_in_root()? else { return Some(false) };
    let first = volume.attributes(record, DATA)?.into_iter().next()?;
    let head = match value(&first) {
        Some(short) => short.to_vec(),
        // Its first bytes were never written, so what is on the drive there is not the file's.
        None if number(&first, 0x38, 8)? == 0 => return Some(false),
        None => volume.read_runs(&runs(&first)?, 0, SESSION.len())?,
    };
    Some(head.get(..SESSION.len()).is_some_and(|head| head.eq_ignore_ascii_case(SESSION)))
}

impl<'a> Volume<'a> {
    fn open(file: &'a File, start: u64) -> Option<Self> {
        let mut volume = Self { file, start, cluster: 0, record: 0, file_table: Vec::new() };
        let boot = volume.read(0, STRIDE)?;
        if !boot[OEM_AT..].starts_with(NTFS) {
            return None;
        }
        // A size over 128 is a power of two, written as a negative number.
        let power = |size: u64| if size > 0x80 { 1_u64.checked_shl(256 - size as u32) } else { None };
        let sectors = number(&boot, 0x0d, 1)?;
        volume.cluster = number(&boot, 0x0b, 2)?.checked_mul(power(sectors).unwrap_or(sectors))?;
        let record = number(&boot, 0x40, 1)?;
        let record = power(record).or_else(|| record.checked_mul(volume.cluster))?;
        if volume.cluster == 0 || !(STRIDE as u64..=LARGEST_READ).contains(&record) {
            return None;
        }
        volume.record = record as usize;
        // The table's own record says where all the others are, the first of them being itself.
        let table = number(&boot, 0x30, 8)?;
        volume.file_table = vec![Run { at: 0, on_drive: table, clusters: record.div_ceil(volume.cluster) }];
        let first = attributes(&volume.read_record(FILE_TABLE)?, DATA).next().map(runs)??;
        volume.file_table = first;
        volume.file_table = all_runs(&volume.attributes(FILE_TABLE, DATA)?)?;
        Some(volume)
    }

    /// `length` bytes from `at` in the partition, read in whole pages.
    fn read(&self, at: u64, length: usize) -> Option<Vec<u8>> {
        let from = self.start.checked_add(at)?;
        let skip = (from % PAGE as u64) as usize;
        let mut page = Box::new(Page([0; PAGE]));
        let mut bytes = Vec::with_capacity(skip + length + PAGE);
        while bytes.len() < skip + length {
            let next = from - skip as u64 + bytes.len() as u64;
            let read = self.file.read_at(&mut page.0, next).ok()?;
            bytes.extend_from_slice(&page.0[..read]);
            if read < PAGE {
                break;
            }
        }
        bytes.get(skip..skip + length).map(<[u8]>::to_vec)
    }

    /// `length` bytes from `at` in the file that has these runs.
    fn read_runs(&self, runs: &[Run], at: u64, length: usize) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        while bytes.len() < length {
            let next = at.checked_add(bytes.len() as u64)?;
            let (cluster, inside) = (next / self.cluster, next % self.cluster);
            let run = runs.iter().find(|run| cluster >= run.at && cluster - run.at < run.clusters)?;
            let on_drive = run.on_drive.checked_add(cluster - run.at)?.checked_mul(self.cluster)?;
            let here = (self.cluster - inside).min((length - bytes.len()) as u64) as usize;
            bytes.extend(self.read(on_drive.checked_add(inside)?, here)?);
        }
        Some(bytes)
    }

    fn read_record(&self, number: u64) -> Option<Vec<u8>> {
        let at = number.checked_mul(self.record as u64)?;
        whole(self.read_runs(&self.file_table, at, self.record)?, b"FILE")
    }

    /// The attributes of one kind of a file, in order, also those that didn't fit in its own record.
    fn attributes(&self, number: u64, kind: u32) -> Option<Vec<Vec<u8>>> {
        let own = self.read_record(number)?;
        let Some(list) = attributes(&own, ATTRIBUTE_LIST).next() else {
            return Some(attributes(&own, kind).map(<[u8]>::to_vec).collect());
        };
        let list = match value(list) {
            Some(short) => short.to_vec(),
            None => {
                let length = self::number(list, 0x30, 8).filter(|length| *length <= LARGEST_READ)?;
                self.read_runs(&runs(list)?, 0, length as usize)?
            }
        };
        let (mut found, mut seen, mut rest) = (Vec::new(), Vec::new(), &list[..]);
        while let Some(length) = place(rest, 4, 2).filter(|length| *length >= 0x18) {
            let record = self::number(rest, 0x10, 8)? & RECORD_BITS;
            if self::number(rest, 0, 4)? == u64::from(kind) && !seen.contains(&record) {
                seen.push(record);
                found.extend(attributes(&self.read_record(record)?, kind).map(<[u8]>::to_vec));
            }
            rest = rest.get(length..)?;
        }
        Some(found)
    }

    /// The record of `hiberfil.sys` in the root folder, or that there is none.
    fn find_in_root(&self) -> Option<Option<u64>> {
        let root = self.attributes(ROOT_FOLDER, INDEX_ROOT)?.into_iter().next()?;
        let root = value(&root)?;
        let block = number(root, 8, 4).filter(|block| (STRIDE as u64..=LARGEST_READ).contains(block))?;
        let unit = if block >= self.cluster { self.cluster } else { STRIDE as u64 };
        let blocks = all_runs(&self.attributes(ROOT_FOLDER, INDEX_ALLOCATION)?)?;
        let mut ahead = Vec::new();
        if let Some(record) = look_in(root.get(0x10..)?, &mut ahead)? {
            return Some(Some(record));
        }
        for _ in 0..MOST_BLOCKS {
            let Some(next) = ahead.pop() else { return Some(None) };
            let node = self.read_runs(&blocks, u64::checked_mul(next, unit)?, block as usize)?;
            if let Some(record) = look_in(whole(node, b"INDX")?.get(0x18..)?, &mut ahead)? {
                return Some(Some(record));
            }
        }
        None
    }
}

/// Looks through one node of a folder's index: the file's record if it's here, and into `ahead` the
/// nodes below this one.
fn look_in(node: &[u8], ahead: &mut Vec<u64>) -> Option<Option<u64>> {
    const BELOW: u64 = 1;
    const LAST: u64 = 2;
    let mut rest = node.get(place(node, 0, 4)?..place(node, 4, 4)?)?;
    loop {
        let length = place(rest, 8, 2).filter(|length| *length >= 0x10)?;
        let (entry, flags) = (rest.get(..length)?, number(rest, 12, 2)?);
        if flags & BELOW != 0 {
            ahead.push(number(entry, length.checked_sub(8)?, 8)?);
        }
        if flags & LAST != 0 {
            return Some(None);
        }
        let letters = place(entry, 0x50, 1)?;
        let name = entry.get(0x52..0x52 + 2 * letters)?;
        let name = name.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair));
        if String::from_utf16_lossy(&name.collect::<Vec<_>>()).eq_ignore_ascii_case(FILE_NAME) {
            return Some(Some(number(entry, 0, 8)? & RECORD_BITS));
        }
        rest = rest.get(length..)?;
    }
}

/// A record or an index block with the ends of its strides put back, if it was written whole.
fn whole(mut block: Vec<u8>, kind: &[u8]) -> Option<Vec<u8>> {
    let (ends, count) = (place(&block, 4, 2)?, place(&block, 6, 2)?);
    if !block.starts_with(kind) || count != block.len() / STRIDE + 1 {
        return None;
    }
    let ends = block.get(ends..ends + 2 * count)?.to_vec();
    for (stride, end) in block.as_chunks_mut::<STRIDE>().0.iter_mut().zip(ends[2..].as_chunks::<2>().0) {
        let last = &mut stride[STRIDE - 2..];
        if *last != ends[..2] {
            return None;
        }
        last.copy_from_slice(end);
    }
    Some(block)
}

/// The attributes of one kind in a record. Only a file's own data has no name, and other data is left out.
fn attributes(record: &[u8], kind: u32) -> impl Iterator<Item = &[u8]> {
    let mut rest = place(record, 0x14, 2).and_then(|first| record.get(first..)).unwrap_or_default();
    std::iter::from_fn(move || {
        let length = place(rest, 4, 4).filter(|length| *length >= 0x18)?;
        let found = number(rest, 0, 4).filter(|found| *found != u64::from(ATTRIBUTES_END))?;
        let attribute = rest.get(..length)?;
        rest = &rest[length..];
        Some((found, attribute))
    })
    .filter(move |(found, attribute)| *found == u64::from(kind) && (kind != DATA || attribute[9] == 0))
    .map(|(_, attribute)| attribute)
}

/// What an attribute holds, if that is in the record itself.
fn value(attribute: &[u8]) -> Option<&[u8]> {
    let (length, at) = (place(attribute, 0x10, 4)?, place(attribute, 0x14, 2)?);
    if attribute[8] == 0 { attribute.get(at..at.checked_add(length)?) } else { None }
}

/// Where an attribute's clusters are, if they aren't in the record. Holes are left out.
fn runs(attribute: &[u8]) -> Option<Vec<Run>> {
    if *attribute.get(8)? == 0 {
        return None;
    }
    let (mut at, mut on_drive) = (number(attribute, 0x10, 8)?, 0_i64);
    let mut rest = attribute.get(place(attribute, 0x20, 2)?..)?;
    let mut found = Vec::new();
    while let Some(sizes) = rest.first().copied().filter(|sizes| *sizes != 0) {
        let (length, offset) = (usize::from(sizes & 0xf), usize::from(sizes >> 4));
        let clusters = number(rest, 1, length)?;
        if offset > 0 {
            // It's counted from the run before, and can go back.
            let step = number(rest, 1 + length, offset)?;
            let unused = 64 - 8 * offset;
            let step = (step << unused).cast_signed() >> unused;
            on_drive = on_drive.checked_add(step)?;
            found.push(Run { at, on_drive: u64::try_from(on_drive).ok()?, clusters });
        }
        at = at.checked_add(clusters)?;
        rest = rest.get(1 + length + offset..)?;
    }
    Some(found)
}

/// The runs of an attribute that is in several parts.
fn all_runs(parts: &[Vec<u8>]) -> Option<Vec<Run>> {
    let runs = parts.iter().map(|part| runs(part)).collect::<Option<Vec<_>>>()?;
    Some(runs.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests;
