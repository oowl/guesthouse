// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest PCI ABI constants (`nvfwd_proto.h`) and VMM <-> `guesthouse-nvfwd-worker` proxy wire messages.

use std::io;

use crate::WorkerRamSpan;

/// Guest-visible `nvfwd` PCIe device identity (`1234:11EA`, PCI class `0xFF0000`).
pub const NVFWD_PCI_VENDOR_ID: u16 = 0x1234;
pub const NVFWD_PCI_DEVICE_ID: u16 = 0x11EA;
pub const NVFWD_PCI_CLASS: u32 = 0xFF_00_00;

/// Guest-visible `nvfwd` BAR0 magic and feature registers.
pub const NVFWD_MAGIC: u32 = 0x6e76_6664; // "nvfd"
pub const NVFWD_REG_KICK: u64 = 0;
pub const NVFWD_REG_WIN_SIZE: u64 = 8;
pub const NVFWD_REG_FEATURES: u64 = 16;
pub const NVFWD_FEATURE_WAKE: u32 = 1;

/// Guest-visible `nvfwd` BAR layout (`nvfwd_proto.h` & `wake.c`).
pub const NVFWD_BAR_MMIO: u8 = 0;
pub const NVFWD_BAR_WAKE: u8 = 1;
pub const NVFWD_BAR_SLOTS: u8 = 2;
pub const NVFWD_BAR_WINDOW: u8 = 4;

pub const NVFWD_MMIO_BAR_SIZE: u64 = 4096;
pub const NVFWD_WAKE_BAR_SIZE: u64 = 4096;
pub const NVFWD_WAKE_FILES: u32 = 4096;
pub const NVFWD_SLOT_SIZE: usize = 2 << 20; // 2 MiB per slot
pub const NVFWD_SLOTS: u32 = 16;
pub const NVFWD_SLOTS_BAR_SIZE: u64 = (NVFWD_SLOT_SIZE as u64) * (NVFWD_SLOTS as u64); // 32 MiB
pub const NVFWD_HDR_SIZE: usize = 8192;
pub const NVFWD_DATA_SIZE: usize = NVFWD_SLOT_SIZE - NVFWD_HDR_SIZE;
pub const NVFWD_MAX_FIX: usize = 128;
pub const NVFWD_DEFAULT_WIN_SIZE: u64 = 64 << 30; // 64 GiB

/// Guest `nvfwd_req.op` opcodes (exact parity with `qemu/qemu-gpupv.patch` `nvfwd_proto.h`).
pub const NVFWD_OP_OPEN: u32 = 1;
pub const NVFWD_OP_CLOSE: u32 = 2;
pub const NVFWD_OP_IOCTL: u32 = 3;
pub const NVFWD_OP_MMAP: u32 = 4;
pub const NVFWD_OP_MUNMAP: u32 = 5;
pub const NVFWD_OP_POLL: u32 = 6;
pub const NVFWD_OP_SHOW_BUFFER: u32 = 7;
pub const NVFWD_OP_SHOW_NEXT: u32 = 8;
pub const NVFWD_OP_SHOW_FRAME: u32 = 9;
pub const NVFWD_OP_SHOW_SURFACE: u32 = 10;
pub const NVFWD_OP_SHOW_READING: u32 = 11;
pub const NVFWD_OP_SHOW_RATE: u32 = 12;
pub const NVFWD_OP_REFUSED: u32 = 13;
pub const NVFWD_OP_PIN_HELD: u32 = 14;
pub const NVFWD_OP_POLL_ARM: u32 = 15;

pub const NVFWD_DEV_CTL: u32 = 0;
pub const NVFWD_DEV_GPU: u32 = 1;
pub const NVFWD_DEV_UVM: u32 = 2;

pub const NVFWD_FIX_PTR: u32 = 0;
pub const NVFWD_FIX_FD: u32 = 1;
pub const NVFWD_FIX_PAGES: u32 = 2;

