// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Integration & security-hardening tests for the AHCI 1.3.1 controller (`AhciPci`),
//! PCI config/BAR 5, MSI/INTx delivery, COMRESET/SRST, ATA commands, dual-port hot-swap,
//! and untrusted guest DMA validation.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::regs::*;
pub(super) use super::tests_harness::*;
use super::{AhciConfig, AhciPci, CdromMedia, DiscError, SWAP_MEDIA_TIMEOUT};
use crate::gic::IrqEvent;
use crate::layout::{GICM_DOORBELL_IPA, INTID_PCIE_INTA, MSI_INTID_BASE, RAM_BASE};
use crate::pci::bus::{
    BarKind, PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus, PciDevice,
};
use crate::traits::IrqSink;

// ---------------------------------------------------------------------------
// PCI Config Space, BAR 5, HBA Registers, Reset, COMRESET & SRST Tests
// ---------------------------------------------------------------------------

#[test]
fn pci_identity_bar5_and_hba_generic_registers() {
    let h = AhciHarness::new(&[None, None]);
    assert_eq!(h.ahci.name(), "ich9-ahci");

    // PCI Type 0 header: Intel 8086:2922, Class 01:06:01, Header 0x00, INTA#.
    assert_eq!(h.ahci.config_read(0x00, 2), 0x8086);
    assert_eq!(h.ahci.config_read(0x02, 2), 0x2922);
    assert_eq!(h.ahci.config_read(0x09, 1), 0x01); // Prog-IF AHCI 1.0
    assert_eq!(h.ahci.config_read(0x0a, 1), 0x06); // Subclass SATA
    assert_eq!(h.ahci.config_read(0x0b, 1), 0x01); // Class Mass Storage
    assert_eq!(h.ahci.config_read(0x0e, 1), 0x00); // Header Type 0
    assert_eq!(h.ahci.config_read(0x3d, 1), 0x01); // INTA#
    assert_ne!(h.ahci.config_read(0x06, 2) & u64::from(PCI_STATUS_CAP_LIST), 0);

    // Capability chain: 0x34 -> PM (0x40) -> MSI (0x50) -> 0x00.
    assert_eq!(h.ahci.config_read(0x34, 1), 0x40);
    assert_eq!(h.ahci.config_read(0x40, 2), 0x5001); // PM cap, next = 0x50
    assert_eq!(h.ahci.config_read(0x50, 2), 0x0005); // MSI cap, next = 0x00

    // ICH9 MAP = 0x40 (AHCI) and PCS reflects 2 enabled + 2 present ports.
    assert_eq!(h.ahci.config_read(0x90, 1), 0x40);
    assert_eq!(h.ahci.config_read(0x92, 2), 0x0303);

    // BAR 5 (ABAR): 4 KiB 32-bit non-prefetchable MMIO, attaches cleanly on PciBus.
    let bars = h.ahci.bar_defs();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].index, 5);
    assert_eq!(bars[0].size, 0x1000);
    assert_eq!(bars[0].kind, BarKind::Mem32);

    let bus = Arc::new(PciBus::new());
    bus.add_device(Arc::clone(&h.ahci) as Arc<dyn PciDevice>).expect("add to PciBus");
    bus.config_write(h.ahci.bdf(), 0x04, 2, u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
    let abar = bus.mapped_bar_ipa(h.ahci.bdf(), 5).expect("BAR 5 mapped");
    assert_eq!(bus.mmio_read(abar + REG_VS, 4), u64::from(AHCI_VERSION_1_3_1));

    // HBA Generic Host Control registers.
    let cap = h.read32(REG_CAP);
    assert_eq!(cap & CAP_S64A, CAP_S64A);
    assert_eq!(cap & CAP_SAM, CAP_SAM);
    assert_eq!(cap & CAP_ISS_GEN3, CAP_ISS_GEN3);
    assert_eq!(cap & CAP_NCS_32, CAP_NCS_32);
    assert_eq!(cap & 0x1f, 1); // 2 ports -> NP = 1
    assert_eq!(h.read32(REG_PI), 0x03);
    assert_eq!(h.read32(REG_VS), 0x0001_0301);
    assert_eq!(h.read32(REG_GHC), GHC_AE);
    assert_eq!(h.read32(REG_CAP2), 0);
    assert_eq!(h.read32(REG_BOHC), 0);

    // Per-port reset defaults for both ports; port 2 (unimplemented) reads 0.
    for port in 0..2 {
        assert_eq!(h.read32(AhciHarness::port_off(port, PORT_SIG)), PXSIG_ATAPI);
        assert_eq!(h.read32(AhciHarness::port_off(port, PORT_TFD)), PXTFD_READY);
        assert_eq!(h.read32(AhciHarness::port_off(port, PORT_SSTS)), PXSSTS_PRESENT_GEN3_ACTIVE);
    }
    assert_eq!(h.read32(AhciHarness::port_off(2, PORT_SIG)), 0);

    // Invalid port count (0 or > 6) is rejected cleanly.
    let err0 = AhciPci::new(
        AhciConfig { bdf: PciBdf::new(0, 4, 0), intx_intid: INTID_PCIE_INTA, ports: vec![] },
        Arc::clone(&h.mem),
        Arc::clone(&h.irq) as Arc<dyn IrqSink>,
    );
    assert!(err0.is_err());
}

