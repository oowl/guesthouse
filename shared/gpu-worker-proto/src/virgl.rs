// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VirtIO-GPU 1.2 constants and VMM <-> `guesthouse-virgl-worker` Unix-socket wire protocol.

use std::io;

use crate::WorkerRamSpan;

/// VirtIO 1.2 GPU device ID (`1af4:1040 + 16 = 1af4:1050`) and Display PCI class.
pub const VIRTIO_GPU_DEVICE_ID: u16 = 16;
pub const VIRTIO_GPU_PCI_CLASS: u32 = 0x03_80_00; // Display controller: other
/// VirtIO 1.2 §5.7.5 & Linux `VIRTIO_GPU_SHM_ID_HOST_VISIBLE` (`0` is `UNDEFINED`).
pub const VIRTIO_GPU_SHM_ID_HOST_VISIBLE: u8 = 1;

/// VirtIO-GPU feature bits (VirtIO 1.2 §5.7.3).
pub const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
pub const VIRTIO_GPU_F_EDID: u64 = 1 << 1;
pub const VIRTIO_GPU_F_RESOURCE_UUID: u64 = 1 << 2;
pub const VIRTIO_GPU_F_RESOURCE_BLOB: u64 = 1 << 3;
pub const VIRTIO_GPU_F_CONTEXT_INIT: u64 = 1 << 4;

/// Default host-visible SHM BAR size (8 GiB, matching `amd.rs` `hostmem=8G`).
pub const VIRTIO_GPU_DEFAULT_HOSTMEM_SIZE: u64 = 8 << 30;
pub const VIRTIO_GPU_MAX_SCANOUTS: u32 = 16;
pub const VIRTIO_GPU_DEFAULT_WIDTH: u32 = 1920;
pub const VIRTIO_GPU_DEFAULT_HEIGHT: u32 = 1080;
/// Minimum and maximum display dimensions accepted by EDID 1.4 12-bit active timing descriptors.
pub const VIRGL_MIN_DIM: u32 = 64;
pub const VIRGL_MAX_DIM: u32 = 4095;

/// VirtIO-GPU control command types (VirtIO 1.2 §5.7.6.7).
pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
pub const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
pub const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;
pub const VIRTIO_GPU_CMD_GET_EDID: u32 = 0x010A;
pub const VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID: u32 = 0x010B;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB: u32 = 0x010C;
pub const VIRTIO_GPU_CMD_SET_SCANOUT_BLOB: u32 = 0x010D;

pub const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
pub const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
pub const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
pub const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
pub const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
pub const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0207;
pub const VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
pub const VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;

pub const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
pub const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

/// VirtIO-GPU response types.
pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
pub const VIRTIO_GPU_RESP_OK_EDID: u32 = 0x1104;
pub const VIRTIO_GPU_RESP_OK_RESOURCE_UUID: u32 = 0x1105;
pub const VIRTIO_GPU_RESP_OK_MAP_INFO: u32 = 0x1106;

pub const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub const VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
pub const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
pub const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
pub const VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
pub const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

/// VirtIO-GPU capset IDs (VirtIO 1.2 + Linux DRM native context).
pub const VIRTIO_GPU_CAPSET_VIRGL: u32 = 1;
pub const VIRTIO_GPU_CAPSET_VIRGL2: u32 = 2;
pub const VIRTIO_GPU_CAPSET_VENUS: u32 = 4;
pub const VIRTIO_GPU_CAPSET_DRM: u32 = 6;

/// VirtIO-GPU `RESOURCE_MAP_BLOB` caching flags.
pub const VIRTIO_GPU_MAP_CACHE_CACHED: u32 = 0x01;
pub const VIRTIO_GPU_MAP_CACHE_UNCACHED: u32 = 0x02;
pub const VIRTIO_GPU_MAP_CACHE_WC: u32 = 0x03;

/// Worker proxy wire magic, version & opcodes.
pub const VIRGL_PROXY_MAGIC: u32 = 0x5647_5731; // "VGW1"
pub const VIRGL_PROXY_VERSION: u32 = 1;
pub const MAX_RAM_SPANS: usize = 16;

