// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest physical address descriptor lists. Keep GPAs, never cached host mappings:
//! a previously valid page may become SMRAM while a channel is open.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::proto::{le16, le32, le64};
use super::{GuestMemory, VmmError};

pub(super) const PAGE: usize = 4096;
const MAX_PAGES: usize = 65536;
// range_buflen is a u16. Bound both complete and incomplete mappings per bridge.
const MAX_GPADLS: usize = 512;

#[derive(Default)]
pub(super) struct Gpadls {
    ready: HashMap<(u32, u32), Arc<Gpadl>>,
    // The continuation carries only the handle, so two incomplete lists with
    // the same handle would be ambiguous even on different channels.
    partial: HashMap<u32, Assembly>,
}

struct Assembly {
    relid: u32,
    ranges: usize,
    expected: usize,
    bytes: Vec<u8>,
}

impl Gpadls {
    pub fn get(&self, relid: u32, handle: u32) -> Option<Arc<Gpadl>> {
        self.ready.get(&(relid, handle)).cloned()
    }

    pub fn remove(&mut self, relid: u32, handle: u32) {
        self.ready.remove(&(relid, handle));
        if self.pending_relid(handle) == Some(relid) {
            self.partial.remove(&handle);
        }
    }

    pub fn release(&mut self, relid: u32) {
        self.ready.retain(|&(id, _), _| id != relid);
        self.partial.retain(|_, list| list.relid != relid);
    }

    pub fn pending_relid(&self, handle: u32) -> Option<u32> {
        self.partial.get(&handle).map(|p| p.relid)
    }

    /// The caller has checked the fixed header. Return false until the last body.
    pub fn header(&mut self, mem: &Arc<GuestMemory>, msg: &[u8]) -> Result<bool, VmmError> {
        let relid = le32(msg, 8);
        let handle = le32(msg, 12);
        let expected = usize::from(le16(msg, 16));
        let ranges = usize::from(le16(msg, 18));
        if self.ready.len() + self.partial.len() >= MAX_GPADLS {
            return Err(VmmError::NoResources);
        }
        if self.ready.contains_key(&(relid, handle)) || self.partial.contains_key(&handle) {
            return Err(VmmError::Exists);
        }
        if ranges == 0 || !expected.is_multiple_of(8) || expected < 16 * ranges || msg.len() < 28 {
            return Err(invalid());
        }
        let first = page_count(&msg[20..])?;
        if 8 + first * 8 + (ranges - 1) * 16 > expected || (ranges == 1 && 8 + first * 8 != expected) {
            return Err(invalid());
        }
        let list = Assembly { relid, ranges, expected, bytes: Vec::new() };
        self.append(mem, handle, list, &msg[20..])
    }

    pub fn body(&mut self, mem: &Arc<GuestMemory>, msg: &[u8]) -> Result<bool, VmmError> {
        // Linux leaves message_number zero. The order is the order of PostMessage calls.
        let handle = le32(msg, 12);
        let list = self.partial.remove(&handle).ok_or_else(invalid)?;
        self.append(mem, handle, list, &msg[16..])
    }

    fn append(
        &mut self,
        mem: &Arc<GuestMemory>,
        handle: u32,
        mut list: Assembly,
        part: &[u8],
    ) -> Result<bool, VmmError> {
        // Windows sends every message at the full 240 bytes, however few
        // entries are left, and Linux rounds a header up to a qword. The size
        // in the header says where the list ends, and what follows is padding.
        let len = part.len().min(list.expected - list.bytes.len()) & !7;
        if len == 0 {
            return Err(invalid());
        }
        list.bytes.extend_from_slice(&part[..len]);
        if list.bytes.len() < list.expected {
            self.partial.insert(handle, list);
            return Ok(false);
        }
        let gpadl = Gpadl::parse(mem, &list.bytes, list.ranges)?;
        self.ready.insert((list.relid, handle), Arc::new(gpadl));
        Ok(true)
    }
}

fn invalid() -> VmmError {
    VmmError::bad_argument("invalid VMBus GPADL")
}

// The guest can alias any PFN with another ring's controls or a SynIC page.
// Even payload and hypercall copies must use the same aligned atomic width.
fn with_words<T>(
    mem: &GuestMemory,
    gpa: u64,
    len: usize,
    op: impl FnOnce(&[AtomicU32]) -> T,
) -> Result<T, VmmError> {
    let _dma = mem.begin_dma();
    let offset = mem.checked_offset(gpa, len).ok_or(VmmError::Denied)?;
    if !offset.is_multiple_of(align_of::<AtomicU32>()) || !len.is_multiple_of(4) {
        return Err(invalid());
    }
    // SAFETY: the aligned range is valid in this mapping for the entire DMA
    // guard. Only atomic word accesses are made, and no reference escapes.
    let words = unsafe { std::slice::from_raw_parts(mem.host_ptr().add(offset).cast(), len / 4) };
    Ok(op(words))
}