pub const NVFWD_MAP_KNOWN: u64 = 1u64 << 63;
pub const NVFWD_MAP_CACHING_MASK: u64 = 0xff;
pub const NVFWD_MAP_CACHED: u64 = 1;
pub const NVFWD_MAP_UNCACHED: u64 = 2;
pub const NVFWD_MAP_WRITE_COMBINED: u64 = 3;

pub const NVFWD_REFUSED_MAX: usize = 64;
pub const NVFWD_REFUSED_LINE: usize = 48;

pub const NVFWD_SHOW_MAX_SURFACES: usize = 32;
pub const NVFWD_SHOW_SLOTS: usize = 5;

/// Proxy Unix-socket handshake magic & version.
pub const NVFWD_PROXY_MAGIC: u32 = 0x4e56_5731; // "NVW1"
pub const NVFWD_PROXY_VERSION: u32 = 1;
pub const MAX_RAM_SPANS: usize = 16;

/// Proxy wire opcodes (`WorkerFrameHeader.opcode`).
pub const PROXY_OP_HELLO: u16 = 0x0001; // VMM -> Worker (+ 4 FDs: ram, slots, wake_bits, wake_eventfd)
pub const PROXY_OP_READY: u16 = 0x0002; // Worker -> VMM ({ features: u32, win_size: u64 })
pub const PROXY_OP_KICK: u16 = 0x0010; // VMM -> Worker ({ slot: u32 })
pub const PROXY_OP_KICK_DONE: u16 = 0x0011; // Worker -> VMM ({ slot: u32, status: i32 })
pub const PROXY_OP_WINDOW_MAP: u16 = 0x0020; // Worker -> VMM ({ offset: u64, len: u64, prot: u32, pgoff: u64 } + 1 FD)
pub const PROXY_OP_WINDOW_RESTORE: u16 = 0x0021; // Worker -> VMM ({ offset: u64, len: u64 })
pub const PROXY_OP_UVM_MAP: u16 = 0x0022; // Worker -> VMM ({ offset: u64, len: u64, address: u64 } + 1 FD)
pub const PROXY_OP_UVM_UNMAP: u16 = 0x0023; // Worker -> VMM ({ offset: u64, len: u64, address: u64 })
pub const PROXY_OP_MAP_REPLY: u16 = 0x002F; // VMM -> Worker ({ status: i32 })
pub const PROXY_OP_MSI_STATE: u16 = 0x0030; // VMM -> Worker ({ enabled: u32 })
pub const PROXY_OP_RESET: u16 = 0x0040; // VMM -> Worker
pub const PROXY_OP_RESET_DONE: u16 = 0x0041; // Worker -> VMM
pub const PROXY_OP_SHUTDOWN: u16 = 0x00FF; // VMM -> Worker

/// Handshake payload sent by `NvfwdProxyPci` to `guesthouse-nvfwd-worker` alongside
/// `SCM_RIGHTS` `[ram_fd, slots_fd, wake_bits_fd, wake_eventfd]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvfwdHello {
    pub magic: u32,
    pub version: u32,
    pub win_size: u64,
    pub ram_spans: Vec<WorkerRamSpan>,
}

impl NvfwdHello {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(20 + self.ram_spans.len() * WorkerRamSpan::SIZE);
        out.extend_from_slice(&self.magic.to_le_bytes());
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.win_size.to_le_bytes());
        out.extend_from_slice(&(self.ram_spans.len() as u32).to_le_bytes());
        for span in &self.ram_spans {
            span.write_to(&mut out);
        }
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < 20 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated NvfwdHello"));
        }
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let version = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let win_size = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let count = u32::from_le_bytes(buf[16..20].try_into().unwrap()) as usize;
        if magic != NVFWD_PROXY_MAGIC || version != NVFWD_PROXY_VERSION || count > MAX_RAM_SPANS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid NvfwdHello header"));
        }
        if buf.len() != 20 + count * WorkerRamSpan::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "mismatched NvfwdHello span bytes"));
        }
        let mut ram_spans = Vec::with_capacity(count);
        for i in 0..count {
            let off = 20 + i * WorkerRamSpan::SIZE;
            ram_spans.push(WorkerRamSpan::read_from(&buf[off..off + WorkerRamSpan::SIZE])?);
        }
        Ok(Self { magic, version, win_size, ram_spans })
    }
}

