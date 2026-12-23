// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A Hyper-V ring has one control page. Indices are byte offsets relative
//! to the *next* page. Packet lengths exclude the eight-byte index footer.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering, fence};

use super::gpadl::{Gpadl, PAGE};
use super::proto::{le16, le32, le64};
use super::{GpaRange, VmbusPacket, VmbusPacketKind, VmmError};

const WRITE: usize = 0;
const READ: usize = 4;
const MASK: usize = 8;
const PENDING: usize = 12;
const FEATURES: usize = 64;
const FEAT_PENDING_SEND_SZ: u32 = 1;
const DESCRIPTOR: usize = 16;
const FOOTER: usize = 8;
// len8 is a u16. This limit is tighter than a multi-MiB allocation cap.
const MAX_PACKET: usize = u16::MAX as usize * 8;
const MAX_RANGES: usize = 256;

pub(super) struct Rings {
    pub from_guest: Ring,
    pub to_guest: Ring,
}

impl Rings {
    pub fn new(list: Arc<Gpadl>, split: usize) -> Result<Self, VmmError> {
        let pages = list.ring_pages()?;
        if split < 2 || split > pages.saturating_sub(2) {
            return Err(VmmError::bad_argument("invalid VMBus downstream ring offset"));
        }
        let from_guest = Ring { list: list.clone(), base: 0, size: (split - 1) * PAGE };
        let to_guest = Ring { list, base: split * PAGE, size: (pages - split - 1) * PAGE };
        for ring in [&from_guest, &to_guest] {
            ring.indices()?;
            ring.store(FEATURES, ring.load(FEATURES)? | FEAT_PENDING_SEND_SZ)?;
        }
        Ok(Self { from_guest, to_guest })
    }
}

pub(super) struct Ring {
    list: Arc<Gpadl>,
    base: usize,
    size: usize,
}

struct Indices {
    read: usize,
    write: usize,
    used: usize,
}

// Only obtained inside with_control_page. Once an index is published, even
// a concurrent SMRAM closure must not make the notification check fallible.
struct Control<'a>(&'a [AtomicU32]);

impl Control<'_> {
    fn load(&self, field: usize) -> u32 {
        u32::from_le(self.0[field / 4].load(Ordering::Acquire))
    }

    fn store(&self, field: usize, value: u32) {
        self.0[field / 4].store(value.to_le(), Ordering::Release);
    }
}

fn invalid() -> VmmError {
    VmmError::bad_argument("invalid VMBus ring packet or index")
}

impl Ring {
    fn load(&self, field: usize) -> Result<u32, VmmError> {
        self.list.load(self.base + field)
    }

    fn store(&self, field: usize, value: u32) -> Result<(), VmmError> {
        self.list.store(self.base + field, value)
    }

    pub fn mask(&self, masked: bool) -> Result<(), VmmError> {
        self.store(MASK, u32::from(masked))?;
        fence(Ordering::SeqCst);
        Ok(())
    }

    fn indices(&self) -> Result<Indices, VmmError> {
        let write = self.load(WRITE)? as usize;
        let read = self.load(READ)? as usize;
        if write >= self.size || read >= self.size || (read | write) & 7 != 0 {
            return Err(invalid());
        }
        Ok(Indices { read, write, used: (self.size + write - read) % self.size })
    }

    fn read(&self, pos: usize, dst: &mut [u8]) -> Result<(), VmmError> {
        let data = self.base + PAGE;
        let pos = pos % self.size;
        let (head, tail) = dst.split_at_mut(dst.len().min(self.size - pos));
        self.list.read_at(data + pos, head)?;
        self.list.read_at(data, tail)
    }

    fn write(&self, pos: usize, src: &[u8]) -> Result<(), VmmError> {
        let data = self.base + PAGE;
        let pos = pos % self.size;
        let (head, tail) = src.split_at(src.len().min(self.size - pos));
        self.list.write_at(data + pos, head)?;
        self.list.write_at(data, tail)
    }

    fn direct_ranges(&self, pos: usize, header: usize) -> Result<Vec<GpaRange>, VmmError> {
        if header < 24 {
            return Err(invalid());
        }
        let mut buf = [0; 8];
        self.read(pos + DESCRIPTOR, &mut buf)?;
        let count = le32(&buf, 4) as usize;
        if count > MAX_RANGES || 24 + count * 16 > header {
            return Err(invalid());
        }
        let mut ranges = Vec::with_capacity(count);
        let mut cursor = 24;
        for _ in 0..count {
            if cursor + 16 > header {
                return Err(invalid());
            }
            self.read(pos + cursor, &mut buf)?;
            cursor += 8;
            let mut remaining = le32(&buf, 0) as usize;
            let mut offset = le32(&buf, 4) as usize;
            if offset >= PAGE || remaining == 0 {
                return Err(invalid());
            }
            // hv_page_buffer has one PFN. A multi-page GPA range carries
            // additional PFNs directly after the first, with no stride field.
            while remaining != 0 {
                if cursor + 8 > header || ranges.len() == MAX_RANGES {
                    return Err(invalid());
                }
                self.read(pos + cursor, &mut buf)?;
                cursor += 8;
                let page = le64(&buf, 0).checked_mul(PAGE as u64).ok_or_else(invalid)?;
                let base = page | offset as u64;
                let len = remaining.min(PAGE - offset);
                self.list.mem.checked_offset(base, len).ok_or_else(invalid)?;
                ranges.push(GpaRange { base, len: len as u64 });
                remaining -= len;
                offset = 0;
            }
        }
        Ok(ranges)
    }

