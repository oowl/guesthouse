// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Exhaustive ATAPI / SCSI MMC-5 command tests for [`super::AhciPci`].

use std::fs::File;

use super::regs::*;
use super::tests::{AhciHarness, DATA_BASE_P0, FB_BASE_P0};

#[test]
fn inquiry_standard_and_evpd_pages() {
    let h = AhciHarness::new(&[None, None]);
    h.start_port(0, false);
    h.start_port(1, false);

    // Standard INQUIRY (36 bytes): CD-ROM (0x05), RMB=0x80, SPC-3 (0x05), GUESTHS / CD-ROM.
    let mut cdb = [0u8; 12];
    cdb[0] = 0x12;
    cdb[4] = 36;
    let (is, tfd, prdbc, data) = h.issue_atapi(0, cdb, 36, true);
    assert_eq!(is & PXIS_TFES, 0);
    assert_eq!(tfd, PXTFD_READY);
    assert_eq!(prdbc, 36);
    assert_eq!(data[0], 0x05);
    assert_eq!(data[1], 0x80);
    assert_eq!(data[2], 0x05);
    assert_eq!(data[4], 31);
    assert_eq!(&data[8..16], b"GUESTHS ");
    assert_eq!(&data[16..32], b"CD-ROM          ");

    // EVPD Page 0x00 (Supported VPD pages: 0x00, 0x80, 0x83).
    cdb[1] = 0x01;
    cdb[2] = 0x00;
    cdb[4] = 64;
    let (_, _, prdbc, vpd0) = h.issue_atapi(0, cdb, 64, true);
    assert_eq!(prdbc, 7);
    assert_eq!(vpd0, [0x05, 0x00, 0x00, 0x03, 0x00, 0x80, 0x83]);

    // EVPD Page 0x80 (Unit Serial Number differs per port).
    cdb[2] = 0x80;
    let (_, _, prdbc0, s0) = h.issue_atapi(0, cdb, 64, true);
    let (_, _, prdbc1, s1) = h.issue_atapi(1, cdb, 64, true);
    assert_eq!(prdbc0, 24);
    assert_eq!(prdbc1, 24);
    assert!(s0[4..].starts_with(b"GH-CDROM-0"));
    assert!(s1[4..].starts_with(b"GH-CDROM-1"));

    // EVPD Page 0x83 (Device Identification).
    cdb[2] = 0x83;
    let (_, _, _, id83) = h.issue_atapi(0, cdb, 64, true);
    assert_eq!(id83[1], 0x83);
    assert_eq!(id83[4], 0x02); // ASCII
    assert_eq!(id83[5], 0x01); // T10 Vendor ID
    assert!(std::str::from_utf8(&id83[8..]).unwrap().contains("GUESTHS CD-ROM-0"));

    // Unsupported EVPD page -> ILLEGAL REQUEST / INVALID FIELD IN CDB.
    cdb[2] = 0x99;
    let (is_err, _, _, _) = h.issue_atapi(0, cdb, 64, true);
    assert_ne!(is_err & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x05, 0x24, 0x00));
}

#[test]
fn mode_sense_6_and_10_honor_dbd_pages_and_lock_state() {
    let h = AhciHarness::new(&[Some(("disc.iso", 10 * 2048, 0x20))]);
    h.start_port(0, false);

    // MODE SENSE (6), page 0x2A, DBD = 0 -> 4B hdr + 8B block desc + 28B page = 40 bytes.
    let mut ms6 = [0u8; 12];
    ms6[0] = 0x1a;
    ms6[2] = 0x2a;
    ms6[4] = 64;
    let (is, _, prdbc, d) = h.issue_atapi(0, ms6, 64, true);
    assert_eq!(is & PXIS_TFES, 0);
    assert_eq!(prdbc, 40);
    assert_eq!(d[0], 39); // mode data length = 40 - 1
    assert_eq!(d[3], 8); // block descriptor length = 8
    assert_eq!(&d[9..12], &[0x00, 0x08, 0x00]); // 2048-byte block length
    assert_eq!(d[12], 0x2a);
    assert_eq!(d[12 + 6] & 0x02, 0x00); // Unlocked

    // Lock tray -> Page 0x2A byte 6 bit 1 (LockState) flips to 1.
    let mut lock = [0u8; 12];
    lock[0] = 0x1e;
    lock[4] = 0x01;
    let _ = h.issue_atapi(0, lock, 0, false);

    // MODE SENSE (10), page 0x3F (all pages: 0x01 + 0x2A), DBD = 1 -> 8B hdr + 12B + 28B = 48B.
    let mut ms10 = [0u8; 12];
    ms10[0] = 0x5a;
    ms10[1] = 0x08; // DBD = 1
    ms10[2] = 0x3f;
    ms10[8] = 64;
    let (is10, _, prdbc10, d10) = h.issue_atapi(0, ms10, 64, true);
    assert_eq!(is10 & PXIS_TFES, 0);
    assert_eq!(prdbc10, 48);
    assert_eq!(u16::from_be_bytes([d10[0], d10[1]]), 46);
    assert_eq!(u16::from_be_bytes([d10[6], d10[7]]), 0); // DBD honored
    assert_eq!(d10[8], 0x01); // Page 0x01 first
    assert_eq!(d10[20], 0x2a); // Page 0x2A second
    assert_eq!(d10[20 + 6] & 0x02, 0x02); // LockState = 1
}