#[test]
fn hba_reset_comreset_and_software_reset_restore_atapi_signature() {
    let h = AhciHarness::new(&[Some(("disc.iso", 4096, 0x11))]);
    h.start_port(0, true);

    // Initial D2H signature FIS was written into PxFB + 0x40 on FRE 0 -> 1.
    let mut rx_d2h = [0u8; 20];
    h.mem.read_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &mut rx_d2h).unwrap();
    assert_eq!(rx_d2h[0], FIS_TYPE_REG_D2H);
    assert_eq!([rx_d2h[4], rx_d2h[5], rx_d2h[6], rx_d2h[12]], [0x01, 0x14, 0xeb, 0x01]);

    // Clear received FIS buffer, perform COMRESET (DET = 1 -> 0).
    h.mem.write_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &[0u8; 20]).unwrap();
    h.write32(AhciHarness::port_off(0, PORT_SCTL), PXSCTL_DET_COMRESET);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_SSTS)), 0);
    h.write32(AhciHarness::port_off(0, PORT_SCTL), 0);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_SSTS)), PXSSTS_PRESENT_GEN3_ACTIVE);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_SIG)), PXSIG_ATAPI);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_TFD)), PXTFD_READY);
    h.mem.read_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &mut rx_d2h).unwrap();
    assert_eq!(rx_d2h[0], FIS_TYPE_REG_D2H);
    assert_eq!([rx_d2h[5], rx_d2h[6]], [0x14, 0xeb]);

    // Software Reset (SRST = 1 followed by SRST = 0 with C = 0).
    h.mem.write_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &[0u8; 20]).unwrap();
    let mut srst_on = [0u8; 20];
    srst_on[0] = FIS_TYPE_REG_H2D;
    srst_on[15] = ATA_CTL_SRST;
    let (is1, tfd1, _) = h.submit_cmd(0, 0, &srst_on, None, &[]);
    assert_eq!(is1, 0);
    assert_eq!(tfd1, PXTFD_READY);

    let mut srst_off = [0u8; 20];
    srst_off[0] = FIS_TYPE_REG_H2D;
    let (_, tfd2, _) = h.submit_cmd(0, 0, &srst_off, None, &[]);
    assert_eq!(tfd2, PXTFD_READY);
    h.mem.read_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &mut rx_d2h).unwrap();
    assert_eq!(rx_d2h[0], FIS_TYPE_REG_D2H);
    assert_eq!([rx_d2h[5], rx_d2h[6]], [0x14, 0xeb]);

    // HBA Reset (GHC.HR = 1) self-clears and resets port registers while preserving mounted disc.
    h.write32(REG_GHC, GHC_AE | GHC_HR);
    assert_eq!(h.read32(REG_GHC), GHC_AE);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_CMD)), PXCMD_POD | PXCMD_SUD);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_SIG)), PXSIG_ATAPI);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_TFD)), PXTFD_READY);
}

// ---------------------------------------------------------------------------
// ATA Commands (0xA1, 0xEC, 0x08, 0xEF, 0xE0, 0xE5, 0xE7)
// ---------------------------------------------------------------------------

#[test]
fn ata_identify_packet_identify_abort_device_reset_and_misc_commands() {
    let h = AhciHarness::new(&[None]);
    h.start_port(0, false);

    // 1. IDENTIFY PACKET DEVICE (0xA1): 512 bytes, Word 0 = 0x8580, valid Word 255 checksum.
    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_IDENTIFY_PACKET;
    let (px_is, px_tfd, prdbc) = h.submit_cmd(0, 0, &cfis, None, &[(DATA_BASE_P0, 512, true)]);
    assert_eq!(px_tfd, PXTFD_READY);
    assert_eq!(prdbc, 512);
    assert_ne!(px_is & PXIS_PSS, 0);
    assert_ne!(px_is & PXIS_DPS, 0);

    let mut id = [0u8; 512];
    h.mem.read_bytes(DATA_BASE_P0, &mut id).unwrap();
    let word = |idx: usize| u16::from_le_bytes([id[idx * 2], id[idx * 2 + 1]]);
    assert_eq!(word(0), 0x8580);
    assert_ne!(word(49) & 0x0300, 0); // DMA + LBA
    assert_eq!(word(53) & 0x0006, 0x0006);
    assert_eq!(word(76) & 0x000e, 0x000e); // SATA Gen1..3
    assert_ne!(word(82) & 0x0010, 0); // PACKET feature set
    assert_eq!(id[510], 0xa5);
    assert_eq!(id.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);

    // Verify ATA-swapped model string in words 27..=46.
    let mut model = String::new();
    for idx in 27..=46 {
        let w = word(idx);
        model.push((w >> 8) as u8 as char);
        model.push((w & 0xff) as u8 as char);
    }
    assert!(model.starts_with("Guesthouse ATAPI CD-ROM"), "got model '{model}'");

    // 2. IDENTIFY DEVICE (0xEC): aborts with ERR | ABRT and restores ATAPI signature in D2H FIS.
    cfis[2] = ATA_CMD_IDENTIFY;
    let (px_is, px_tfd, prdbc) = h.submit_cmd(0, 1, &cfis, None, &[(DATA_BASE_P0, 512, false)]);
    assert_eq!(prdbc, 0);
    assert_ne!(px_is & PXIS_TFES, 0);
    assert_eq!(px_tfd & 0xff, u32::from(ATA_STAT_DRDY | ATA_STAT_DSC | ATA_STAT_ERR));
    assert_eq!((px_tfd >> 8) & 0xff, u32::from(ATA_ERR_ABRT));
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_SIG)), PXSIG_ATAPI);
    let mut d2h = [0u8; 20];
    h.mem.read_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &mut d2h).unwrap();
    assert_eq!(d2h[0], FIS_TYPE_REG_D2H);
    assert_eq!(d2h[3], ATA_ERR_ABRT);
    assert_eq!([d2h[5], d2h[6]], [0x14, 0xeb]);

    // 3. DEVICE RESET (0x08): clears error and restores ready + ATAPI signature.
    cfis[2] = ATA_CMD_DEVICE_RESET;
    let (px_is, px_tfd, _) = h.submit_cmd(0, 2, &cfis, None, &[]);
    assert_eq!(px_is & PXIS_TFES, 0);
    assert_eq!(px_tfd, PXTFD_READY);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_SIG)), PXSIG_ATAPI);

    // 4. SET FEATURES, STANDBY IMMEDIATE, CHECK POWER MODE, FLUSH CACHE succeed cleanly.
    for op in [ATA_CMD_SET_FEATURES, ATA_CMD_STANDBY_IMMEDIATE, ATA_CMD_CHECK_POWER_MODE, ATA_CMD_FLUSH_CACHE]
    {
        cfis[2] = op;
        let (px_is, px_tfd, _) = h.submit_cmd(0, 3, &cfis, None, &[]);
        assert_eq!(px_is & PXIS_TFES, 0, "opcode 0x{op:02x}");
        assert_eq!(px_tfd, PXTFD_READY, "opcode 0x{op:02x}");
        if op == ATA_CMD_CHECK_POWER_MODE {
            h.mem.read_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &mut d2h).unwrap();
            assert_eq!(d2h[12], 0xff); // Active/Idle power mode
        }
    }
}

// ---------------------------------------------------------------------------
// Legacy INTx, PCI_COMMAND_INTX_DISABLE, and Single-MSI Delivery
// ---------------------------------------------------------------------------