    /// The boolean indicates a pending-send threshold crossing.
    pub fn recv(&self) -> Result<Option<(VmbusPacket, bool)>, VmmError> {
        let _dma = self.list.mem.begin_dma();
        let indices = self.indices()?;
        if indices.used == 0 {
            return Ok(None);
        }
        if indices.used < DESCRIPTOR + FOOTER {
            return Err(invalid());
        }
        // Acquire loads of the published indices precede the descriptor snapshot.
        let mut desc = [0; DESCRIPTOR];
        self.read(indices.read, &mut desc)?;
        let kind = VmbusPacketKind::from_u16(le16(&desc, 0)).ok_or_else(invalid)?;
        let header = usize::from(le16(&desc, 2)) * 8;
        let len = usize::from(le16(&desc, 4)) * 8;
        if header < DESCRIPTOR || len < header || len + FOOTER > indices.used {
            return Err(invalid());
        }
        let ranges = if kind == VmbusPacketKind::GpaDirect {
            self.direct_ranges(indices.read, header)?
        } else {
            Vec::new()
        };
        let mut payload = vec![0; len - header];
        self.read(indices.read + header, &mut payload)?;
        let packet =
            VmbusPacket { kind, flags: le16(&desc, 6), transaction_id: le64(&desc, 8), ranges, payload };
        let consumed = len + FOOTER;
        let next = (indices.read + consumed) % self.size;
        let signal = self.list.with_control_page(self.base, |words| {
            let control = Control(words);
            control.store(READ, next as u32);
            // Pair read-index publication with the producer's pending-size store.
            fence(Ordering::SeqCst);
            let pending = control.load(PENDING) as usize;
            if pending == 0 {
                return false;
            }
            // The producer may have filled the ring while we copied. Sample
            // its index after pending_send_sz and ignore a corrupt new value.
            let write = control.load(WRITE) as usize;
            if write >= self.size || write & 7 != 0 {
                return false;
            }
            let used = (self.size + write - next) % self.size;
            let free = self.size - used - 1;
            free >= pending && free - pending < consumed
        })?;
        Ok(Some((packet, signal)))
    }

    fn packet_size(&self, payload_len: usize) -> Result<usize, VmmError> {
        // Aligned indices must remain distinct in a nonempty ring. No guest
        // read can ever satisfy a larger pending_send_sz.
        let max_packet = self.size.saturating_sub(8);
        let bytes = payload_len
            .checked_add(DESCRIPTOR + FOOTER)
            .and_then(|len| len.checked_next_multiple_of(8))
            .filter(|&len| len <= max_packet)
            .ok_or_else(|| VmmError::bad_argument("VMBus packet exceeds ring buffer capacity"))?;
        if bytes - FOOTER > MAX_PACKET {
            return Err(invalid());
        }
        Ok(bytes)
    }

    /// Never fill the ring completely, since identical indices mean empty.
    /// Recheck after arming pending_send_sz in case the guest just made room.
    fn reserve(&self, bytes: usize) -> Result<Option<Indices>, VmmError> {
        let mut indices = self.indices()?;
        if bytes >= self.size - indices.used {
            self.store(PENDING, bytes as u32)?;
            fence(Ordering::SeqCst);
            indices = self.indices()?;
            if bytes >= self.size - indices.used {
                return Ok(None);
            }
        }
        Ok(Some(indices))
    }

    pub fn can_send(&self, payload_len: usize) -> bool {
        self.packet_size(payload_len).and_then(|bytes| self.reserve(bytes)).is_ok_and(|i| i.is_some())
    }

    /// None means backpressure. A committed packet returns whether to signal the guest.
    pub fn send(
        &self,
        kind: VmbusPacketKind,
        flags: u16,
        transaction_id: u64,
        payload: &[u8],
    ) -> Result<Option<bool>, VmmError> {
        let _dma = self.list.mem.begin_dma();
        let bytes = self.packet_size(payload.len())?;
        let Some(indices) = self.reserve(bytes)? else {
            return Ok(None);
        };
        let old = indices.write;
        let padded = bytes - FOOTER;
        let mut descriptor = [0; DESCRIPTOR];
        descriptor[0..2].copy_from_slice(&(kind as u16).to_le_bytes());
        descriptor[2..4].copy_from_slice(&2u16.to_le_bytes());
        descriptor[4..6].copy_from_slice(&((padded / 8) as u16).to_le_bytes());
        descriptor[6..8].copy_from_slice(&flags.to_le_bytes());
        descriptor[8..16].copy_from_slice(&transaction_id.to_le_bytes());
        self.write(old, &descriptor)?;
        // Publish the last bytes together with their padding so even short
        // payloads use whole, aligned atomic words in aliased GPADL pages.
        let (full, tail) = payload.split_at(payload.len() & !7);
        self.write(old + DESCRIPTOR, full)?;
        if !tail.is_empty() {
            let mut last = [0; 8];
            last[..tail.len()].copy_from_slice(tail);
            self.write(old + padded - 8, &last)?;
        }
        self.write(old + padded, &((old as u64) << 32).to_le_bytes())?;
        self.list.with_control_page(self.base, |words| {
            let control = Control(words);
            let pending = control.load(PENDING) != 0;
            if pending {
                control.store(PENDING, 0);
            }
            // Release-publish only a fully written packet. The guest may drain
            // earlier packets and unmask interrupts while we copy the payload.
            control.store(WRITE, ((old + bytes) % self.size) as u32);
            fence(Ordering::SeqCst);
            Some(
                control.load(MASK) == 0
                    && (pending || indices.used == 0 || control.load(READ) as usize == old),
            )
        })
    }
}