#[test]
fn start_stop_unit_respects_tray_lock_and_ejects_when_unlocked() {
    let h = AhciHarness::new(&[Some(("disc.iso", 4096, 0x33))]);
    h.start_port(0, false);

    // Lock tray.
    let mut lock = [0u8; 12];
    lock[0] = 0x1e;
    lock[4] = 0x01;
    let _ = h.issue_atapi(0, lock, 0, false);

    // START STOP UNIT (LoEj=1, Start=0) while locked -> MEDIUM REMOVAL PREVENTED (0x05/0x53/0x02).
    let mut eject = [0u8; 12];
    eject[0] = 0x1b;
    eject[4] = 0x02;
    let (is_blk, _, _, _) = h.issue_atapi(0, eject, 0, false);
    assert_ne!(is_blk & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x05, 0x53, 0x02));

    // Unlock tray, then START STOP UNIT eject succeeds and empties drive.
    lock[4] = 0x00;
    let _ = h.issue_atapi(0, lock, 0, false);
    let (is_ok, _, _, _) = h.issue_atapi(0, eject, 0, false);
    assert_eq!(is_ok & PXIS_TFES, 0);

    // Drive is now empty -> TEST UNIT READY fails with NOT READY / MEDIUM NOT PRESENT.
    let (is_nr, _, _, _) = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_ne!(is_nr & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x02, 0x3a, 0x00));
}

#[test]
fn read_capacity_read10_read12_partial_last_sector_and_scatter_gather_prdt() {
    // 2.5 sectors (5120 bytes -> 3 logical 2048-byte sectors, last 1024 bytes zero-padded).
    let iso_len = 2 * 2048 + 1024;
    let h = AhciHarness::new(&[Some(("partial.iso", iso_len, 0x41))]);
    h.start_port(0, false);

    // READ CAPACITY (10) -> last_lba = 2 (3 sectors), block_len = 2048.
    let mut rcap = [0u8; 12];
    rcap[0] = 0x25;
    let (is, _, prdbc, cap) = h.issue_atapi(0, rcap, 8, true);
    assert_eq!(is & PXIS_TFES, 0);
    assert_eq!(prdbc, 8);
    assert_eq!(u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]), 2);
    assert_eq!(u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]), 2048);

    // Zero-block READ (10) succeeds with 0 bytes transferred.
    let mut r10_zero = [0u8; 12];
    r10_zero[0] = 0x28;
    let (is_z, _, prdbc_z, _) = h.issue_atapi(0, r10_zero, 2048, true);
    assert_eq!(is_z & PXIS_TFES, 0);
    assert_eq!(prdbc_z, 0);
    assert_eq!(h.ahci.cd_rd_bytes(), 0);

    // READ (10) across 3 scattered PRDT buffers in PIO mode (verifying PIO Setup FIS + zero-pad).
    let mut r10 = [0u8; 12];
    r10[0] = 0x28;
    r10[8] = 3; // 3 sectors = 6144 bytes
    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_PACKET;
    cfis[3] = 0x00; // PIO mode
    let b0 = DATA_BASE_P0;
    let b1 = DATA_BASE_P0 + 0x4000;
    let b2 = DATA_BASE_P0 + 0x8000;
    let (px_is, px_tfd, prdbc) =
        h.submit_cmd(0, 0, &cfis, Some(&r10), &[(b0, 1500, false), (b1, 2500, false), (b2, 2144, true)]);
    assert_eq!(px_tfd, PXTFD_READY);
    assert_eq!(prdbc, 6144);
    assert_ne!(px_is & PXIS_PSS, 0);
    assert_ne!(px_is & PXIS_DPS, 0);

    let mut pio_fis = [0u8; 20];
    h.mem.read_bytes(FB_BASE_P0 + RX_FIS_PIO_SETUP_OFF, &mut pio_fis).unwrap();
    assert_eq!(pio_fis[0], FIS_TYPE_PIO_SETUP);
    assert_eq!(pio_fis[15], ATA_STAT_DRDY | ATA_STAT_DSC);

    let mut got = vec![0u8; 6144];
    h.mem.read_bytes(b0, &mut got[0..1500]).unwrap();
    h.mem.read_bytes(b1, &mut got[1500..4000]).unwrap();
    h.mem.read_bytes(b2, &mut got[4000..6144]).unwrap();

    // First 5120 bytes match ISO pattern; trailing 1024 bytes are strictly zero-padded.
    for (i, &b) in got[..iso_len].iter().enumerate() {
        let exp = 0x41u8.wrapping_add((i % 251) as u8).wrapping_add(((i / 2048) & 0xff) as u8);
        assert_eq!(b, exp, "mismatch at byte {i}");
    }
    assert!(got[iso_len..].iter().all(|&b| b == 0));
    assert_eq!(h.ahci.cd_rd_bytes(), 6144);

    // READ (12) for sector 2 (partial last sector) matches bytes 4096..6144.
    let mut r12 = [0u8; 12];
    r12[0] = 0xa8;
    r12[2..6].copy_from_slice(&2u32.to_be_bytes());
    r12[6..10].copy_from_slice(&1u32.to_be_bytes());
    let (is12, _, prdbc12, s2) = h.issue_atapi(0, r12, 2048, true);
    assert_eq!(is12 & PXIS_TFES, 0);
    assert_eq!(prdbc12, 2048);
    assert_eq!(&s2[..], &got[4096..6144]);
    assert_eq!(h.ahci.cd_rd_bytes(), 6144 + 2048);

    // Out-of-range LBA -> ILLEGAL REQUEST / LBA OUT OF RANGE (0x05/0x21/0x00).
    r12[2..6].copy_from_slice(&3u32.to_be_bytes());
    let (is_oob, _, _, _) = h.issue_atapi(0, r12, 2048, true);
    assert_ne!(is_oob & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x05, 0x21, 0x00));
}

