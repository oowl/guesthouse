// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VirtIO-Blk descriptor-chain parsing, Wave 2 security cap enforcement (`T-BLK-1`, `T-BLK-2`),
//! contiguous-slice coalescing (`PERF-10`), and discard range coalescing.

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::backend::BlockBackend;
use super::{
    DataLimits, MAX_DISCARD_PAYLOAD_BYTES, MAX_DISCARD_SECTORS, MAX_DISCARD_SEG, MAX_DISCARD_TOTAL_SECTORS,
    MAX_SEGMENTS, SECTOR_SIZE, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_GET_ID,
    VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};
#[cfg(test)]
use super::{VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_WRITE_ZEROES};
use crate::mem::GuestMemory;
use crate::virtio::queue::Descriptor;
#[cfg(test)]
use crate::virtio::queue::DescriptorChain;

/// Reusable per-queue-worker scratch buffers eliminating per-I/O heap allocations (`PERF-10`).
pub(super) struct BlkScratch {
    pub(super) descs: Vec<Descriptor>,
    pub(super) rd_slices: Vec<(*mut u8, usize)>,
    pub(super) wr_slices: Vec<(*const u8, usize)>,
}

impl BlkScratch {
    pub(super) fn new() -> Self {
        Self {
            descs: Vec::with_capacity(16),
            rd_slices: Vec::with_capacity(32),
            wr_slices: Vec::with_capacity(32),
        }
    }
}

pub(super) struct ValidReqHeader {
    pub(super) req_type: u32,
    pub(super) sector: u64,
    pub(super) status_gpa: u64,
    pub(super) data_start_idx: usize,
    pub(super) first_data_skip: usize,
}

pub(super) enum ParsedHeader {
    Malformed,
    HeaderIoErr { status_gpa: u64 },
    Valid(ValidReqHeader),
}

pub(super) fn classify_chain(descs: &[Descriptor], mem: &GuestMemory) -> ParsedHeader {
    if descs.len() < 2 {
        return ParsedHeader::Malformed;
    }
    let status_desc = match descs.last() {
        Some(d) if d.write && d.len >= 1 => *d,
        _ => return ParsedHeader::Malformed,
    };

    let mut hdr = [0u8; 16];
    let mut hdr_filled = 0usize;
    let mut data_start_idx = 0usize;
    let mut first_data_skip = 0usize;

    for (i, d) in descs[..descs.len() - 1].iter().enumerate() {
        if d.write {
            break;
        }
        let need = 16 - hdr_filled;
        let take = need.min(d.len as usize);
        if mem.read_bytes(d.addr, &mut hdr[hdr_filled..hdr_filled + take]).is_none() {
            return ParsedHeader::HeaderIoErr { status_gpa: status_desc.addr };
        }
        hdr_filled += take;
        if hdr_filled == 16 {
            if take < d.len as usize {
                data_start_idx = i;
                first_data_skip = take;
            } else {
                data_start_idx = i + 1;
                first_data_skip = 0;
            }
            break;
        }
    }

    if hdr_filled < 16 {
        return ParsedHeader::HeaderIoErr { status_gpa: status_desc.addr };
    }

    ParsedHeader::Valid(ValidReqHeader {
        req_type: u32::from_le_bytes(hdr[0..4].try_into().unwrap()),
        sector: u64::from_le_bytes(hdr[8..16].try_into().unwrap()),
        status_gpa: status_desc.addr,
        data_start_idx,
        first_data_skip,
    })
}

