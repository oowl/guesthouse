// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest memory translation and the interface shared by the software and GL renderers.

use crate::proto::*;
use guesthouse_frame_socket::sized_buffer;
use guesthouse_gpu_worker_proto::WorkerRamSpan;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::time::Instant;

pub(crate) struct GuestRam {
    pub file: File,
    pub size: usize,
    spans: Vec<WorkerRamSpan>,
}

impl GuestRam {
    pub fn new(fd: OwnedFd, mut spans: Vec<WorkerRamSpan>) -> io::Result<Self> {
        const SEALS: i32 = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        // SAFETY: fd is live. Check the seals *before* trusting the stable length.
        let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        if seals < 0 || seals & SEALS != SEALS || spans.is_empty() {
            return Err(io::Error::other("expected sealed guest RAM and at least one span"));
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the jail permits descriptor-only fstat. libc might use a path syscall instead.
        if unsafe { libc::syscall(libc::SYS_fstat, fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful fstat filled the structure.
        let len = unsafe { stat.assume_init() }.st_size;
        let size = usize::try_from(len)
            .ok()
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or_else(|| io::Error::other("invalid guest RAM length"))?;
        spans.sort_by_key(|s| s.gpa);
        let mut end = 0;
        for (index, span) in spans.iter().enumerate() {
            if span.size == 0
                || span.gpa < end
                || span.mem_offset.checked_add(span.size).is_none_or(|v| v > size as u64)
                || spans[..index].iter().any(|other| {
                    span.mem_offset < other.mem_offset + other.size
                        && other.mem_offset < span.mem_offset + span.size
                })
            {
                return Err(io::Error::other("invalid or overlapping guest RAM spans"));
            }
            end = span.gpa.checked_add(span.size).ok_or_else(|| io::Error::other("guest RAM wraps"))?;
        }
        Ok(Self { file: fd.into(), size, spans })
    }

    pub fn entries(&self, count: u32, bytes: &[u8]) -> Gpu<Backing> {
        let count = count as usize;
        if count > MAX_ENTRIES || bytes.len() != count * 16 {
            return Err(INVALID);
        }
        let mut entries = Vec::with_capacity(count);
        let mut size = 0u64;
        for item in bytes.as_chunks::<16>().0 {
            let [lo, hi, len, _] = words(item)?;
            let gpa = pair(lo, hi);
            let len = u64::from(len);
            let end = gpa.checked_add(len).filter(|_| len > 0).ok_or(INVALID)?;
            let span = self.spans.iter().find(|s| gpa >= s.gpa && end <= s.gpa + s.size).ok_or(INVALID)?;
            let offset = span.mem_offset + (gpa - span.gpa);
            entries.push(Segment { start: size, offset, len });
            size = size.checked_add(len).ok_or(INVALID)?;
        }
        Ok(Backing { entries, size })
    }
}

/// Each entry is translated once at ATTACH, before any renderer sees it.
pub(crate) struct Segment {
    start: u64,
    pub offset: u64,
    pub len: u64,
}

#[derive(Default)]
pub(crate) struct Backing {
    pub entries: Vec<Segment>,
    pub size: u64,
}

impl Backing {
    pub fn read(&self, file: &File, offset: u64, mut dst: &mut [u8]) -> Gpu<()> {
        if offset.checked_add(dst.len() as u64).is_none_or(|end| end > self.size) {
            return Err(INVALID);
        }
        let index = self.entries.partition_point(|s| s.start + s.len <= offset);
        for seg in &self.entries[index..] {
            let skip = offset.saturating_sub(seg.start);
            let bytes = dst.len().min((seg.len - skip) as usize);
            let (chunk, rest) = dst.split_at_mut(bytes);
            file.read_exact_at(chunk, seg.offset + skip).map_err(|_| FAILED)?;
            dst = rest;
            if dst.is_empty() {
                return Ok(());
            }
        }
        Err(INVALID)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Capset {
    pub id: u32,
    pub version: u32,
    pub size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Texture {
    pub id: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub samples: u32,
    pub flags: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct Transfer {
    pub id: u32,
    pub ctx: u32,
    pub region: [u32; 6],
    pub offset: u64,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub to_host: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Blob {
    pub id: u32,
    pub ctx: u32,
    pub mem: u32,
    pub flags: u32,
    pub blob_id: u64,
    pub size: u64,
}

pub(crate) struct Export {
    pub fd: OwnedFd,
    pub map_info: u32,
}

/// Renderer completion could not be confirmed. Only a reset permits more work.
#[derive(Debug)]
pub(crate) struct FenceError;

/// The engine owns guest-visible IDs, format checks, 2D pixels and BAR ranges.
/// A backend advertises only capsets it can execute. No capsets means pure 2D.
pub(crate) trait VirglBackend: Send {
    fn capsets(&self) -> &[Capset] {
        &[]
    }
    fn caps(&self, _cap: Capset, _version: u32) -> Gpu<Vec<u8>> {
        Err(INVALID)
    }
    fn create_context(&mut self, _ctx: u32, _init: u32, _name: &[u8]) -> Gpu<()> {
        Err(BAD_CONTEXT)
    }
    fn destroy_context(&mut self, _ctx: u32) {}
    fn context_resource(&mut self, _ctx: u32, _id: u32, _attach: bool) {}
    fn create_texture(&mut self, _texture: Texture) -> Gpu<()> {
        Err(FAILED)
    }
    fn attach(&mut self, _id: u32, _ram: &GuestRam, _backing: &Backing) -> Gpu<()> {
        Ok(())
    }
    fn detach(&mut self, _id: u32) {}
    fn transfer(&mut self, _transfer: Transfer) -> Gpu<()> {
        Err(FAILED)
    }
    fn submit(&mut self, _ctx: u32, _data: &[u8]) -> Gpu<()> {
        Err(FAILED)
    }
    /// Poll a submission and retire any requested fence by the command deadline.
    /// An error leaves the renderer unavailable until reset. Software is synchronous.
    fn complete(&mut self, _header: Header, _deadline: Instant) -> Result<(), FenceError> {
        Ok(())
    }
    fn create_blob(&mut self, blob: Blob, ram: &GuestRam, backing: &Backing) -> Gpu<()>;
    fn export(&mut self, id: u32) -> Gpu<Export>;
    fn read_pixels(&mut self, view: Scanout, blob: bool, out: &mut [u8]) -> Gpu<()>;
    fn unref(&mut self, id: u32);
    fn reset(&mut self);
}

#[derive(Default)]
pub(crate) struct SoftwareVirglBackend {
    blobs: HashMap<u32, File>,
}

impl VirglBackend for SoftwareVirglBackend {
    fn create_blob(&mut self, blob: Blob, _: &GuestRam, _: &Backing) -> Gpu<()> {
        let file = sized_buffer("guesthouse-blob", blob.size).map_err(|_| NO_MEMORY)?;
        self.blobs.insert(blob.id, file.into());
        Ok(())
    }

    fn export(&mut self, id: u32) -> Gpu<Export> {
        let file = self.blobs.get(&id).ok_or(BAD_RESOURCE)?;
        let fd = file.try_clone().map_err(|_| NO_MEMORY)?.into();
        Ok(Export { fd, map_info: VIRTIO_GPU_MAP_CACHE_CACHED })
    }

    fn read_pixels(&mut self, view: Scanout, _: bool, out: &mut [u8]) -> Gpu<()> {
        let file = self.blobs.get(&view.id).ok_or(BAD_RESOURCE)?;
        for (row, offset) in out.chunks_exact_mut(view.rect.w as usize * 4).zip(view.rows()) {
            file.read_exact_at(row, offset).map_err(|_| FAILED)?;
        }
        Ok(())
    }

    fn unref(&mut self, id: u32) {
        self.blobs.remove(&id);
    }
    fn reset(&mut self) {
        self.blobs.clear();
    }
}
