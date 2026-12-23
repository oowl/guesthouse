// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! AHCI 1.3.1 (`ich9-ahci`) PCI configuration constants, HBA/port register offsets,
//! FIS definitions, ATA opcodes, and ATAPI IDENTIFY PACKET DEVICE payload builder.

// ---------------------------------------------------------------------------
// PCIe Identity, BAR 5 (ABAR), and Capability Layout
// ---------------------------------------------------------------------------

pub(super) const PCI_VENDOR_INTEL: u16 = 0x8086;
pub(super) const PCI_DEVICE_ICH9_AHCI: u16 = 0x2922;
pub(super) const PCI_REVISION_ICH9: u8 = 0x02;
pub(super) const PCI_CLASS_MASS_STORAGE: u8 = 0x01;
pub(super) const PCI_SUBCLASS_SATA: u8 = 0x06;
pub(super) const PCI_PROGIF_AHCI: u8 = 0x01;
pub(super) const PCI_SUBSYS_VENDOR_QEMU: u16 = 0x1af4;
pub(super) const PCI_SUBSYS_DEVICE_QEMU: u16 = 0x1100;

pub(super) const PCI_STATUS_INTERRUPT: u16 = 1 << 3;
pub(super) const PCI_STATUS_CAP_LIST: u16 = 1 << 4;

pub(super) const PCI_CAP_ID_PM: u8 = 0x01;
pub(super) const PCI_PM_CAP_VER_1_2: u16 = 0x0003;
pub(super) const PCI_PM_CTRL_STATE_MASK: u16 = 0x0003;
pub(super) const PCI_PM_CTRL_NO_SOFT_RESET: u16 = 1 << 3;

pub(super) const CAP_PM_OFF: u16 = 0x40;
pub(super) const CAP_MSI_OFF: u16 = 0x50;

/// Intel ICH9 Address Map register (`0x90`): SMS = `01b` (AHCI mode).
pub(super) const ICH9_MAP_OFF: usize = 0x90;
pub(super) const ICH9_MAP_AHCI: u8 = 0x40;
/// Intel ICH9 Port Control and Status register (`0x92..0x94`).
pub(super) const ICH9_PCS_OFF: usize = 0x92;

pub(super) const AHCI_ABAR_INDEX: u8 = 5;
pub(super) const AHCI_ABAR_SIZE: u64 = 0x1000;
pub(super) const MAX_AHCI_PORTS: usize = 6;

// ---------------------------------------------------------------------------
// Security Caps & Transfer Geometry
// ---------------------------------------------------------------------------

/// Bytes of one entry of a PRDT.
pub(super) const PRDT_ENTRY_BYTES: usize = 16;
/// Entries of a PRDT read from the guest at once.
pub(super) const PRDT_ENTRIES_AT_ONCE: usize = 64;
/// The most a disk's command moves: 65536 sectors of 512 bytes.
pub(super) const MAX_DISK_TRANSFER_BYTES: usize = 32 * 1024 * 1024;
/// Maximum ATAPI data transfer size accepted per command (4 MiB).
pub(crate) const MAX_ATAPI_TRANSFER_BYTES: usize = 4 * 1024 * 1024;
/// Bounded streaming chunk size for ISO reads into guest PRDT memory (64 KiB).
pub(super) const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// CD/DVD-ROM logical sector size in bytes.
pub(super) const CDROM_SECTOR_SIZE: usize = 2048;

// ---------------------------------------------------------------------------
// AHCI 1.3.1 Generic Host Control Registers (BAR 5 + 0x00..0x2C)
// ---------------------------------------------------------------------------

pub(super) const REG_CAP: u64 = 0x00;
pub(super) const REG_GHC: u64 = 0x04;
pub(super) const REG_IS: u64 = 0x08;
pub(super) const REG_PI: u64 = 0x0c;
pub(super) const REG_VS: u64 = 0x10;
pub(super) const REG_CAP2: u64 = 0x24;
pub(super) const REG_BOHC: u64 = 0x28;

pub(super) const PORT_REGS_BASE: u64 = 0x100;
pub(super) const PORT_REGS_STRIDE: u64 = 0x80;

// CAP bits.
pub(super) const CAP_S64A: u32 = 1 << 31;
pub(super) const CAP_ISS_GEN3: u32 = 0x3 << 20;
pub(super) const CAP_SAM: u32 = 1 << 18;
pub(super) const CAP_NCS_32: u32 = 31 << 8;