pub(super) fn execute_sync_req(
    req: &ValidReqHeader,
    descs: &[Descriptor],
    limits: DataLimits,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
    rd_slices: &mut Vec<(*mut u8, usize)>,
    wr_slices: &mut Vec<(*const u8, usize)>,
) -> (u8, u32, u64, u64) {
    let data_descs = &descs[req.data_start_idx..descs.len() - 1];
    match req.req_type {
        VIRTIO_BLK_T_IN => {
            let Some((offset, total)) = resolve_coalesced_in_slices(
                req.sector,
                data_descs,
                req.first_data_skip,
                limits,
                backend,
                mem,
                rd_slices,
            ) else {
                return (VIRTIO_BLK_S_IOERR, 0, 0, 0);
            };
            // SAFETY: all slices were bounds-checked against `GuestMemory`.
            match unsafe { backend.readv(offset, rd_slices) } {
                Ok(()) => (VIRTIO_BLK_S_OK, total as u32, total as u64, 0),
                Err(_) => (VIRTIO_BLK_S_IOERR, 0, 0, 0),
            }
        }
        VIRTIO_BLK_T_OUT => {
            let Some((offset, total)) = resolve_coalesced_out_slices(
                req.sector,
                data_descs,
                req.first_data_skip,
                limits,
                backend,
                mem,
                wr_slices,
            ) else {
                return (VIRTIO_BLK_S_IOERR, 0, 0, 0);
            };
            // SAFETY: all slices were bounds-checked against `GuestMemory`.
            match unsafe { backend.writev(offset, wr_slices) } {
                Ok(()) => (VIRTIO_BLK_S_OK, 0, 0, total as u64),
                Err(_) => (VIRTIO_BLK_S_IOERR, 0, 0, 0),
            }
        }
        VIRTIO_BLK_T_GET_ID => {
            let (st, w) = handle_blk_get_id(data_descs, req.first_data_skip, backend, mem);
            (st, w, 0, 0)
        }
        _ => (VIRTIO_BLK_S_UNSUPP, 0, 0, 0),
    }
}

/// Validate and resolve IN (read) data descriptors into coalesced contiguous guest RAM slices,
/// preserving every Wave 2 `T-BLK-2` security cap before coalescing.
pub(super) fn resolve_coalesced_in_slices(
    sector: u64,
    data_descs: &[Descriptor],
    first_data_skip: usize,
    limits: DataLimits,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
    slices: &mut Vec<(*mut u8, usize)>,
) -> Option<(u64, usize)> {
    slices.clear();
    let offset = sector.checked_mul(SECTOR_SIZE)?;
    if data_descs.len() > MAX_SEGMENTS as usize {
        return None;
    }
    let mut total = 0usize;
    for (idx, d) in data_descs.iter().enumerate() {
        if !d.write {
            return None;
        }
        let skip = if idx == 0 { first_data_skip } else { 0 };
        let len = (d.len as usize).checked_sub(skip)?;
        if len > limits.segment {
            return None;
        }
        let next_total = total.checked_add(len)?;
        if next_total > limits.total {
            return None;
        }
        let gpa = d.addr.checked_add(skip as u64)?;
        let (ptr, resolved_len) = mem.resolve_slices(gpa, len)?;
        total = next_total;
        if resolved_len == 0 {
            continue;
        }
        if let Some((last_ptr, last_len)) = slices.last_mut() {
            // SAFETY: both slices lie within the single contiguous `GuestMemory` mmap.
            let last_end = unsafe { (*last_ptr).add(*last_len) };
            if last_end == ptr {
                *last_len += resolved_len;
                continue;
            }
        }
        slices.push((ptr, resolved_len));
    }
    if offset.checked_add(total as u64).is_none_or(|end| end > backend.capacity_bytes()) {
        return None;
    }
    Some((offset, total))
}

/// Validate and resolve OUT (write) data descriptors into coalesced contiguous guest RAM slices,
/// preserving every Wave 2 `T-BLK-2` security cap before coalescing.
pub(super) fn resolve_coalesced_out_slices(
    sector: u64,
    data_descs: &[Descriptor],
    first_data_skip: usize,
    limits: DataLimits,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
    slices: &mut Vec<(*const u8, usize)>,
) -> Option<(u64, usize)> {
    slices.clear();
    if backend.read_only() {
        return None;
    }
    let offset = sector.checked_mul(SECTOR_SIZE)?;
    if data_descs.len() > MAX_SEGMENTS as usize {
        return None;
    }
    let mut total = 0usize;
    for (idx, d) in data_descs.iter().enumerate() {
        if d.write {
            return None;
        }
        let skip = if idx == 0 { first_data_skip } else { 0 };
        let len = (d.len as usize).checked_sub(skip)?;
        if len > limits.segment {
            return None;
        }
        let next_total = total.checked_add(len)?;
        if next_total > limits.total {
            return None;
        }
        let gpa = d.addr.checked_add(skip as u64)?;
        let (ptr, resolved_len) = mem.resolve_slices(gpa, len)?;
        total = next_total;
        if resolved_len == 0 {
            continue;
        }
        let cptr = ptr.cast_const();
        if let Some((last_ptr, last_len)) = slices.last_mut() {
            // SAFETY: both slices lie within the single contiguous `GuestMemory` mmap.
            let last_end = unsafe { (*last_ptr).add(*last_len) };
            if last_end == cptr {
                *last_len += resolved_len;
                continue;
            }
        }
        slices.push((cptr, resolved_len));
    }
    if offset.checked_add(total as u64).is_none_or(|end| end > backend.capacity_bytes()) {
        return None;
    }
    Some((offset, total))
}