/// Reply sent by `guesthouse-nvfwd-worker` confirming initialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvfwdReady {
    pub features: u32,
    pub win_size: u64,
}

impl NvfwdReady {
    pub const SIZE: usize = 12;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.features.to_le_bytes());
        out[4..12].copy_from_slice(&self.win_size.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() != Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid NvfwdReady size"));
        }
        Ok(Self {
            features: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            win_size: u64::from_le_bytes(buf[4..12].try_into().unwrap()),
        })
    }
}

/// Worker -> VMM request to overlay an FD at `[offset, offset + len)` inside BAR 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvfwdWindowMapReq {
    pub offset: u64,
    pub len: u64,
    pub prot: u32,
    pub pgoff: u64,
}

impl NvfwdWindowMapReq {
    pub const SIZE: usize = 28;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.offset.to_le_bytes());
        out[8..16].copy_from_slice(&self.len.to_le_bytes());
        out[16..20].copy_from_slice(&self.prot.to_le_bytes());
        out[20..28].copy_from_slice(&self.pgoff.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() != Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid NvfwdWindowMapReq size"));
        }
        Ok(Self {
            offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            prot: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            pgoff: u64::from_le_bytes(buf[20..28].try_into().unwrap()),
        })
    }
}

/// Worker -> VMM request to restore anonymous/sparse BAR 4 backing at `[offset, offset + len)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvfwdWindowRestoreReq {
    pub offset: u64,
    pub len: u64,
}

impl NvfwdWindowRestoreReq {
    pub const SIZE: usize = 16;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.offset.to_le_bytes());
        out[8..16].copy_from_slice(&self.len.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() != Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid NvfwdWindowRestoreReq size"));
        }
        Ok(Self {
            offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
        })
    }
}

/// Worker -> VMM request to map/unmap a UVM fixed-address sub-slot overlapping BAR 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvfwdUvmMapReq {
    pub offset: u64,
    pub len: u64,
    pub address: u64,
}

impl NvfwdUvmMapReq {
    pub const SIZE: usize = 24;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.offset.to_le_bytes());
        out[8..16].copy_from_slice(&self.len.to_le_bytes());
        out[16..24].copy_from_slice(&self.address.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() != Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid NvfwdUvmMapReq size"));
        }
        Ok(Self {
            offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            address: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvfwd_wire_roundtrips() {
        let hello = NvfwdHello {
            magic: NVFWD_PROXY_MAGIC,
            version: NVFWD_PROXY_VERSION,
            win_size: NVFWD_DEFAULT_WIN_SIZE,
            ram_spans: vec![
                WorkerRamSpan { gpa: 0, mem_offset: 0, size: 2 << 30 },
                WorkerRamSpan { gpa: 4 << 30, mem_offset: 2 << 30, size: 2 << 30 },
            ],
        };
        assert_eq!(NvfwdHello::decode(&hello.encode()).unwrap(), hello);
        let ready = NvfwdReady { features: NVFWD_FEATURE_WAKE, win_size: NVFWD_DEFAULT_WIN_SIZE };
        assert_eq!(NvfwdReady::decode(&ready.encode()).unwrap(), ready);
        let map = NvfwdWindowMapReq { offset: 0x200000, len: 0x200000, prot: 3, pgoff: 0 };
        assert_eq!(NvfwdWindowMapReq::decode(&map.encode()).unwrap(), map);
    }
}