// GHC bits.
pub(super) const GHC_HR: u32 = 1 << 0;
pub(super) const GHC_IE: u32 = 1 << 1;
pub(super) const GHC_AE: u32 = 1 << 31;

// AHCI 1.3.1 Version register.
pub(super) const AHCI_VERSION_1_3_1: u32 = 0x0001_0301;

// ---------------------------------------------------------------------------
// Per-Port Register Offsets (0x100 + port * 0x80)
// ---------------------------------------------------------------------------

pub(super) const PORT_CLB: u64 = 0x00;
pub(super) const PORT_CLBU: u64 = 0x04;
pub(super) const PORT_FB: u64 = 0x08;
pub(super) const PORT_FBU: u64 = 0x0c;
pub(super) const PORT_IS: u64 = 0x10;
pub(super) const PORT_IE: u64 = 0x14;
pub(super) const PORT_CMD: u64 = 0x18;
pub(super) const PORT_TFD: u64 = 0x20;
pub(super) const PORT_SIG: u64 = 0x24;
pub(super) const PORT_SSTS: u64 = 0x28;
pub(super) const PORT_SCTL: u64 = 0x2c;
pub(super) const PORT_SERR: u64 = 0x30;
pub(super) const PORT_SACT: u64 = 0x34;
pub(super) const PORT_CI: u64 = 0x38;

// PxIS / PxIE bits.
pub(super) const PXIS_DHRS: u32 = 1 << 0;
pub(super) const PXIS_PSS: u32 = 1 << 1;
pub(super) const PXIS_DPS: u32 = 1 << 5;
pub(super) const PXIS_PRCS: u32 = 1 << 22;
pub(super) const PXIS_HBDS: u32 = 1 << 28;
pub(super) const PXIS_HBFS: u32 = 1 << 29;
pub(super) const PXIS_TFES: u32 = 1 << 30;

// PxCMD bits.
pub(super) const PXCMD_ST: u32 = 1 << 0;
pub(super) const PXCMD_SUD: u32 = 1 << 1;
pub(super) const PXCMD_POD: u32 = 1 << 2;
pub(super) const PXCMD_CLO: u32 = 1 << 3;
pub(super) const PXCMD_FRE: u32 = 1 << 4;
pub(super) const PXCMD_CCS_SHIFT: u32 = 8;
pub(super) const PXCMD_CCS_MASK: u32 = 0x1f << PXCMD_CCS_SHIFT;
pub(super) const PXCMD_FR: u32 = 1 << 14;
pub(super) const PXCMD_CR: u32 = 1 << 15;
pub(super) const PXCMD_ATAPI: u32 = 1 << 24;
pub(super) const PXCMD_DLAE: u32 = 1 << 25;
pub(super) const PXCMD_ALPE: u32 = 1 << 26;
pub(super) const PXCMD_ASP: u32 = 1 << 27;
pub(super) const PXCMD_WRITABLE_MASK: u32 =
    PXCMD_ST | PXCMD_SUD | PXCMD_POD | PXCMD_FRE | PXCMD_ATAPI | PXCMD_DLAE | PXCMD_ALPE | PXCMD_ASP;

// Port signature, Task File Data, and SATA SCR values.
pub(super) const PXSIG_ATAPI: u32 = 0xeb14_0101;
pub(super) const PXSIG_ATA: u32 = 0x0000_0101;
pub(super) const PXTFD_READY: u32 = 0x0050;
pub(super) const PXSSTS_PRESENT_GEN3_ACTIVE: u32 = 0x0000_0133;
pub(super) const PXSSTS_OFFLINE: u32 = 0x0000_0004;
pub(super) const PXSCTL_DET_MASK: u32 = 0x0000_000f;
pub(super) const PXSCTL_DET_COMRESET: u32 = 0x1;
pub(super) const PXSCTL_DET_DISABLE: u32 = 0x4;

// ---------------------------------------------------------------------------
// Received FIS Layout, FIS Types, and ATA Registers/Opcodes
// ---------------------------------------------------------------------------

pub(super) const RX_FIS_PIO_SETUP_OFF: u64 = 0x20;
pub(super) const RX_FIS_D2H_REG_OFF: u64 = 0x40;

