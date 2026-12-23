// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared wire protocol between `guesthouse-vmm` and out-of-process jailed Linux GPU workers
//! (`guesthouse-nvfwd-worker` for NVIDIA RM/UVM forwarding and `guesthouse-virgl-worker` for
//! AMD/Intel VirtIO-GPU native-context / Venus / 2D rendering).
//!
//! Pure-Rust, zero external dependencies, explicit little-endian framing with strict bounds
//! checks so neither the VMM nor any worker ever trusts untrusted lengths or raw structs.

pub mod nvfwd;
pub mod virgl;

use std::io;

/// Maximum wire payload accepted on a GPU worker control channel (4 MiB).
pub const MAX_GPU_WORKER_PAYLOAD: usize = 4 * 1024 * 1024;

/// Common 8-byte little-endian frame header: `[opcode: u16, flags: u16, payload_len: u32]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerFrameHeader {
    pub opcode: u16,
    pub flags: u16,
    pub payload_len: u32,
}

impl WorkerFrameHeader {
    pub const SIZE: usize = 8;

    #[inline]
    pub const fn new(opcode: u16, flags: u16, payload_len: u32) -> Self {
        Self { opcode, flags, payload_len }
    }

    #[inline]
    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..2].copy_from_slice(&self.opcode.to_le_bytes());
        out[2..4].copy_from_slice(&self.flags.to_le_bytes());
        out[4..8].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8; Self::SIZE]) -> io::Result<Self> {
        let opcode = u16::from_le_bytes([buf[0], buf[1]]);
        let flags = u16::from_le_bytes([buf[2], buf[3]]);
        let payload_len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if (payload_len as usize) > MAX_GPU_WORKER_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("GPU worker frame payload {payload_len} exceeds {MAX_GPU_WORKER_PAYLOAD}"),
            ));
        }
        Ok(Self { opcode, flags, payload_len })
    }
}

/// Guest physical RAM span described during VMM -> worker handshake so the worker can map
/// guest RAM pages from the handed-over sealed RAM `memfd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerRamSpan {
    pub gpa: u64,
    pub mem_offset: u64,
    pub size: u64,
}

impl WorkerRamSpan {
    pub const SIZE: usize = 24;

    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.gpa.to_le_bytes());
        out.extend_from_slice(&self.mem_offset.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
    }

    pub fn read_from(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < Self::SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated WorkerRamSpan"));
        }
        Ok(Self {
            gpa: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            mem_offset: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            size: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_frame_header_roundtrip_and_cap() {
        let hdr = WorkerFrameHeader::new(0x1001, 0x0003, 128);
        assert_eq!(WorkerFrameHeader::from_bytes(&hdr.to_bytes()).unwrap(), hdr);
        let huge = WorkerFrameHeader::new(1, 0, (MAX_GPU_WORKER_PAYLOAD as u32) + 1);
        assert!(WorkerFrameHeader::from_bytes(&huge.to_bytes()).is_err());
    }
}