#[test]
fn intx_and_single_msi_interrupt_semantics() {
    let h = AhciHarness::new(&[None, None]);
    h.start_port(0, true);
    h.start_port(1, true);
    let _ = h.irq.take_events();

    // Issue SET FEATURES on Port 0 -> asserts legacy INTx and sets PCI Status Interrupt bit.
    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_SET_FEATURES;
    let _ = h.submit_cmd(0, 0, &cfis, None, &[]);
    assert_eq!(h.read32(REG_IS), 0x01);
    assert_ne!(h.ahci.config_read(0x06, 2) & u64::from(PCI_STATUS_INTERRUPT), 0);
    assert_eq!(h.irq.take_events(), vec![IrqEvent::Spi { intid: INTID_PCIE_INTA + 3, level: true }]);

    // PCI_COMMAND_INTX_DISABLE masks the SPI line without clearing IS.
    h.ahci.on_command_changed(PCI_COMMAND_INTX_DISABLE);
    assert_eq!(h.irq.take_events(), vec![IrqEvent::Spi { intid: INTID_PCIE_INTA + 3, level: false }]);
    h.ahci.on_command_changed(0);
    assert_eq!(h.irq.take_events(), vec![IrqEvent::Spi { intid: INTID_PCIE_INTA + 3, level: true }]);

    // Clearing IS before clearing PxIS keeps IS set per AHCI 1.3.1 Section 3.1.3.
    h.write32(REG_IS, 0x01);
    assert_eq!(h.read32(REG_IS), 0x01);

    // Clearing PxIS first, then IS deasserts legacy INTx cleanly.
    h.write32(AhciHarness::port_off(0, PORT_IS), u32::MAX);
    h.write32(REG_IS, 0x01);
    assert_eq!(h.read32(REG_IS), 0);
    assert_eq!(h.irq.take_events(), vec![IrqEvent::Spi { intid: INTID_PCIE_INTA + 3, level: false }]);

    // Enable 1-vector MSI in PCI config space (cap at 0x50).
    h.ahci.config_write(CAP_MSI_OFF + 0x04, 4, GICM_DOORBELL_IPA);
    h.ahci.config_write(CAP_MSI_OFF + 0x08, 4, 0);
    h.ahci.config_write(CAP_MSI_OFF + 0x0c, 2, u64::from(MSI_INTID_BASE + 5));
    h.ahci.config_write(CAP_MSI_OFF + 0x02, 2, 1); // MSI Enable

    // Complete commands on Port 0 then Port 1 while Port 0 IS is still latched.
    let _ = h.submit_cmd(0, 0, &cfis, None, &[]);
    assert_eq!(
        h.irq.take_events(),
        vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 5 }]
    );

    // Complete on Port 1 without clearing Port 0 IS -> clearing only Port 0 triggers re-MSI for Port 1!
    let clb1 = AhciHarness::clb_for(1);
    let ct1 = AhciHarness::ct_for(1);
    let mut hdr = [0u8; 32];
    hdr[0..4].copy_from_slice(&5u32.to_le_bytes());
    hdr[8..12].copy_from_slice(&(ct1 as u32).to_le_bytes());
    hdr[12..16].copy_from_slice(&((ct1 >> 32) as u32).to_le_bytes());
    h.mem.write_bytes(clb1, &hdr).unwrap();
    h.mem.write_bytes(ct1, &cfis).unwrap();
    h.write32(AhciHarness::port_off(1, PORT_CI), 1);
    assert_eq!(h.read32(REG_IS), 0x03);
    assert!(h.irq.take_events().is_empty());

    h.write32(AhciHarness::port_off(0, PORT_IS), u32::MAX);
    h.write32(REG_IS, 0x01);
    assert_eq!(h.read32(REG_IS), 0x02);
    assert_eq!(
        h.irq.take_events(),
        vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 5 }]
    );
}

// ---------------------------------------------------------------------------
// Dual-Port Read Counters & Live Hot-Swap (`change_disc` / `eject_disc`)
// ---------------------------------------------------------------------------

#[test]
fn dual_port_read_counters_and_live_hotswap_with_tray_lock() {
    let h = AhciHarness::new(&[Some(("win11.iso", 8 * 2048, 0x10)), Some(("answer.iso", 4 * 2048, 0x90))]);
    h.start_port(0, true);
    h.start_port(1, true);

    // Read 3 sectors on Port 0 and 2 sectors on Port 1.
    let mut r0 = [0u8; 12];
    r0[0] = 0x28;
    r0[8] = 3;
    let (is0, _, n0, buf0) = h.issue_atapi(0, r0, 3 * 2048, true);
    assert_eq!(is0 & PXIS_TFES, 0);
    assert_eq!(n0, 3 * 2048);
    assert_eq!(buf0[0], 0x10);

    let mut r1 = [0u8; 12];
    r1[0] = 0x28;
    r1[8] = 2;
    let (is1, _, n1, buf1) = h.issue_atapi(1, r1, 2 * 2048, true);
    assert_eq!(is1 & PXIS_TFES, 0);
    assert_eq!(n1, 2 * 2048);
    assert_eq!(buf1[0], 0x90);

    // Port 0 counter tracks Port 0 only; total tracks Port 0 + Port 1.
    assert_eq!(h.ahci.cd_rd_bytes(), 3 * 2048);
    assert_eq!(h.ahci.total_cd_rd_bytes(), 5 * 2048);

    // Lock Port 0 tray via PREVENT ALLOW MEDIUM REMOVAL (0x1E).
    let mut lock_cdb = [0u8; 12];
    lock_cdb[0] = 0x1e;
    lock_cdb[4] = 0x01;
    let (is_l, _, _, _) = h.issue_atapi(0, lock_cdb, 0, false);
    assert_eq!(is_l & PXIS_TFES, 0);

    // Non-forced eject/change must fail with an error containing "is locked".
    let err = h.ahci.eject_disc(0, false).expect_err("locked eject must fail");
    assert!(err.contains("is locked"), "unexpected err: {err}");
    let iso2 = write_pattern_iso(&h._dir, "swap.iso", 6 * 2048, 0x55);
    let err = h.ahci.change_disc(0, Some(&iso2), false).expect_err("locked swap must fail");
    assert!(err.contains("is locked"), "unexpected err: {err}");

    // Out-of-range port fails cleanly.
    assert!(h.ahci.change_disc(2, Some(&iso2), true).is_err());

    // Forced hot-swap succeeds, raises PRCS|DHRS interrupt, sets UA + NewMedia event.
    h.write32(AhciHarness::port_off(0, PORT_IS), u32::MAX);
    h.write32(AhciHarness::port_off(1, PORT_IS), u32::MAX);
    h.write32(REG_IS, 0x03);
    let _ = h.irq.take_events();
    h.ahci.change_disc(0, Some(&iso2), true).expect("forced change_disc");
    assert_ne!(h.read32(AhciHarness::port_off(0, PORT_IS)) & (PXIS_PRCS | PXIS_DHRS), 0);
    assert_eq!(h.read32(REG_IS), 0x01);
    assert_eq!(h.irq.take_events(), vec![IrqEvent::Spi { intid: INTID_PCIE_INTA + 3, level: true }]);

    // GESN reports NewMedia (0x02) + media present (0x02).
    let mut gesn = [0u8; 12];
    gesn[0] = 0x4a;
    gesn[1] = 0x01;
    gesn[4] = 0x10;
    gesn[8] = 8;
    let (_, _, _, ev) = h.issue_atapi(0, gesn, 8, true);
    assert_eq!(ev, [0x00, 0x04, 0x04, 0x10, 0x02, 0x02, 0x00, 0x00]);

    // First TEST UNIT READY reports UNIT ATTENTION (0x06/0x28/0x00); second returns GOOD.
    let (is_ua, _, _, _) = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_ne!(is_ua & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x06, 0x28, 0x00));
    let (is_ok, _, _, _) = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_eq!(is_ok & PXIS_TFES, 0);

    // Reading LBA 0 now returns bytes from the new ISO!
    let mut r_new = [0u8; 12];
    r_new[0] = 0x28;
    r_new[8] = 1;
    let (_, _, _, new_buf) = h.issue_atapi(0, r_new, 2048, true);
    assert_eq!(new_buf[0], 0x55);

    // Ejecting Port 0 triggers MediaRemoval + UA -> NOT READY / MEDIUM NOT PRESENT.
    h.ahci.eject_disc(0, false).expect("unlocked eject");
    let (_, _, _, ev2) = h.issue_atapi(0, gesn, 8, true);
    assert_eq!(ev2, [0x00, 0x04, 0x04, 0x10, 0x03, 0x00, 0x00, 0x00]);
    let (is_ua2, _, _, _) = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_ne!(is_ua2 & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x06, 0x28, 0x00));
    let (is_nr, _, _, _) = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_ne!(is_nr & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x02, 0x3a, 0x00));
}