pub(super) const FIS_TYPE_REG_H2D: u8 = 0x27;
pub(super) const FIS_TYPE_REG_D2H: u8 = 0x34;
pub(super) const FIS_TYPE_PIO_SETUP: u8 = 0x5f;

pub(super) const H2D_FLAG_CMD: u8 = 1 << 7;
pub(super) const ATA_CTL_SRST: u8 = 1 << 2;

pub(super) const ATA_STAT_ERR: u8 = 0x01;
pub(super) const ATA_STAT_DRQ: u8 = 0x08;
pub(super) const ATA_STAT_DSC: u8 = 0x10;
pub(super) const ATA_STAT_DRDY: u8 = 0x40;
pub(super) const ATA_STAT_BSY: u8 = 0x80;

pub(super) const ATA_ERR_ABRT: u8 = 0x04;

pub(super) const ATA_CMD_DEVICE_RESET: u8 = 0x08;
pub(super) const ATA_CMD_PACKET: u8 = 0xa0;
pub(super) const ATA_CMD_IDENTIFY_PACKET: u8 = 0xa1;
pub(super) const ATA_CMD_STANDBY_IMMEDIATE: u8 = 0xe0;
pub(super) const ATA_CMD_IDLE_IMMEDIATE: u8 = 0xe1;
pub(super) const ATA_CMD_CHECK_POWER_MODE: u8 = 0xe5;
pub(super) const ATA_CMD_FLUSH_CACHE: u8 = 0xe7;
pub(super) const ATA_CMD_FLUSH_CACHE_EXT: u8 = 0xea;
pub(super) const ATA_CMD_IDENTIFY: u8 = 0xec;
pub(super) const ATA_CMD_SET_FEATURES: u8 = 0xef;

// ---------------------------------------------------------------------------
// Mutable PCI Configuration State
// ---------------------------------------------------------------------------

pub(super) struct PciConfigRegs {
    pub(super) interrupt_line: u8,
    pub(super) pm_csr: u16,
    pub(super) ich9_pcs_enable: u8,
}

impl PciConfigRegs {
    pub(super) fn new(num_ports: usize) -> Self {
        let port_mask = ((1u16 << num_ports) - 1) as u8;
        Self { interrupt_line: 0, pm_csr: PCI_PM_CTRL_NO_SOFT_RESET, ich9_pcs_enable: port_mask }
    }
}

// ---------------------------------------------------------------------------
// ATAPI IDENTIFY PACKET DEVICE (0xA1) Payload Builder
// ---------------------------------------------------------------------------

/// Format the 20-byte ASCII unit serial string for ATAPI port `port_idx`.
pub(super) fn port_serial_bytes(port_idx: usize) -> [u8; 20] {
    let mut out = [b' '; 20];
    let text = format!("GH-CDROM-{port_idx}");
    let n = text.len().min(out.len());
    out[..n].copy_from_slice(&text.as_bytes()[..n]);
    out
}

/// Write an ATA-swapped ASCII string padded with spaces into `words[start..start + word_count]`.
pub(super) fn put_ata_string(words: &mut [u16; 256], start: usize, word_count: usize, text: &[u8]) {
    for i in 0..word_count {
        let c0 = text.get(i * 2).copied().unwrap_or(b' ');
        let c1 = text.get(i * 2 + 1).copied().unwrap_or(b' ');
        words[start + i] = u16::from_be_bytes([c0, c1]);
    }
}