#[test]
fn read_toc_formats_0_1_2_in_lba_and_msf() {
    let sectors = 300u32;
    let h = AhciHarness::new(&[Some(("toc.iso", (sectors as usize) * 2048, 0x05))]);
    h.start_port(0, false);

    // Format 0, LBA: Track 1 (LBA 0) + Lead-out 0xAA (LBA 300).
    let mut toc = [0u8; 12];
    toc[0] = 0x43;
    toc[8] = 64;
    let (is0, _, n0, d0) = h.issue_atapi(0, toc, 64, true);
    assert_eq!(is0 & PXIS_TFES, 0);
    assert_eq!(n0, 20);
    assert_eq!(u16::from_be_bytes([d0[0], d0[1]]), 18);
    assert_eq!(d0[6], 0x01); // Track 1
    assert_eq!(u32::from_be_bytes([d0[8], d0[9], d0[10], d0[11]]), 0);
    assert_eq!(d0[14], 0xaa); // Lead-out
    assert_eq!(u32::from_be_bytes([d0[16], d0[17], d0[18], d0[19]]), sectors);

    // Format 0, MSF (cdb[1] = 0x02): Track 1 at 00:02:00 (150 frames), Lead-out at 00:06:00 (450 frames).
    toc[1] = 0x02;
    let (_, _, n0m, d0m) = h.issue_atapi(0, toc, 64, true);
    assert_eq!(n0m, 20);
    assert_eq!(&d0m[8..12], &[0x00, 0x00, 0x02, 0x00]);
    assert_eq!(&d0m[16..20], &[0x00, 0x00, 0x06, 0x00]);

    // Format 1 (Multi-session): 12 bytes, session 1..1.
    toc[1] = 0x00;
    toc[2] = 0x01;
    let (_, _, n1, d1) = h.issue_atapi(0, toc, 64, true);
    assert_eq!(n1, 12);
    assert_eq!(&d1[0..4], &[0x00, 0x0a, 0x01, 0x01]);

    // Format 2 (Full TOC): 48 bytes with points 0xA0, 0xA1, 0xA2 (00:06:00), 0x01 (00:02:00).
    toc[2] = 0x02;
    let (_, _, n2, d2) = h.issue_atapi(0, toc, 64, true);
    assert_eq!(n2, 48);
    assert_eq!(d2[7], 0xa0);
    assert_eq!(d2[18], 0xa1);
    assert_eq!(d2[29], 0xa2);
    assert_eq!(&d2[34..37], &[0x00, 0x06, 0x00]);
    assert_eq!(d2[40], 0x01);
    assert_eq!(&d2[45..48], &[0x00, 0x02, 0x00]);
}

