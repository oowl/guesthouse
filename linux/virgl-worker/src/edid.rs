// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One digital EDID 1.4 base block. DTD active sizes have twelve bits per axis.

use guesthouse_gpu_worker_proto::virgl::{VIRGL_MAX_DIM, VIRGL_MIN_DIM};

pub(crate) fn valid_dimension(size: u32) -> bool {
    (VIRGL_MIN_DIM..=VIRGL_MAX_DIM).contains(&size)
}

pub(crate) fn block(width: u32, height: u32) -> [u8; 128] {
    debug_assert!(valid_dimension(width) && valid_dimension(height));
    let mut out = [0u8; 128];
    out[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
    out[8..10].copy_from_slice(&((7u16 << 10) | (8 << 5) | 19).to_be_bytes()); // GHS
    out[10] = 1;
    out[16..25].copy_from_slice(&[1, 34, 1, 4, 0xa5, 0, 0, 120, 0x06]);
    // sRGB primaries and white point. Unused standard timings are 01 01.
    out[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
    out[38..54].fill(1);

    // Standard 1080p60 timing, or reduced blanking at up to 60 Hz within the
    // pixel clock limit of the base block (655.35 MHz).
    let (hb, vb, front, sync) =
        if (width, height) == (1920, 1080) { (280u32, 45u32, 88, 44) } else { (160, 45, 48, 32) };
    let total = (width + hb) * (height + vb);
    let hz = 60.min(655_350_000 / total);
    let clock = ((total * hz + 5000) / 10_000).max(1) as u16;
    let dtd = &mut out[54..72];
    dtd[..2].copy_from_slice(&clock.to_le_bytes());
    for (start, active, blank) in [(2, width, hb), (5, height, vb)] {
        dtd[start] = active as u8;
        dtd[start + 1] = blank as u8;
        dtd[start + 2] = (((active >> 8) << 4) | (blank >> 8)) as u8;
    }
    dtd[8..11].copy_from_slice(&[front, sync, 0x45]);
    dtd[17] = 0x1e; // progressive, digital separate sync, positive H and V
    out[75] = 0xfc;
    out[77..90].copy_from_slice(b"Guesthouse\n  ");
    out[93] = 0xfd;
    out[95..108].copy_from_slice(&[24, 75, 1, 255, 66, 1, 10, 32, 32, 32, 32, 32, 32]);
    out[111] = 0x10; // dummy descriptor, no extensions
    out[127] = 0u8.wrapping_sub(out[..127].iter().copied().fold(0, u8::wrapping_add));
    out
}