// ---------------------------------------------------------------------------
// Security Hardening Tests (O_NOFOLLOW, PRDT Cap, Transfer Cap, OOB GPAs)
// ---------------------------------------------------------------------------

#[test]
fn cdrom_media_rejects_symlinks_and_directories() {
    let dir = TempDir::new().expect("tempdir");
    let target = write_pattern_iso(&dir, "real.iso", 2048, 0x42);
    let link = dir.path().join("link.iso");
    symlink(&target, &link).expect("create symlink");

    // Symlink rejected by O_NOFOLLOW.
    assert!(CdromMedia::open(&link).is_err());
    // Directory rejected by regular-file fstat check.
    assert!(CdromMedia::open(dir.path()).is_err());
    // Named pipe (FIFO) rejected without blocking (O_NONBLOCK + regular-file check).
    let fifo = dir.path().join("pipe.iso");
    let cfifo = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path passed to mkfifo(2) inside test tempdir.
    assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
    assert!(CdromMedia::open(&fifo).is_err());
    // Regular file succeeds.
    let media = CdromMedia::open(&target).expect("open regular file");
    assert_eq!(media.byte_len(), 2048);
    assert_eq!(media.sector_count(), 1);
    let _ = fs::remove_file(&link);
    let _ = fs::remove_file(&fifo);
}

#[test]
fn security_caps_reject_excessive_prdt_oversized_read_and_bad_gpas() {
    let h = AhciHarness::new(&[Some(("big.iso", 64 * 2048, 0x77))]);
    h.start_port(0, false);

    // 1. A PRDT that runs out of guest RAM is rejected cleanly with HBFS | TFES, no panic.
    let hdr_gpa = CLB_BASE_P0;
    let ct_gpa = RAM_BASE + TEST_RAM_SIZE as u64 - 0x100;
    let mut hdr = [0u8; 32];
    let dw0 = 5u32 | (u32::from(u16::MAX) << 16);
    hdr[0..4].copy_from_slice(&dw0.to_le_bytes());
    hdr[8..12].copy_from_slice(&(ct_gpa as u32).to_le_bytes());
    hdr[12..16].copy_from_slice(&((ct_gpa >> 32) as u32).to_le_bytes());
    h.mem.write_bytes(hdr_gpa, &hdr).unwrap();
    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_IDENTIFY_PACKET;
    h.mem.write_bytes(ct_gpa, &cfis).unwrap();
    h.write32(AhciHarness::port_off(0, PORT_IS), u32::MAX);
    h.write32(AhciHarness::port_off(0, PORT_CI), 1);
    let px_is = h.read32(AhciHarness::port_off(0, PORT_IS));
    assert_ne!(px_is & PXIS_HBFS, 0);
    assert_ne!(px_is & PXIS_TFES, 0);
    assert_eq!(h.mem.read_u32_le(hdr_gpa + 4).unwrap(), 0);

    // 2. Unmapped PRDT DBA GPA triggers HBDS | TFES cleanly without panicking.
    let mut inq = [0u8; 12];
    inq[0] = 0x12;
    inq[4] = 36;
    cfis[2] = ATA_CMD_PACKET;
    let (px_is, _, prdbc) = h.submit_cmd(0, 0, &cfis, Some(&inq), &[(u64::MAX - 16, 36, false)]);
    assert_ne!(px_is & PXIS_HBDS, 0);
    assert_ne!(px_is & PXIS_TFES, 0);
    assert_eq!(prdbc, 0);

    // 3. Invalid CFL (< 5) and unknown FIS type are rejected cleanly.
    hdr[0..4].copy_from_slice(&2u32.to_le_bytes()); // CFL = 2 (< 5)
    h.mem.write_bytes(hdr_gpa, &hdr).unwrap();
    h.write32(AhciHarness::port_off(0, PORT_IS), u32::MAX);
    h.write32(AhciHarness::port_off(0, PORT_CI), 1);
    assert_ne!(h.read32(AhciHarness::port_off(0, PORT_IS)) & PXIS_HBFS, 0);

    // 4. READ (12) requesting > 4 MiB (> 2048 sectors) or overflowing LBA+blocks fails cleanly.
    let big_iso = File::create(h._dir.path().join("huge.iso")).unwrap();
    big_iso.set_len(6 * 1024 * 1024).unwrap(); // Sparse 6 MiB file
    h.ahci.change_disc(0, Some(&h._dir.path().join("huge.iso")), true).unwrap();
    let _ = h.issue_atapi(0, [0u8; 12], 0, false); // consume UA
    let _ = h.request_sense(0);

    let mut read12_huge = [0u8; 12];
    read12_huge[0] = 0xa8;
    // 2049 sectors = 4 MiB + 2 KiB > MAX_ATAPI_TRANSFER_BYTES
    read12_huge[6..10].copy_from_slice(&2049u32.to_be_bytes());
    let (px_is, _, prdbc, _) = h.issue_atapi(0, read12_huge, 4096, true);
    assert_ne!(px_is & PXIS_TFES, 0);
    assert_eq!(prdbc, 0);
    assert_eq!(h.request_sense(0), (0x05, 0x24, 0x00));

    // LBA + blocks u32/u64 overflow -> LBA OUT OF RANGE (0x05/0x21/0x00).
    let mut read12_ovf = [0u8; 12];
    read12_ovf[0] = 0xa8;
    read12_ovf[2..6].copy_from_slice(&u32::MAX.to_be_bytes());
    read12_ovf[6..10].copy_from_slice(&10u32.to_be_bytes());
    let (px_is, _, _, _) = h.issue_atapi(0, read12_ovf, 4096, true);
    assert_ne!(px_is & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x05, 0x21, 0x00));
}