pub const VIRGL_OP_HELLO: u16 = 0x0101; // VMM -> Worker (+ 1 FD: ram_fd)
pub const VIRGL_OP_READY: u16 = 0x0102; // Worker -> VMM (VirglReady)
pub const VIRGL_OP_SET_FEATURES: u16 = 0x0103; // VMM -> Worker (negotiated_features: u64 LE)
pub const VIRGL_OP_SET_FEATURES_DONE: u16 = 0x0104; // Worker -> VMM (empty)
pub const VIRGL_OP_CMD: u16 = 0x0110; // VMM -> Worker (queue_id: u16 + resp_cap: u32 + req bytes)
pub const VIRGL_OP_CMD_REPLY: u16 = 0x0111; // Worker -> VMM (resp bytes)
pub const VIRGL_OP_DEVICE_FAULT: u16 = 0x0112; // Worker -> VMM (unretired hardware fence / device needs reset)
pub const VIRGL_OP_BLOB_MAP: u16 = 0x0120; // Worker -> VMM (VirglBlobMapReq + 1 FD)
pub const VIRGL_OP_BLOB_UNMAP: u16 = 0x0121; // Worker -> VMM (VirglBlobUnmapReq)
pub const VIRGL_OP_BLOB_REPLY: u16 = 0x012F; // VMM -> Worker (status: i32)
pub const VIRGL_OP_RESET: u16 = 0x0140; // VMM -> Worker
pub const VIRGL_OP_RESET_DONE: u16 = 0x0141; // Worker -> VMM
pub const VIRGL_OP_SHUTDOWN: u16 = 0x01FF; // VMM -> Worker

/// Handshake payload sent by `VirtioGpuDevice` to `guesthouse-virgl-worker` alongside `ram_fd`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirglHello {
    pub magic: u32,
    pub version: u32,
    pub hostmem_size: u64,
    pub width: u32,
    pub height: u32,
    pub ram_spans: Vec<WorkerRamSpan>,
}

impl VirglHello {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(28 + self.ram_spans.len() * WorkerRamSpan::SIZE);
        out.extend_from_slice(&self.magic.to_le_bytes());
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.hostmem_size.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&(self.ram_spans.len() as u32).to_le_bytes());
        for span in &self.ram_spans {
            span.write_to(&mut out);
        }
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < 28 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated VirglHello"));
        }
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let version = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let hostmem_size = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let width = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        let height = u32::from_le_bytes(buf[20..24].try_into().unwrap());
        let count = u32::from_le_bytes(buf[24..28].try_into().unwrap()) as usize;
        if magic != VIRGL_PROXY_MAGIC || version != VIRGL_PROXY_VERSION || count > MAX_RAM_SPANS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid VirglHello header"));
        }
        if buf.len() != 28 + count * WorkerRamSpan::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "mismatched VirglHello span bytes"));
        }
        let mut ram_spans = Vec::with_capacity(count);
        for i in 0..count {
            let off = 28 + i * WorkerRamSpan::SIZE;
            ram_spans.push(WorkerRamSpan::read_from(&buf[off..off + WorkerRamSpan::SIZE])?);
        }
        Ok(Self { magic, version, hostmem_size, width, height, ram_spans })
    }
}

/// Capabilities reported by `guesthouse-virgl-worker` on startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirglReady {
    pub features: u64,
    pub num_scanouts: u32,
    pub num_capsets: u32,
    pub width: u32,
    pub height: u32,
}

impl VirglReady {
    pub const SIZE: usize = 24;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.features.to_le_bytes());
        out[8..12].copy_from_slice(&self.num_scanouts.to_le_bytes());
        out[12..16].copy_from_slice(&self.num_capsets.to_le_bytes());
        out[16..20].copy_from_slice(&self.width.to_le_bytes());
        out[20..24].copy_from_slice(&self.height.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() != Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid VirglReady size"));
        }
        Ok(Self {
            features: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            num_scanouts: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            num_capsets: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            width: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            height: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
        })
    }
}

/// Worker -> VMM request to overlay a blob DMA-BUF/memfd into BAR 2 SHM region 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirglBlobMapReq {
    pub offset: u64,
    pub len: u64,
    pub prot: u32,
}

impl VirglBlobMapReq {
    pub const SIZE: usize = 20;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.offset.to_le_bytes());
        out[8..16].copy_from_slice(&self.len.to_le_bytes());
        out[16..20].copy_from_slice(&self.prot.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() != Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid VirglBlobMapReq size"));
        }
        Ok(Self {
            offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            prot: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
        })
    }
}

/// Worker -> VMM request to restore sparse BAR 2 SHM backing at `[offset, offset + len)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirglBlobUnmapReq {
    pub offset: u64,
    pub len: u64,
}

impl VirglBlobUnmapReq {
    pub const SIZE: usize = 16;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.offset.to_le_bytes());
        out[8..16].copy_from_slice(&self.len.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() != Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid VirglBlobUnmapReq size"));
        }
        Ok(Self {
            offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
        })
    }
}