pub(super) fn handle_blk_get_id(
    data_descs: &[Descriptor],
    first_data_skip: usize,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
) -> (u8, u32) {
    let mut id_buf = [0u8; 20];
    let s = backend.serial().as_bytes();
    let copy_len = s.len().min(id_buf.len());
    id_buf[..copy_len].copy_from_slice(&s[..copy_len]);
    let mut copied = 0usize;
    for (idx, d) in data_descs.iter().enumerate() {
        if !d.write {
            return (VIRTIO_BLK_S_IOERR, 0);
        }
        let skip = if idx == 0 { first_data_skip } else { 0 };
        let Some(avail) = (d.len as usize).checked_sub(skip) else {
            return (VIRTIO_BLK_S_IOERR, 0);
        };
        let remain = id_buf.len().saturating_sub(copied);
        let n = avail.min(remain);
        if n > 0 {
            let Some(gpa) = d.addr.checked_add(skip as u64) else {
                return (VIRTIO_BLK_S_IOERR, 0);
            };
            if mem.write_bytes(gpa, &id_buf[copied..copied + n]).is_none() {
                return (VIRTIO_BLK_S_IOERR, 0);
            }
        }
        copied += n;
    }
    (VIRTIO_BLK_S_OK, copied as u32)
}

/// Validate all discard/write-zeroes segments upfront (`T-BLK-1`) without heap allocation before
/// any backend call is issued.
pub(super) fn parse_and_validate_discard_payload(
    data_descs: &[Descriptor],
    first_data_skip: usize,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
) -> Option<([u8; MAX_DISCARD_PAYLOAD_BYTES], usize)> {
    if backend.read_only() {
        return None;
    }
    let mut raw = [0u8; MAX_DISCARD_PAYLOAD_BYTES];
    let mut total = 0usize;
    for (idx, d) in data_descs.iter().enumerate() {
        if d.write {
            return None;
        }
        let skip = if idx == 0 { first_data_skip } else { 0 };
        let len = (d.len as usize).checked_sub(skip)?;
        let next_total = total.checked_add(len)?;
        if next_total > MAX_DISCARD_PAYLOAD_BYTES {
            return None;
        }
        let gpa = d.addr.checked_add(skip as u64)?;
        if len > 0 {
            mem.read_bytes(gpa, &mut raw[total..next_total])?;
        }
        total = next_total;
    }
    if total == 0 || !total.is_multiple_of(16) {
        return None;
    }

    let capacity = backend.capacity_bytes();
    let segs = raw[..total].as_chunks::<16>().0;
    let mut total_sectors = 0u64;
    for seg in segs {
        let seg_sector = u64::from_le_bytes(seg[0..8].try_into().unwrap());
        let seg_num_sectors = u32::from_le_bytes(seg[8..12].try_into().unwrap());
        if seg_num_sectors > MAX_DISCARD_SECTORS {
            return None;
        }
        let next_sectors = total_sectors.checked_add(u64::from(seg_num_sectors))?;
        if next_sectors > MAX_DISCARD_TOTAL_SECTORS {
            return None;
        }
        let off = seg_sector.checked_mul(SECTOR_SIZE)?;
        let len = u64::from(seg_num_sectors) * SECTOR_SIZE;
        if off.checked_add(len).is_none_or(|end| end > capacity) {
            return None;
        }
        total_sectors = next_sectors;
    }
    Some((raw, total))
}