#[test]
fn wide_mmio_subdword_rw1c_max_prdt_and_pci_device_reset() {
    let h = AhciHarness::new(&[Some(("disc.iso", 2 * 2048, 0x31))]);

    // 64-bit BAR write/read of PxCLB+PxCLBU and PxFB+PxFBU (respecting alignment masks).
    h.ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_CLB), 8, CLB_BASE_P0 | 0x3ff);
    h.ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_FB), 8, FB_BASE_P0 | 0xff);
    assert_eq!(h.ahci.bar_read(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_CLB), 8), CLB_BASE_P0);
    assert_eq!(h.ahci.bar_read(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_FB), 8), FB_BASE_P0);

    h.start_port(0, true);

    // One PRDT entry to each word of a 512-byte IDENTIFY.
    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_IDENTIFY_PACKET;
    let prds: Vec<(u64, usize, bool)> =
        (0..256).map(|i| (DATA_BASE_P0 + (i as u64) * 2, 2, i + 1 == 256)).collect();
    let (px_is, px_tfd, prdbc) = h.submit_cmd(0, 0, &cfis, None, &prds);
    assert_eq!(px_tfd, PXTFD_READY);
    assert_eq!(prdbc, 512);
    assert_ne!(px_is & PXIS_PSS, 0);
    assert_ne!(px_is & PXIS_DPS, 0);

    // Sub-dword (1-byte) write to PxIS byte 0 clears ONLY DHRS/PSS/DPS, preserving high bytes.
    // First trigger TFES (bit 30 in byte 3) + DHRS (bit 0 in byte 0) via IDENTIFY DEVICE (0xEC).
    cfis[2] = ATA_CMD_IDENTIFY;
    let (px_is_err, _, _) = h.submit_cmd(0, 0, &cfis, None, &[]);
    assert_ne!(px_is_err & PXIS_TFES, 0);
    assert_ne!(px_is_err & PXIS_DHRS, 0);
    h.ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_IS), 1, u64::from(PXIS_DHRS));
    let after = h.read32(AhciHarness::port_off(0, PORT_IS));
    assert_eq!(after & PXIS_DHRS, 0);
    assert_ne!(after & PXIS_TFES, 0);

    // Read 1 sector to advance cd_rd_bytes, enable MSI, then invoke PciDevice::reset().
    let mut r10 = [0u8; 12];
    r10[0] = 0x28;
    r10[8] = 1;
    let (is_r, _, prdbc_r, _) = h.issue_atapi(0, r10, 2048, true);
    assert_eq!(is_r & PXIS_TFES, 0);
    assert_eq!(prdbc_r, 2048);
    assert_eq!(h.ahci.cd_rd_bytes(), 2048);

    h.ahci.config_write(CAP_MSI_OFF + 0x02, 2, 1);
    h.ahci.config_write(0x3c, 1, 0x0b);
    h.ahci.reset();

    // MSI, interrupt_line, GHC, IS, and port regs reset; disc and cumulative cd_rd_bytes survive.
    assert_eq!(h.ahci.config_read(CAP_MSI_OFF + 0x02, 2) & 1, 0);
    assert_eq!(h.ahci.config_read(0x3c, 1), 0);
    assert_eq!(h.read32(REG_GHC), GHC_AE);
    assert_eq!(h.read32(REG_IS), 0);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_SIG)), PXSIG_ATAPI);
    assert_eq!(h.ahci.cd_rd_bytes(), 2048);
    h.start_port(0, false);
    let (is_tur, _, _, _) = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_eq!(is_tur & PXIS_TFES, 0);
}

