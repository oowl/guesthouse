// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Wire protocol, PCI identity, BAR layout, and Kosmodrom register constants for `pvg-fwd`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::layout::IPA_BITS;
use crate::pci::bus::PciBdf;

// ---------------------------------------------------------------------------
// PCI Identity and BAR Layout (matching hw/display/pvg-fwd.c)
// ---------------------------------------------------------------------------

/// Default Apple PVG PCI vendor/device IDs (`kosm_only = false`).
pub const PVG_FWD_VENDOR_ID: u16 = 0x106b;
pub const PVG_FWD_DEVICE_ID: u16 = 0xeeee;

/// Kosmodrom-only PCI vendor/device IDs (`kosm_only = true`, matching `kosmfb.h` and `pvg.ko`).
pub const PVG_FWD_KOSM_VENDOR_ID: u16 = 0x1af4;
pub const PVG_FWD_KOSM_DEVICE_ID: u16 = 0x10f1;

pub const PVG_FWD_BAR_DEVICE: u8 = 0;
pub const PVG_FWD_BAR_MAPPER: u8 = 2;
pub const PVG_FWD_BAR_HOSTMEM: u8 = 2;
pub const PVG_FWD_BAR_KOSM: u8 = 4;

pub const PVG_FWD_VECTORS: u32 = 2;
pub const PVG_FWD_KOSM_VECTORS: u32 = 4;
pub const PVG_FWD_KOSM_VECTOR: u32 = 2;

pub const PVG_FWD_KOSM_PAGE: u64 = 16 * 1024;
pub const PVG_FWD_KOSM_BAR_SIZE: u64 = 2 * PVG_FWD_KOSM_PAGE;

pub const PVG_FWD_HOSTMEM_MIN: u64 = 256 * 1024 * 1024;
pub const PVG_FWD_HOSTMEM_MAX: u64 = 16 * 1024 * 1024 * 1024;
pub const PVG_FWD_HOSTMEM_DISCARD_MAX: u64 = 64 * 1024 * 1024;

// READY.c capability flags.
pub const PVG_FWD_KOSM_READY_BIT: u64 = 1;
pub const PVG_FWD_KOSM_ONLY_BIT: u64 = 2;
pub const PVG_FWD_KOSM_HOSTMEM_BIT: u64 = 4;

// BAR 4 Page 1 Kosmodrom register offsets (relative to Page 1 base 0x4000).
pub const PVG_FWD_KOSM_ID: u64 = 0x00;
pub const PVG_FWD_KOSM_KBLOCK: u64 = 0x08;
pub const PVG_FWD_KOSM_KBLOCK_SIZE: u64 = 0x10;
pub const PVG_FWD_KOSM_DEVPAGE: u64 = 0x18;
pub const PVG_FWD_KOSM_SETUP: u64 = 0x20;
pub const PVG_FWD_KOSM_STATUS: u64 = 0x28;
pub const PVG_FWD_KOSM_HOSTMEM_SIZE: u64 = 0x30;
pub const PVG_FWD_KOSM_DISCARD_OFF: u64 = 0x38;
pub const PVG_FWD_KOSM_DISCARD_LEN: u64 = 0x40;

pub const PVG_FWD_KOSM_ID_VALUE: u32 = 0x424b_4b52; // "RKKB"
pub const PVG_FWD_KOSM_STATUS_READY: u32 = 1;
pub const PVG_FWD_KOSM_STATUS_SET: u32 = 2;
pub const PVG_FWD_KOSM_STATUS_GONE: u32 = 4;

// BAR 4 Page 1 Early Framebuffer registers (0x4100..0x4120 in BAR 4, matching kosmfb.h).
pub const PVG_FWD_KOSM_FB: u64 = 0x100;
pub const PVG_FWD_KOSM_FB_ON: u64 = 0x100;
pub const PVG_FWD_KOSM_FB_COUNT: u64 = 0x104;
pub const PVG_FWD_KOSM_FB_SELECT: u64 = 0x108;
pub const PVG_FWD_KOSM_FB_SIZE: u64 = 0x10c;
pub const PVG_FWD_KOSM_FB_PAGE: u64 = 0x110;
pub const PVG_FWD_KOSM_FB_LENGTH: u64 = 0x114;
pub const PVG_FWD_KOSM_FB_DEPTH: u64 = 0x118;
pub const PVG_FWD_KOSM_FB_MODE: u64 = 0x11c;
pub const PVG_FWD_KOSM_FB_END: u64 = 0x120;
pub const PVG_FWD_KOSM_FB_NONE: u32 = 0xffff_ffff;