/// Build the 512-byte little-endian `IDENTIFY PACKET DEVICE` (`0xA1`) response for `port_idx`,
/// including ATA-7 Word 255 integrity signature (`0xA5`) and two's-complement checksum.
pub(super) fn build_identify_packet_data(port_idx: usize) -> [u8; 512] {
    let mut w = [0u16; 256];

    // Word 0: ATAPI (10b), CD/DVD-ROM (0x05), removable media (bit 7), 12-byte CDB (00b).
    w[0] = 0x8580;

    // Words 10..=19: Serial number (20 ASCII chars).
    let serial = port_serial_bytes(port_idx);
    put_ata_string(&mut w, 10, 10, &serial);

    // Words 23..=26: Firmware revision (8 ASCII chars).
    put_ata_string(&mut w, 23, 4, b"1.0");

    // Words 27..=46: Model number (40 ASCII chars).
    put_ata_string(&mut w, 27, 20, b"Guesthouse ATAPI CD-ROM");

    // Word 49: DMA supported (bit 8) + LBA supported (bit 9) + IORDY (bit 11).
    w[49] = 0x0b00;
    // Word 53: Words 64..=70 valid (bit 1) and Word 88 valid (bit 2).
    w[53] = 0x0006;
    // Word 63: Multiword DMA modes 0..=2 supported, mode 2 active.
    w[63] = 0x0407;
    // Word 64: PIO modes 3 and 4 supported.
    w[64] = 0x0003;
    // Words 65..=68: Minimum MWDMA/PIO cycle times (120 ns).
    w[65] = 120;
    w[66] = 120;
    w[67] = 120;
    w[68] = 120;
    // Word 76: SATA Gen1 (bit 1), Gen2 (bit 2), Gen3 (bit 3).
    w[76] = 0x000e;
    // Word 80: ATA/ATAPI-4..=7 supported.
    w[80] = 0x00f0;
    // Word 81: Minor version (ATA/ATAPI-7).
    w[81] = 0x0021;
    // Word 82: Removable Media (bit 2), PACKET (bit 4), DEVICE RESET (bit 9), NOP (bit 14).
    w[82] = 0x4214;
    // Word 83: Validity bit (bit 14) + FLUSH CACHE supported (bit 12).
    w[83] = 0x5000;
    // Word 84: Validity bit (bit 14).
    w[84] = 0x4000;
    // Word 85: Enabled command sets matching Word 82.
    w[85] = 0x4214;
    // Word 86: FLUSH CACHE enabled (bit 12).
    w[86] = 0x1000;
    // Word 87: Validity bit (bit 14).
    w[87] = 0x4000;
    // Word 88: UDMA modes 0..=5 supported (0x003f), mode 5 active (bit 13).
    w[88] = 0x203f;
    // Word 93: Hardware reset result (bit 14 validity, bit 13 CBLID, bit 0).
    w[93] = 0x6001;
    // Word 222: Transport major version (Serial = 0x1000, SATA 1.0a..=3.0).
    w[222] = 0x101f;

    identify_page(&w)
}

/// The words of an IDENTIFY answer as the guest reads them, with their checksum in place of the last.
pub(super) fn identify_page(w: &[u16; 256]) -> [u8; 512] {
    let mut out = [0u8; 512];
    for (idx, word) in w.iter().enumerate() {
        out[idx * 2..idx * 2 + 2].copy_from_slice(&word.to_le_bytes());
    }

    // Word 255: Integrity signature (0xA5 in low byte) + two's-complement checksum in high byte.
    out[510] = 0xa5;
    let sum = out[..511].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    out[511] = 0u8.wrapping_sub(sum);
    out
}

/// Build a 20-byte Device-to-Host Register FIS (`0x34`).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_d2h_fis(
    interrupt: bool,
    status: u8,
    error: u8,
    lba0: u8,
    lba1: u8,
    lba2: u8,
    device: u8,
    count_lo: u8,
) -> [u8; 20] {
    let mut fis = [0u8; 20];
    fis[0] = FIS_TYPE_REG_D2H;
    fis[1] = if interrupt { 0x40 } else { 0x00 };
    fis[2] = status;
    fis[3] = error;
    fis[4] = lba0;
    fis[5] = lba1;
    fis[6] = lba2;
    fis[7] = device;
    fis[12] = count_lo;
    fis
}

/// Build a 20-byte PIO Setup FIS (`0x5F`) for device-to-host data transfers.
pub(super) fn build_pio_setup_fis(
    interrupt: bool,
    status: u8,
    error: u8,
    e_status: u8,
    transfer_count: u16,
    count_lo: u8,
) -> [u8; 20] {
    let mut fis = [0u8; 20];
    fis[0] = FIS_TYPE_PIO_SETUP;
    // Bit 5 = Direction (1 = D2H), Bit 6 = Interrupt.
    fis[1] = 0x20 | if interrupt { 0x40 } else { 0x00 };
    fis[2] = status;
    fis[3] = error;
    fis[5] = (transfer_count & 0xff) as u8;
    fis[6] = (transfer_count >> 8) as u8;
    fis[12] = count_lo;
    fis[15] = e_status;
    fis[16..18].copy_from_slice(&transfer_count.to_le_bytes());
    fis
}
