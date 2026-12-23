// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VirtIO-GPU requests are little endian and may start at an unaligned address.

pub use guesthouse_gpu_worker_proto::virgl::*;
use std::io;

pub(crate) const HEADER: usize = 24;
pub(crate) const FENCE: u32 = 1;
pub(crate) const RING: u32 = 2;
pub(crate) const MAX_RINGS: u32 = 64;
pub(crate) const CONTEXT_INIT_CAPSET_ID_MASK: u32 = 0xff;
pub(crate) const BLOB_GUEST: u32 = 1;
pub(crate) const BLOB_HOST: u32 = 2;
pub(crate) const MAPPABLE: u32 = 1;
pub(crate) const SHAREABLE: u32 = 2;
pub(crate) const CROSS_DEVICE: u32 = 4;
pub(crate) const MAX_PIXELS_BYTES: u64 = 256 << 20;
pub(crate) const MAX_DIMENSION: u32 = 16_384;
pub(crate) const MAX_ENTRIES: usize = 4096;
pub(crate) const MAX_RESOURCES: usize = 1024;

/// A bad guest command has a normal reply. A broken nested BAR transaction must
/// terminate the session, since the VMM and renderer may now disagree.
#[derive(Debug)]
pub(crate) enum Error {
    Guest(u32),
    Transport(io::Error),
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Transport(value)
    }
}

pub(crate) type Gpu<T> = Result<T, Error>;
pub(crate) const INVALID: Error = Error::Guest(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
pub(crate) const BAD_RESOURCE: Error = Error::Guest(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
pub(crate) const BAD_SCANOUT: Error = Error::Guest(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
pub(crate) const BAD_CONTEXT: Error = Error::Guest(VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
pub(crate) const NO_MEMORY: Error = Error::Guest(VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY);
pub(crate) const FAILED: Error = Error::Guest(VIRTIO_GPU_RESP_ERR_UNSPEC);

pub(crate) fn words<const N: usize>(bytes: &[u8]) -> Gpu<[u32; N]> {
    if bytes.len() != 4 * N {
        return Err(INVALID);
    }
    let mut out = [0; N];
    for (word, part) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*part);
    }
    Ok(out)
}

pub(crate) fn pair(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | (u64::from(hi) << 32)
}

pub(crate) fn buffer(len: usize) -> Gpu<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(len).map_err(|_| NO_MEMORY)?;
    data.resize(len, 0);
    Ok(data)
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Header {
    pub command: u32,
    pub flags: u32,
    pub fence: u64,
    pub context: u32,
    pub ring: u8,
}

impl Header {
    pub fn required_features(self) -> u64 {
        let command = match self.command {
            VIRTIO_GPU_CMD_CTX_CREATE
            | VIRTIO_GPU_CMD_CTX_DESTROY
            | VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE
            | VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE
            | VIRTIO_GPU_CMD_RESOURCE_CREATE_3D
            | VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D
            | VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D
            | VIRTIO_GPU_CMD_SUBMIT_3D
            | VIRTIO_GPU_CMD_GET_CAPSET_INFO
            | VIRTIO_GPU_CMD_GET_CAPSET => VIRTIO_GPU_F_VIRGL,
            VIRTIO_GPU_CMD_GET_EDID => VIRTIO_GPU_F_EDID,
            VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID => VIRTIO_GPU_F_RESOURCE_UUID,
            VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB
            | VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB
            | VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB
            | VIRTIO_GPU_CMD_SET_SCANOUT_BLOB => VIRTIO_GPU_F_RESOURCE_BLOB,
            _ => 0,
        };
        if self.flags & RING != 0 { command | VIRTIO_GPU_F_CONTEXT_INIT } else { command }
    }

    pub fn decode(request: &[u8]) -> Gpu<(Self, &[u8])> {
        let (header, body) = request.split_first_chunk::<HEADER>().ok_or(INVALID)?;
        let [command, flags, lo, hi, context, ring] = words(header)?;
        Ok((Self { command, flags, fence: pair(lo, hi), context, ring: ring as u8 }, body))
    }

    pub fn reply(self, kind: u32, fields: &[u32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + fields.len() * 4);
        out.extend_from_slice(&kind.to_le_bytes());
        if self.flags & FENCE != 0 {
            out.extend_from_slice(&(self.flags & (FENCE | RING)).to_le_bytes());
            out.extend_from_slice(&self.fence.to_le_bytes());
            out.extend_from_slice(&self.context.to_le_bytes());
            out.push(if self.flags & RING != 0 { self.ring } else { 0 });
        }
        out.resize(HEADER, 0);
        for field in fields {
            out.extend_from_slice(&field.to_le_bytes());
        }
        out
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn check(self, width: u32, height: u32) -> Gpu<()> {
        if self.w == 0
            || self.h == 0
            || self.x.checked_add(self.w).is_none_or(|end| end > width)
            || self.y.checked_add(self.h).is_none_or(|end| end > height)
        {
            return Err(INVALID);
        }
        Ok(())
    }

    pub fn intersects(self, other: Self) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }
}

/// Byte indices of B, G, R, A (or padding) in a little-endian resource.
pub(crate) fn channels(format: u32) -> Gpu<[usize; 4]> {
    match format {
        1 | 2 => Ok([0, 1, 2, 3]),    // B8G8R8A8 / B8G8R8X8
        3 | 4 => Ok([3, 2, 1, 0]),    // A8R8G8B8 / X8R8G8B8
        67 | 134 => Ok([2, 1, 0, 3]), // R8G8B8A8 / R8G8B8X8
        68 | 121 => Ok([1, 2, 3, 0]), // X8B8G8R8 / A8B8G8R8
        _ => Err(INVALID),
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub stride: u32,
    pub offset: u32,
}

impl Layout {
    pub fn packed(width: u32, height: u32, format: u32) -> Gpu<Self> {
        let layout = Self { width, height, format, stride: width.checked_mul(4).ok_or(INVALID)?, offset: 0 };
        layout.check(MAX_PIXELS_BYTES)?;
        Ok(layout)
    }

    pub fn check(self, size: u64) -> Gpu<()> {
        channels(self.format)?;
        if !(1..=MAX_DIMENSION).contains(&self.width)
            || !(1..=MAX_DIMENSION).contains(&self.height)
            || self.stride < self.width * 4
            || self.at(self.width, self.height - 1) > size
            || u64::from(self.width) * u64::from(self.height) * 4 > MAX_PIXELS_BYTES
        {
            return Err(INVALID);
        }
        Ok(())
    }

    pub fn at(self, x: u32, y: u32) -> u64 {
        u64::from(self.offset) + u64::from(y) * u64::from(self.stride) + u64::from(x) * 4
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Scanout {
    pub id: u32,
    pub rect: Rect,
    pub layout: Layout,
}

impl Scanout {
    pub fn rows(self) -> impl Iterator<Item = u64> {
        (0..self.rect.h).map(move |row| self.layout.at(self.rect.x, self.rect.y + row))
    }
}