// ---------------------------------------------------------------------------
// Wire Protocol (`PvgFwdMessage`, 32 bytes little-endian)
// ---------------------------------------------------------------------------

pub const PVG_FWD_PROTOCOL: u32 = 1;
pub const PVG_FWD_MESSAGE_BYTES: usize = 32;

// Messages sent to `guesthouse-pvg-host`.
pub const PVG_FWD_HELLO: u32 = 1;
pub const PVG_FWD_RANGE: u32 = 2;
pub const PVG_FWD_READ: u32 = 3;
pub const PVG_FWD_WRITE: u32 = 4;
pub const PVG_FWD_RESET: u32 = 5;
pub const PVG_FWD_DOORBELL: u32 = 6;
pub const PVG_FWD_SETUP_KOSM: u32 = 7;
pub const PVG_FWD_CLOCK: u32 = 8;
pub const PVG_FWD_EARLY_FB: u32 = 9;
pub const PVG_FWD_HOSTMEM: u32 = 10;
pub const PVG_FWD_HOSTMEM_GPA: u32 = 11;

// Messages received from `guesthouse-pvg-host`.
pub const PVG_FWD_REPLY: u32 = 0x80;
pub const PVG_FWD_INTERRUPT: u32 = 0x81;
pub const PVG_FWD_READY: u32 = 0x82;

/// Callback returning the current wrapping vtimer offset (`host_counter - guest_cntvct`).
pub type ClockOffsetFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Fixed 32-byte wire frame exchanged with `guesthouse-pvg-host` over `host.sock`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PvgFwdMessage {
    pub kind: u32,
    pub arg: u32,
    pub a: u64,
    pub b: u64,
    pub c: u64,
}

impl PvgFwdMessage {
    #[inline]
    pub fn to_wire(self) -> [u8; PVG_FWD_MESSAGE_BYTES] {
        let mut buf = [0u8; PVG_FWD_MESSAGE_BYTES];
        buf[0..4].copy_from_slice(&self.kind.to_le_bytes());
        buf[4..8].copy_from_slice(&self.arg.to_le_bytes());
        buf[8..16].copy_from_slice(&self.a.to_le_bytes());
        buf[16..24].copy_from_slice(&self.b.to_le_bytes());
        buf[24..32].copy_from_slice(&self.c.to_le_bytes());
        buf
    }

    #[inline]
    pub fn from_wire(buf: &[u8; PVG_FWD_MESSAGE_BYTES]) -> Self {
        Self {
            kind: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            arg: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            a: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            b: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            c: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
        }
    }
}

/// Configuration for constructing a [`super::PvgFwdPci`] device.
#[derive(Clone, Debug)]
pub struct PvgFwdConfig {
    /// PCI Bus/Device/Function address (defaults to `00:10.0`).
    pub bdf: PciBdf,
    /// Path to `guesthouse-pvg-host`'s Unix socket (`<run_dir>/host.sock`).
    pub socket_path: PathBuf,
    /// When `true`, exposes Kosmodrom alone (`1af4:10f1`, BAR 4 + optional BAR 2 hostmem + early FB).
    pub kosm_only: bool,
    /// Optional BAR 2 host-backed shared memory size in bytes (`0` or power of 2 in `256 MiB..=16 GiB`).
    pub hostmem_size: u64,
    /// Optional path to PCI Option ROM (`kosmfb.rom`) exposed via Expansion ROM BAR `0x30`.
    pub rom_path: Option<PathBuf>,
    /// Optional pre-loaded Option ROM bytes (takes precedence over `rom_path` if set).
    pub rom_bytes: Option<Vec<u8>>,
    /// Maximum time to wait with retry/backoff while `guesthouse-pvg-host` binds `socket_path`.
    pub connect_timeout: Duration,
    /// Maximum HVF IPA width in bits (hostmem BAR 2 requires `>= 40`).
    pub max_ipa_bits: u32,
}

impl PvgFwdConfig {
    /// Default Kosmodrom-only configuration at `00:10.0` pointing at `socket_path`.
    pub fn kosm_only(socket_path: PathBuf) -> Self {
        Self {
            bdf: PciBdf::new(0, 0x10, 0),
            socket_path,
            kosm_only: true,
            hostmem_size: 0,
            rom_path: None,
            rom_bytes: None,
            connect_timeout: Duration::from_secs(5),
            max_ipa_bits: IPA_BITS,
        }
    }
}