/// Sort and merge adjacent/overlapping VirtIO-Blk discard sector ranges into maximal runs.
pub(super) fn coalesce_discard_segments(raw: &[u8]) -> ([(u64, u64); MAX_DISCARD_SEG as usize], usize) {
    let mut ranges = [(0u64, 0u64); MAX_DISCARD_SEG as usize];
    let mut n = 0usize;
    for seg in raw.as_chunks::<16>().0 {
        let seg_sector = u64::from_le_bytes(seg[0..8].try_into().unwrap());
        let seg_num_sectors = u64::from(u32::from_le_bytes(seg[8..12].try_into().unwrap()));
        if seg_num_sectors == 0 {
            continue;
        }
        ranges[n] = (seg_sector, seg_sector + seg_num_sectors);
        n += 1;
    }
    if n <= 1 {
        return (ranges, n);
    }
    ranges[..n].sort_unstable_by_key(|r| r.0);
    let mut out = 0usize;
    for i in 1..n {
        if ranges[i].0 <= ranges[out].1 {
            ranges[out].1 = ranges[out].1.max(ranges[i].1);
        } else {
            out += 1;
            ranges[out] = ranges[i];
        }
    }
    (ranges, out + 1)
}

/// Synchronous direct request entry point retained for unit tests exercising `T-BLK-1` / `T-BLK-2`.
#[cfg(test)]
pub(super) fn process_blk_request(
    chain: &DescriptorChain,
    limits: DataLimits,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
    rd_bytes: &AtomicU64,
    wr_bytes: &AtomicU64,
) -> u32 {
    let mut scratch = BlkScratch::new();
    match classify_chain(&chain.descs, mem) {
        ParsedHeader::Malformed => 0,
        ParsedHeader::HeaderIoErr { status_gpa } => {
            let _ = mem.write_bytes(status_gpa, &[VIRTIO_BLK_S_IOERR]);
            1
        }
        ParsedHeader::Valid(req) => {
            let (status, written, rd_add, wr_add) = match req.req_type {
                VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT | VIRTIO_BLK_T_GET_ID => execute_sync_req(
                    &req,
                    &chain.descs,
                    limits,
                    backend,
                    mem,
                    &mut scratch.rd_slices,
                    &mut scratch.wr_slices,
                ),
                VIRTIO_BLK_T_FLUSH => match backend.flush() {
                    Ok(()) => (VIRTIO_BLK_S_OK, 0, 0, 0),
                    Err(_) => (VIRTIO_BLK_S_IOERR, 0, 0, 0),
                },
                VIRTIO_BLK_T_DISCARD | VIRTIO_BLK_T_WRITE_ZEROES => {
                    let data_descs = &chain.descs[req.data_start_idx..chain.descs.len() - 1];
                    let Some((raw, total)) =
                        parse_and_validate_discard_payload(data_descs, req.first_data_skip, backend, mem)
                    else {
                        let _ = mem.write_bytes(req.status_gpa, &[VIRTIO_BLK_S_IOERR]);
                        return 1;
                    };
                    if req.req_type == VIRTIO_BLK_T_DISCARD {
                        let (ranges, count) = coalesce_discard_segments(&raw[..total]);
                        let mut st = VIRTIO_BLK_S_OK;
                        for &(start_sec, end_sec) in &ranges[..count] {
                            if backend
                                .discard(start_sec * SECTOR_SIZE, (end_sec - start_sec) * SECTOR_SIZE)
                                .is_err()
                            {
                                st = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                        }
                        (st, 0, 0, 0)
                    } else {
                        let mut st = VIRTIO_BLK_S_OK;
                        for seg in raw[..total].as_chunks::<16>().0 {
                            let seg_sector = u64::from_le_bytes(seg[0..8].try_into().unwrap());
                            let seg_num_sectors = u32::from_le_bytes(seg[8..12].try_into().unwrap());
                            let seg_flags = u32::from_le_bytes(seg[12..16].try_into().unwrap());
                            if backend
                                .write_zeroes(
                                    seg_sector * SECTOR_SIZE,
                                    u64::from(seg_num_sectors) * SECTOR_SIZE,
                                    (seg_flags & 1) != 0,
                                )
                                .is_err()
                            {
                                st = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                        }
                        (st, 0, 0, 0)
                    }
                }
                _ => (VIRTIO_BLK_S_UNSUPP, 0, 0, 0),
            };
            if rd_add > 0 {
                rd_bytes.fetch_add(rd_add, Ordering::Relaxed);
            }
            if wr_add > 0 {
                wr_bytes.fetch_add(wr_add, Ordering::Relaxed);
            }
            let _ = mem.write_bytes(req.status_gpa, &[status]);
            written.saturating_add(1)
        }
    }
}