pub(super) fn read_words(mem: &GuestMemory, gpa: u64, dst: &mut [u8]) -> Result<(), VmmError> {
    with_words(mem, gpa, dst.len(), |words| {
        for (out, word) in dst.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *out = word.load(Ordering::Relaxed).to_ne_bytes();
        }
    })
}

fn page_count(range: &[u8]) -> Result<usize, VmmError> {
    if range.len() < 8 {
        return Err(invalid());
    }
    let bytes = le32(range, 0) as usize;
    let offset = le32(range, 4) as usize;
    if bytes == 0 || bytes > MAX_PAGES * PAGE || offset >= PAGE {
        return Err(invalid());
    }
    Ok((bytes + offset).div_ceil(PAGE))
}

pub(super) struct Gpadl {
    pub mem: Arc<GuestMemory>,
    pages: Vec<u64>,
    whole_pages: bool,
}

impl Gpadl {
    fn parse(mem: &Arc<GuestMemory>, mut bytes: &[u8], ranges: usize) -> Result<Self, VmmError> {
        let _dma = mem.begin_dma();
        let mut pages = Vec::new();
        let mut whole_pages = true;
        for _ in 0..ranges {
            let count = page_count(bytes)?;
            if pages.len() + count > MAX_PAGES || bytes.len() < 8 + count * 8 {
                return Err(invalid());
            }
            whole_pages &= le32(bytes, 4) == 0 && le32(bytes, 0) as usize == count * PAGE;
            bytes = &bytes[8..];
            for _ in 0..count {
                let base = le64(bytes, 0).checked_mul(PAGE as u64).ok_or_else(invalid)?;
                mem.checked_offset(base, PAGE).ok_or_else(invalid)?;
                pages.push(base);
                bytes = &bytes[8..];
            }
        }
        if !bytes.is_empty() {
            return Err(invalid());
        }
        Ok(Self { mem: mem.clone(), pages, whole_pages })
    }

    pub fn ring_pages(&self) -> Result<usize, VmmError> {
        if !self.whole_pages {
            return Err(invalid());
        }
        Ok(self.pages.len())
    }

    fn at(&self, offset: usize) -> Result<u64, VmmError> {
        let base = self.pages.get(offset / PAGE).ok_or_else(invalid)?;
        Ok(base + (offset % PAGE) as u64)
    }

    /// Resolve a whole ring control page once. The DMA guard covers all
    /// accesses in the callback, including loads after index publication.
    pub fn with_control_page<T>(
        &self,
        offset: usize,
        op: impl FnOnce(&[AtomicU32]) -> T,
    ) -> Result<T, VmmError> {
        if !self.whole_pages || !offset.is_multiple_of(PAGE) {
            return Err(invalid());
        }
        with_words(&self.mem, self.at(offset)?, PAGE, op)
    }

    pub fn read_at(&self, mut offset: usize, mut dst: &mut [u8]) -> Result<(), VmmError> {
        while !dst.is_empty() {
            let count = dst.len().min(PAGE - offset % PAGE);
            read_words(&self.mem, self.at(offset)?, &mut dst[..count])?;
            dst = &mut dst[count..];
            offset += count;
        }
        Ok(())
    }

    pub fn write_at(&self, mut offset: usize, mut src: &[u8]) -> Result<(), VmmError> {
        while !src.is_empty() {
            let count = src.len().min(PAGE - offset % PAGE);
            with_words(&self.mem, self.at(offset)?, count, |words| {
                for (word, bytes) in words.iter().zip(src[..count].as_chunks::<4>().0) {
                    word.store(u32::from_ne_bytes(*bytes), Ordering::Relaxed);
                }
            })?;
            src = &src[count..];
            offset += count;
        }
        Ok(())
    }

    pub fn load(&self, offset: usize) -> Result<u32, VmmError> {
        with_words(&self.mem, self.at(offset)?, 4, |words| u32::from_le(words[0].load(Ordering::Acquire)))
    }

    pub fn store(&self, offset: usize, value: u32) -> Result<(), VmmError> {
        with_words(&self.mem, self.at(offset)?, 4, |words| words[0].store(value.to_le(), Ordering::Release))
    }
}