#[test]
fn get_configuration_gesn_disc_info_track_info_mechanism_and_unknown_cdb() {
    let h = AhciHarness::new(&[Some(("cd.iso", 16 * 2048, 0x01))]);
    h.start_port(0, false);

    // 1. GET CONFIGURATION (0x46): CD-ROM profile (0x0008) for small ISO, features listed.
    let mut gc = [0u8; 12];
    gc[0] = 0x46;
    gc[8] = 96;
    let (is, _, n, d) = h.issue_atapi(0, gc, 96, true);
    assert_eq!(is & PXIS_TFES, 0);
    assert!(n >= 60);
    assert_eq!(u16::from_be_bytes([d[6], d[7]]), 0x0008); // CD-ROM profile
    assert_eq!(u16::from_be_bytes([d[8], d[9]]), 0x0000); // Profile List feature

    // Sparse 1 GiB ISO triggers DVD-ROM profile (0x0010).
    let dvd_path = h._dir.path().join("win11-dvd.iso");
    let dvd = File::create(&dvd_path).unwrap();
    dvd.set_len(1024 * 1024 * 1024).unwrap();
    h.ahci.change_disc(0, Some(&dvd_path), true).unwrap();

    // GESN with alloc_len = 4 peeks header WITHOUT consuming pending NewMedia event!
    let mut gesn = [0u8; 12];
    gesn[0] = 0x4a;
    gesn[1] = 0x01; // Polled
    gesn[4] = 0x10; // Class 4 Media
    gesn[8] = 4;
    let (_, _, n_peek, peek) = h.issue_atapi(0, gesn, 4, true);
    assert_eq!(n_peek, 4);
    assert_eq!(peek, [0x00, 0x04, 0x04, 0x10]);

    // Follow-up GESN with alloc_len = 8 still receives NewMedia (0x02), then clears to NoChange.
    gesn[8] = 8;
    let (_, _, _, ev1) = h.issue_atapi(0, gesn, 8, true);
    assert_eq!(ev1[4], 0x02); // NewMedia
    assert_eq!(ev1[5], 0x02); // Media Present
    let (_, _, _, ev2) = h.issue_atapi(0, gesn, 8, true);
    assert_eq!(ev2[4], 0x00); // NoChange

    // Non-polled GESN returns INVALID FIELD IN CDB.
    gesn[1] = 0x00;
    let (is_np, _, _, _) = h.issue_atapi(0, gesn, 8, true);
    assert_ne!(is_np & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x05, 0x24, 0x00));

    // Consume UA from DVD swap so subsequent media commands succeed.
    let _ = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_eq!(h.request_sense(0), (0x06, 0x28, 0x00));

    // GET CONFIGURATION now reports DVD-ROM profile (0x0010).
    let (_, _, _, d_dvd) = h.issue_atapi(0, gc, 96, true);
    assert_eq!(u16::from_be_bytes([d_dvd[6], d_dvd[7]]), 0x0010);

    // 2. READ DISC INFORMATION (0x51): 34 bytes, complete disc, 1 session, 1 track.
    let mut rdi = [0u8; 12];
    rdi[0] = 0x51;
    rdi[8] = 34;
    let (is_rdi, _, n_rdi, disc) = h.issue_atapi(0, rdi, 34, true);
    assert_eq!(is_rdi & PXIS_TFES, 0);
    assert_eq!(n_rdi, 34);
    assert_eq!(disc[2], 0x0e);
    assert_eq!([disc[3], disc[4], disc[5], disc[6]], [1, 1, 1, 1]);

    // 3. READ TRACK INFORMATION (0x52): track 1 size in 2048B sectors = 1 GiB / 2048 = 524288.
    let mut rti = [0u8; 12];
    rti[0] = 0x52;
    rti[1] = 0x01; // Address type = logical track number
    rti[2..6].copy_from_slice(&1u32.to_be_bytes());
    rti[8] = 36;
    let (is_rti, _, n_rti, trk) = h.issue_atapi(0, rti, 36, true);
    assert_eq!(is_rti & PXIS_TFES, 0);
    assert_eq!(n_rti, 36);
    assert_eq!(trk[2], 1);
    assert_eq!(u32::from_be_bytes([trk[24], trk[25], trk[26], trk[27]]), 524_288);

    // 4. MECHANISM STATUS (0xBD): 8-byte header with 1 slot.
    let mut ms = [0u8; 12];
    ms[0] = 0xbd;
    ms[9] = 8;
    let (is_ms, _, n_ms, mech) = h.issue_atapi(0, ms, 8, true);
    assert_eq!(is_ms & PXIS_TFES, 0);
    assert_eq!(n_ms, 8);
    assert_eq!(mech[5], 1);

    // 5. Unknown CDB (0xFF) -> CHECK CONDITION (0x05/0x20/0x00), never panics!
    let mut unk = [0u8; 12];
    unk[0] = 0xff;
    let (is_unk, tfd_unk, _, _) = h.issue_atapi(0, unk, 0, false);
    assert_ne!(is_unk & PXIS_TFES, 0);
    assert_eq!((tfd_unk >> 12) & 0x0f, 0x05);
    assert_eq!(h.request_sense(0), (0x05, 0x20, 0x00));
}