#[test]
fn async_atapi_read_offloads_mmio_synchronizes_change_disc_fd_and_joins_on_reset_and_drop() {
    let h = AhciHarness::new(&[Some(("disc-a.iso", 4 * 2048, 0x22)), Some(("disc-b.iso", 2 * 2048, 0x88))]);
    h.start_port(0, true);
    h.start_port(1, true);
    let _ = h.irq.take_events();

    // 1. CdromMedia::from_fd validates regular readable files and rejects sockets / write-only FDs.
    let (sock_a, _sock_b) = UnixStream::pair().unwrap();
    assert!(CdromMedia::from_fd(OwnedFd::from(sock_a)).is_err());
    let wo_path = h._dir.path().join("writeonly.iso");
    let wo_file = OpenOptions::new().write(true).create(true).truncate(true).open(&wo_path).unwrap();
    assert!(CdromMedia::from_fd(OwnedFd::from(wo_file)).is_err());

    // 2. Install a barrier hook in the worker so the READ(10) stays paused in flight.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_w = Arc::clone(&entered);
    let release_w = Arc::clone(&release);
    h.ahci.set_read_hook(Some(Arc::new(move || {
        entered_w.wait();
        release_w.wait();
    })));

    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_PACKET;
    cfis[3] = 0x01; // DMA
    let mut r10 = [0u8; 12];
    r10[0] = 0x28;
    r10[8] = 2;

    // MMIO write to PxCI must return immediately without blocking on ISO file I/O.
    let t0 = Instant::now();
    let hdr_gpa = h.submit_cmd_nowait(0, 0, &cfis, Some(&r10), &[(DATA_BASE_P0, 4096, true)]);
    assert!(t0.elapsed() < Duration::from_millis(100), "PxCI write blocked on ATAPI read");
    entered.wait();

    // While Port 0's read is parked in flight:
    // - PxCI bit 0 stays set
    // - MMIO reads and Port 1 metadata CDBs stay responsive (zero deadlock!)
    assert_ne!(h.read32(AhciHarness::port_off(0, PORT_CI)) & 1, 0);
    assert_eq!(h.read32(REG_VS), AHCI_VERSION_1_3_1);
    let mut inq = [0u8; 12];
    inq[0] = 0x12;
    inq[4] = 36;
    let (is1, _, prdbc1, _) = h.issue_atapi(1, inq, 36, true);
    assert_eq!((is1 & PXIS_TFES, prdbc1), (0, 36));

    // Spawn concurrent `change_disc_fd` on Port 0 while the read is in flight; it must wait cleanly.
    let new_iso = write_pattern_iso(&h._dir, "disc-c.iso", 4 * 2048, 0x99);
    let new_fd = OwnedFd::from(File::open(&new_iso).unwrap());
    let ahci_swap = Arc::clone(&h.ahci);
    let swap_handle = thread::spawn(move || ahci_swap.change_disc_fd(new_fd, true));
    thread::sleep(Duration::from_millis(15));
    assert!(!swap_handle.is_finished(), "change_disc_fd must synchronize with in-flight read");

    // Release the in-flight read -> completes with Disc A bytes, clears PxCI, fires IRQ, then swap finishes!
    h.ahci.set_read_hook(None);
    release.wait();
    swap_handle.join().unwrap().expect("change_disc_fd must succeed after in-flight read");

    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_CI)) & 1, 0);
    assert_eq!(h.mem.read_u32_le(hdr_gpa + 4).unwrap(), 4096);
    let mut old_buf = [0u8; 4];
    h.mem.read_bytes(DATA_BASE_P0, &mut old_buf).unwrap();
    assert_eq!(old_buf[0], 0x22, "in-flight read must return pre-swap ISO bytes");
    assert_ne!(h.read32(AhciHarness::port_off(0, PORT_IS)) & (PXIS_PRCS | PXIS_DHRS), 0);
    assert!(!h.irq.take_events().is_empty());

    // Consume Unit Attention from swap and verify subsequent async read serves Disc C bytes.
    let (is_ua, _, _, _) = h.issue_atapi(0, [0u8; 12], 0, false);
    assert_ne!(is_ua & PXIS_TFES, 0);
    assert_eq!(h.request_sense(0), (0x06, 0x28, 0x00));

    let mut r1 = [0u8; 12];
    r1[0] = 0x28;
    r1[8] = 1;
    let (is_new, _, n_new, buf_new) = h.issue_atapi(0, r1, 2048, true);
    assert_eq!((is_new & PXIS_TFES, n_new, buf_new[0]), (0, 2048, 0x99));

    // Locked tray check returns DiscError::TrayLocked on non-forced change_disc_fd.
    let mut lock_cdb = [0u8; 12];
    lock_cdb[0] = 0x1e;
    lock_cdb[4] = 0x01;
    let _ = h.issue_atapi(0, lock_cdb, 0, false);
    let fd_locked = OwnedFd::from(File::open(&new_iso).unwrap());
    assert_eq!(h.ahci.change_disc_fd(fd_locked, false), Err(DiscError::TrayLocked));

    // Reset returns immediately without blocking on a parked read, discards stale completions,
    // and Drop cleanly joins the long-lived worker once released.
    let ent2 = Arc::new(Barrier::new(2));
    let rel2 = Arc::new(Barrier::new(2));
    let ent2_w = Arc::clone(&ent2);
    let rel2_w = Arc::clone(&rel2);
    h.ahci.set_read_hook(Some(Arc::new(move || {
        ent2_w.wait();
        rel2_w.wait();
    })));
    let _ = h.submit_cmd_nowait(0, 0, &cfis, Some(&r1), &[(DATA_BASE_P0, 2048, false)]);
    ent2.wait();
    h.ahci.set_read_hook(None);
    let t_reset = Instant::now();
    h.ahci.reset();
    assert!(
        t_reset.elapsed() < Duration::from_millis(100),
        "controller reset must not block on stalled worker read"
    );
    assert_eq!(h.ahci.port_in_flight_mask(0), 0);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_CI)), 0);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_IS)), 0);
    rel2.wait();
    // Give the worker a moment to observe the stale generation and discard cleanly, then drop.
    thread::sleep(Duration::from_millis(10));
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_CI)), 0);
    assert_eq!(h.read32(AhciHarness::port_off(0, PORT_IS)), 0);
    drop(h);
}

#[test]
fn concurrent_controller_resets_and_atapi_reads_never_leak_in_flight_or_wedge_disc_swap() {
    let h = AhciHarness::new(&[Some(("race-a.iso", 8 * 2048, 0x33))]);
    let iso_b = write_pattern_iso(&h._dir, "race-b.iso", 8 * 2048, 0x66);
    let iso_c = write_pattern_iso(&h._dir, "race-c.iso", 8 * 2048, 0x99);

    // Pre-stage a valid READ(10) command slot in guest RAM so vCPU threads can hammer MMIO.
    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_PACKET;
    cfis[3] = 0x01; // DMA
    let mut r10 = [0u8; 12];
    r10[0] = 0x28;
    r10[8] = 4;
    let _ = h.stage_cmd_slot(0, 0, &cfis, Some(&r10), &[(DATA_BASE_P0, 4 * 2048, false)]);

    let stop = Arc::new(AtomicBool::new(false));
    let start = Arc::new(Barrier::new(4));

    // vCPU threads 0 & 1 continuously re-arm Port 0 and issue READ(10) commands.
    let mut readers = Vec::new();
    for _ in 0..2 {
        let ahci = Arc::clone(&h.ahci);
        let stop_t = Arc::clone(&stop);
        let start_t = Arc::clone(&start);
        readers.push(thread::spawn(move || {
            start_t.wait();
            while !stop_t.load(Ordering::Relaxed) {
                let clb = AhciHarness::clb_for(0);
                let fb = AhciHarness::fb_for(0);
                ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_CLB), 4, clb & 0xffff_ffff);
                ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_CLBU), 4, clb >> 32);
                ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_FB), 4, fb & 0xffff_ffff);
                ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_FBU), 4, fb >> 32);
                ahci.bar_write(
                    AHCI_ABAR_INDEX,
                    AhciHarness::port_off(0, PORT_CMD),
                    4,
                    u64::from(PXCMD_POD | PXCMD_SUD | PXCMD_FRE | PXCMD_ATAPI | PXCMD_ST),
                );
                ahci.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_CI), 4, 1);
            }
        }));
    }

    // vCPU thread 2 hammers PCI reset, GHC.HR, PORT_CMD stop, and COMRESET concurrently.
    let ahci_rst = Arc::clone(&h.ahci);
    let stop_rst = Arc::clone(&stop);
    let start_rst = Arc::clone(&start);
    let resetter = thread::spawn(move || {
        start_rst.wait();
        for iter in 0..400u32 {
            match iter % 4 {
                0 => ahci_rst.reset(),
                1 => ahci_rst.bar_write(AHCI_ABAR_INDEX, REG_GHC, 4, u64::from(GHC_AE | GHC_HR)),
                2 => ahci_rst.bar_write(
                    AHCI_ABAR_INDEX,
                    AhciHarness::port_off(0, PORT_CMD),
                    4,
                    u64::from(PXCMD_POD | PXCMD_SUD | PXCMD_FRE | PXCMD_ATAPI),
                ),
                _ => {
                    ahci_rst.bar_write(
                        AHCI_ABAR_INDEX,
                        AhciHarness::port_off(0, PORT_SCTL),
                        4,
                        u64::from(PXSCTL_DET_COMRESET),
                    );
                    ahci_rst.bar_write(AHCI_ABAR_INDEX, AhciHarness::port_off(0, PORT_SCTL), 4, 0);
                }
            }
            if iter % 8 == 0 {
                thread::yield_now();
            }
        }
        stop_rst.store(true, Ordering::Release);
    });

    // Main thread concurrently performs live path and FD disc swaps during the reset/read storm.
    start.wait();
    for swap_i in 0..16u32 {
        let t0 = Instant::now();
        if swap_i % 2 == 0 {
            h.ahci.change_disc(0, Some(&iso_b), true).expect("concurrent change_disc must succeed");
        } else {
            let fd = OwnedFd::from(File::open(&iso_c).unwrap());
            h.ahci.change_disc_fd(fd, true).expect("concurrent change_disc_fd must succeed");
        }
        assert!(t0.elapsed() < Duration::from_millis(500), "disc swap stalled during reset storm");
    }

    resetter.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }

    // After the storm, final swaps (path and FD) complete promptly and `in_flight_mask` drains to 0.
    let t_final = Instant::now();
    h.ahci.change_disc(0, Some(&iso_b), true).expect("post-race change_disc must succeed");
    let fd_c = OwnedFd::from(File::open(&iso_c).unwrap());
    h.ahci.change_disc_fd(fd_c, true).expect("post-race change_disc_fd must succeed");
    assert!(t_final.elapsed() < Duration::from_millis(500), "post-race disc swap hung or leaked in_flight");
    assert_eq!(h.ahci.port_in_flight_mask(0), 0, "in_flight_mask leaked after reset/read race");

    // Port still serves valid reads from the newly swapped ISO after the race.
    h.start_port(0, false);
    let _ = h.issue_atapi(0, [0u8; 12], 0, false); // consume Unit Attention
    let _ = h.request_sense(0);
    let mut r1 = [0u8; 12];
    r1[0] = 0x28;
    r1[8] = 1;
    let (is_ok, _, n_ok, buf) = h.issue_atapi(0, r1, 2048, true);
    assert_eq!((is_ok & PXIS_TFES, n_ok, buf[0]), (0, 2048, 0x99));
}

#[test]
fn swap_port_media_respects_bounded_timeout_when_read_stalls() {
    assert_eq!(SWAP_MEDIA_TIMEOUT, Duration::from_secs(2));

    let h = AhciHarness::new(&[Some(("stalled-a.iso", 4 * 2048, 0x2a))]);
    let iso_b = write_pattern_iso(&h._dir, "stalled-b.iso", 4 * 2048, 0x7b);
    h.start_port(0, false);

    // Park a READ(10) inside the worker to simulate a stalled host volume.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_w = Arc::clone(&entered);
    let release_w = Arc::clone(&release);
    h.ahci.set_read_hook(Some(Arc::new(move || {
        entered_w.wait();
        release_w.wait();
    })));

    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_PACKET;
    cfis[3] = 0x01;
    let mut r10 = [0u8; 12];
    r10[0] = 0x28;
    r10[8] = 1;
    let _ = h.submit_cmd_nowait(0, 0, &cfis, Some(&r10), &[(DATA_BASE_P0, 2048, false)]);
    entered.wait();

    // Bounded `change_disc_fd_with_timeout` returns a busy error promptly instead of hanging.
    let fd_b = OwnedFd::from(File::open(&iso_b).unwrap());
    let t0 = Instant::now();
    let err_fd = h
        .ahci
        .change_disc_fd_with_timeout(0, fd_b, true, Duration::from_millis(60))
        .expect_err("stalled read must time out disc swap");
    let elapsed_fd = t0.elapsed();
    assert!(err_fd.to_string().contains("busy"), "unexpected fd swap error: {err_fd}");
    assert!(elapsed_fd >= Duration::from_millis(50), "timeout returned too early: {elapsed_fd:?}");
    assert!(elapsed_fd < Duration::from_millis(500), "timeout exceeded bound: {elapsed_fd:?}");
    assert_eq!(h.ahci.port_swap_waiters(0), 0, "swap_waiters must be decremented on timeout");

    // Bounded path/eject swap also returns busy error promptly and preserves existing media.
    let t1 = Instant::now();
    let err_eject = h
        .ahci
        .change_disc_with_timeout(0, None, true, Duration::from_millis(40))
        .expect_err("stalled read must time out eject");
    assert!(err_eject.contains("busy"), "unexpected eject error: {err_eject}");
    assert!(t1.elapsed() < Duration::from_millis(500));
    assert_eq!(h.ahci.port_swap_waiters(0), 0);

    // Release the stalled read -> original read finishes with Disc A, then subsequent swap succeeds!
    h.ahci.set_read_hook(None);
    release.wait();
    h.wait_slot_done(0, 0);
    let mut orig_buf = [0u8; 4];
    h.mem.read_bytes(DATA_BASE_P0, &mut orig_buf).unwrap();
    assert_eq!(orig_buf[0], 0x2a, "timed-out swap must leave original disc intact");

    let fd_b2 = OwnedFd::from(File::open(&iso_b).unwrap());
    h.ahci.change_disc_fd(fd_b2, true).expect("swap succeeds once stalled read clears");
    let _ = h.issue_atapi(0, [0u8; 12], 0, false); // consume Unit Attention
    let _ = h.request_sense(0);
    let (is_new, _, n_new, buf_new) = h.issue_atapi(0, r10, 2048, true);
    assert_eq!((is_new & PXIS_TFES, n_new, buf_new[0]), (0, 2048, 0x7b));
}

#[test]
fn ahci_msi_carries_pci_requester_devid() {
    use crate::error::VmmError;
    use crate::layout::{GICM_DOORBELL_IPA, INTID_PCIE_INTA, MSI_INTID_BASE, RAM_BASE};
    use crate::mem::GuestMemory;
    use crate::pci::bus::PciBdf;
    use crate::traits::{IrqChip, MsiMessage};
    use std::sync::{Arc, Mutex};

    struct MsiRecorder(Mutex<Vec<MsiMessage>>);
    impl IrqChip for MsiRecorder {
        fn set_irq_line(&self, _irq: u32, _level: bool) -> Result<(), VmmError> {
            Ok(())
        }
        fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
            self.0.lock().unwrap().push(msg);
            Ok(())
        }
    }

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 64 * 1024).unwrap());
    let rec = Arc::new(MsiRecorder(Mutex::new(Vec::new())));
    let bdf = PciBdf::new(0, 9, 1);
    let ahci =
        AhciPci::new(AhciConfig { bdf, intx_intid: INTID_PCIE_INTA, ports: vec![None] }, mem, rec.clone())
            .unwrap();
    ahci.shared.msi.cap_write(0x04, 4, GICM_DOORBELL_IPA, rec.as_ref());
    ahci.shared.msi.cap_write(0x08, 4, 0, rec.as_ref());
    ahci.shared.msi.cap_write(0x0c, 2, u64::from(MSI_INTID_BASE), rec.as_ref());
    ahci.shared.msi.cap_write(0x02, 2, 1, rec.as_ref());
    assert!(ahci.shared.msi.raise(0, rec.as_ref()));

    let msgs = rec.0.lock().unwrap().clone();
    assert_eq!(msgs, vec![MsiMessage::new(bdf.requester_id(), GICM_DOORBELL_IPA, MSI_INTID_BASE)]);
    assert_ne!(msgs[0].devid, 0);
}

fn packet_cfis() -> [u8; 20] {
    let mut cfis = [0u8; 20];
    cfis[0] = FIS_TYPE_REG_H2D;
    cfis[1] = H2D_FLAG_CMD;
    cfis[2] = ATA_CMD_PACKET;
    cfis[3] = 0x01; // DMA
    cfis
}

fn read10(sectors: u8) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = 0x28;
    cdb[8] = sectors;
    cdb
}

#[test]
fn a_reset_drive_is_quiet_only_after_the_read_it_left_running() {
    let h = AhciHarness::new(&[Some(("disc.iso", 4096, 0x33))]);
    h.ahci.wait_quiet(Duration::ZERO).unwrap();
    h.start_port(0, false);
    let _ = h.issue_atapi(0, [0u8; 12], 0, false); // Clears the unit attention.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let (entered_worker, release_worker) = (Arc::clone(&entered), Arc::clone(&release));
    h.ahci.set_read_hook(Some(Arc::new(move || {
        entered_worker.wait();
        release_worker.wait();
    })));
    let _ = h.submit_cmd_nowait(0, 0, &packet_cfis(), Some(&read10(1)), &[(DATA_BASE_P0, 2048, false)]);
    entered.wait();
    h.ahci.set_read_hook(None);
    h.ahci.reset();
    let early = h.ahci.wait_quiet(Duration::from_millis(20));
    release.wait();
    assert!(early.is_err());
    h.ahci.wait_quiet(Duration::from_secs(5)).unwrap();
}

/// The same for memory the guest has used again since, which it may as soon as the port says it stopped.
#[test]
fn a_read_under_way_never_lands_in_memory_after_the_port_was_stopped() {
    let h = AhciHarness::new(&[Some(("disc.iso", 64 * 2048, 0x33))]);
    let page = crate::layout::host_page_size() as u64;
    let prds: Vec<(u64, usize, bool)> = (0..256).map(|i| (DATA_BASE_P0 + i * page, 256, false)).collect();
    let span = 256 * page as usize;
    let used_again = vec![0x5a; span];
    for round in 0..50 {
        h.start_port(0, false);
        let _ = h.issue_atapi(0, [0u8; 12], 0, false);
        h.mem.write_bytes(DATA_BASE_P0, &[0; 256]).unwrap();
        h.mem.discard_range(DATA_BASE_P0 + page, span - page as usize).unwrap();
        let _ = h.submit_cmd_nowait(0, 0, &packet_cfis(), Some(&read10(32)), &prds);
        let started = Instant::now();
        while h.mem.read_u32_le(DATA_BASE_P0) == Some(0) {
            assert!(started.elapsed() < Duration::from_secs(5), "the read never started");
        }
        h.stop_port(0);
        h.mem.write_bytes(DATA_BASE_P0, &used_again).unwrap();
        h.ahci.wait_quiet(Duration::from_secs(5)).unwrap();
        let mut now = vec![0u8; span];
        h.mem.read_bytes(DATA_BASE_P0, &mut now).unwrap();
        assert!(now == used_again, "the read wrote into memory it had given back, round {round}");
    }
}

/// A chunk goes to up to 256 buffers of the guest's. On pages given back to the host each one
/// faults, so a reset nearly always finds the worker in the middle of them.
#[cfg(target_os = "linux")] // Only a restart in place clears memory.
#[test]
fn a_read_under_way_at_a_reset_never_lands_in_memory_cleared_after_it() {
    let h = AhciHarness::new(&[Some(("disc.iso", 64 * 2048, 0x33))]);
    let page = crate::layout::host_page_size() as u64;
    let prds: Vec<(u64, usize, bool)> = (0..256).map(|i| (DATA_BASE_P0 + i * page, 256, false)).collect();
    let span = 256 * page as usize;
    for round in 0..50 {
        h.start_port(0, false);
        let _ = h.issue_atapi(0, [0u8; 12], 0, false);
        h.mem.write_bytes(DATA_BASE_P0, &[0; 256]).unwrap();
        h.mem.discard_range(DATA_BASE_P0 + page, span - page as usize).unwrap();
        let _ = h.submit_cmd_nowait(0, 0, &packet_cfis(), Some(&read10(32)), &prds);
        let started = Instant::now();
        while h.mem.read_u32_le(DATA_BASE_P0) == Some(0) {
            assert!(started.elapsed() < Duration::from_secs(5), "the read never started");
        }
        h.ahci.reset();
        h.ahci.wait_quiet(Duration::from_secs(5)).unwrap();
        h.mem.zero_all();
        thread::sleep(Duration::from_millis(1));
        let mut now = vec![0u8; span];
        h.mem.read_bytes(DATA_BASE_P0, &mut now).unwrap();
        let late = now.iter().filter(|byte| **byte != 0).count();
        assert_eq!(late, 0, "bytes of the read in cleared memory, round {round}");
    }
}
