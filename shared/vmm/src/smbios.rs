// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Self-contained SMBIOS 3.0 (64-bit) table generator for `guesthouse-vmm`.
//!
//! Produces a 24-byte `_SM3_` anchor (`etc/smbios/smbios-anchor`) and a concatenated
//! sequence of DMTF DSP0134 3.0+ structures (`etc/smbios/smbios-tables`) consumed by
//! EDK2 `ArmVirtQemu` (`SmbiosPlatformDxe`), Linux `dmidecode` / `cloud-init`, and
//! Windows 11 ARM64 system firmware inventory.

use crate::devices::FwCfg;
use crate::layout::RAM_BASE;

/// `fw_cfg` path carrying the 24-byte SMBIOS 3.0 `_SM3_` entry point structure.
pub const FW_CFG_SMBIOS_ANCHOR: &str = "etc/smbios/smbios-anchor";
/// `fw_cfg` path carrying the concatenated SMBIOS structure tables.
pub const FW_CFG_SMBIOS_TABLES: &str = "etc/smbios/smbios-tables";

/// Fixed length in bytes of the SMBIOS 3.0 (64-bit) Entry Point Structure.
pub const SMBIOS3_ANCHOR_LEN: usize = 24;

/// Deterministic non-zero RFC 4122 version-4 UUID used by [`SmbiosConfig::default`].
pub const DEFAULT_SMBIOS_UUID: [u8; 16] = [
    0x67, 0x75, 0x65, 0x73, // time_low
    0x74, 0x68, // time_mid
    0x4f, 0x75, // time_hi_and_version (version 4)
    0x93, 0x65, // clock_seq (RFC 4122 variant 10xx)
    0x00, 0x00, 0x00, 0x00, 0x00, 0x01, // node
];

// Deterministic structure handles matching QEMU's layout conventions.
const HANDLE_TYPE_0: u16 = 0x0000;
const HANDLE_TYPE_1: u16 = 0x0100;
const HANDLE_TYPE_2: u16 = 0x0200;
const HANDLE_TYPE_3: u16 = 0x0300;
const HANDLE_TYPE_4: u16 = 0x0400;
const HANDLE_TYPE_11: u16 = 0x0E00;
const HANDLE_TYPE_16: u16 = 0x1000;
const HANDLE_TYPE_17: u16 = 0x1100;
const HANDLE_TYPE_19: u16 = 0x1300;
const HANDLE_TYPE_32: u16 = 0x2000;
const HANDLE_TYPE_127: u16 = 0x7F00;

/// Type 16 threshold (2 TiB in KiB) above which `extended_maximum_capacity` is used.
const MAX_T16_STD_KB: u64 = 0x8000_0000;
/// Type 17 threshold (32 GiB - 1 MiB, in MiB) above which `extended_size` is used.
const MAX_T17_STD_MB: u64 = 0x7FFF;
/// Maximum value representable in Type 17 `extended_size` (bit 31 is reserved and zero).
const MAX_T17_EXT_MB: u64 = 0x7FFF_FFFF;

/// Nominal CPU frequency in MHz reported in Type 4 (non-zero for Windows SVVP / Task Manager).
const DEFAULT_CPU_SPEED_MHZ: u16 = 3200;
/// Nominal memory speed in MT/s reported in Type 17.
const DEFAULT_MEM_SPEED_MTS: u16 = 6400;

/// Configuration parameters for SMBIOS 3.0 table generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmbiosConfig {
    /// Number of virtual CPUs exposed in Type 4 (clamped to at least 1).
    pub num_cpus: u32,
    /// Guest physical RAM size in MiB starting at [`RAM_BASE`].
    pub memory_mb: u64,
    /// System/baseboard/enclosure manufacturer string.
    pub manufacturer: String,
    /// System product name string (Type 1).
    pub product: String,
    /// System/baseboard/enclosure version string.
    pub version: String,
    /// System/baseboard/enclosure serial number string.
    pub serial: String,
    /// System UUID in RFC 4122 big-endian byte order (encoded to SMBIOS 2.6+ wire order in Type 1).
    pub uuid: [u8; 16],
    /// Optional OEM strings emitted in Type 11 when non-empty (e.g. `ds=nocloud;...`).
    pub oem_strings: Vec<String>,
}

impl Default for SmbiosConfig {
    fn default() -> Self {
        Self {
            num_cpus: 4,
            memory_mb: 2048,
            manufacturer: "Guesthouse".to_string(),
            product: "Guesthouse ARM64".to_string(),
            version: "1.0".to_string(),
            serial: "GH-0001".to_string(),
            uuid: DEFAULT_SMBIOS_UUID,
            oem_strings: Vec::new(),
        }
    }
}

/// Generated SMBIOS 3.0 `fw_cfg` blobs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmbiosBlobs {
    /// 24-byte SMBIOS 3.0 `_SM3_` entry point installed at `"etc/smbios/smbios-anchor"`.
    pub anchor: Vec<u8>,
    /// Concatenated SMBIOS structures installed at `"etc/smbios/smbios-tables"`.
    pub tables: Vec<u8>,
}

/// Helper for encoding a single SMBIOS structure (formatted area + double-NUL string-set).
struct TableBuilder {
    formatted: Vec<u8>,
    strings: Vec<Vec<u8>>,
}

impl TableBuilder {
    fn new(table_type: u8, handle: u16) -> Self {
        let mut formatted = Vec::with_capacity(64);
        formatted.push(table_type);
        formatted.push(0); // length patched in finish()
        formatted.extend_from_slice(&handle.to_le_bytes());
        Self { formatted, strings: Vec::new() }
    }

    fn push_u8(&mut self, v: u8) {
        self.formatted.push(v);
    }

    fn push_u16(&mut self, v: u16) {
        self.formatted.extend_from_slice(&v.to_le_bytes());
    }

    fn push_u32(&mut self, v: u32) {
        self.formatted.extend_from_slice(&v.to_le_bytes());
    }

    fn push_u64(&mut self, v: u64) {
        self.formatted.extend_from_slice(&v.to_le_bytes());
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        self.formatted.extend_from_slice(bytes);
    }

    /// Add a string to the unformatted string-set, stripping interior NULs.
    /// Returns its 1-based SMBIOS string index, or `0` if empty (or table already has 255 strings).
    fn add_str(&mut self, s: &str) -> u8 {
        if self.strings.len() >= usize::from(u8::MAX) {
            return 0;
        }
        let clean: Vec<u8> = s.bytes().filter(|&b| b != 0).collect();
        if clean.is_empty() {
            return 0;
        }
        self.strings.push(clean);
        self.strings.len() as u8
    }

    /// Append a 1-byte string index referencing `s` (or `0` if empty).
    fn push_str(&mut self, s: &str) {
        let idx = self.add_str(s);
        self.push_u8(idx);
    }

    /// Finalize the header length byte and append formatted bytes + double-NUL terminated strings.
    fn finish(mut self, out: &mut Vec<u8>) {
        debug_assert!(self.formatted.len() <= usize::from(u8::MAX));
        self.formatted[1] = self.formatted.len() as u8;
        out.extend_from_slice(&self.formatted);
        if self.strings.is_empty() {
            out.extend_from_slice(&[0, 0]);
        } else {
            for s in &self.strings {
                out.extend_from_slice(s);
                out.push(0);
            }
            out.push(0);
        }
    }
}

/// Convert an RFC 4122 big-endian UUID into SMBIOS 2.6+ mixed-endian wire format:
/// `time_low` (4 B), `time_mid` (2 B), and `time_hi_and_version` (2 B) are byte-swapped
/// to little-endian while the trailing 8 bytes remain in big-endian order.
fn encode_smbios_uuid(rfc4122: &[u8; 16]) -> [u8; 16] {
    [
        rfc4122[3],
        rfc4122[2],
        rfc4122[1],
        rfc4122[0],
        rfc4122[5],
        rfc4122[4],
        rfc4122[7],
        rfc4122[6],
        rfc4122[8],
        rfc4122[9],
        rfc4122[10],
        rfc4122[11],
        rfc4122[12],
        rfc4122[13],
        rfc4122[14],
        rfc4122[15],
    ]
}

fn emit_type0_bios(out: &mut Vec<u8>) {
    let mut t = TableBuilder::new(0, HANDLE_TYPE_0);
    t.push_str("Guesthouse"); // Vendor
    t.push_str("EDK2-AAVMF"); // BIOS Version
    t.push_u16(0x0000); // BIOS Starting Address Segment (0 for non-PC / UEFI)
    t.push_str("12/19/2026"); // BIOS Release Date (mm/dd/yyyy)
    t.push_u8(0x00); // BIOS ROM Size
    t.push_u64(0x08); // BIOS Characteristics: Not supported (bit 3)
    t.push_u8(0x00); // BIOS Characteristics Extension Byte 1
    // Extension Byte 2: bit 2 = Targeted Content Distribution, bit 3 = UEFI, bit 4 = Virtual Machine
    t.push_u8(0x04 | 0x08 | 0x10);
    t.push_u8(1); // System BIOS Major Release
    t.push_u8(0); // System BIOS Minor Release
    t.push_u8(0xFF); // Embedded Controller Firmware Major Release (none)
    t.push_u8(0xFF); // Embedded Controller Firmware Minor Release (none)
    t.finish(out);
}

fn emit_type1_system(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    let mut t = TableBuilder::new(1, HANDLE_TYPE_1);
    t.push_str(&cfg.manufacturer);
    t.push_str(&cfg.product);
    t.push_str(&cfg.version);
    t.push_str(&cfg.serial);
    t.push_bytes(&encode_smbios_uuid(&cfg.uuid));
    t.push_u8(0x06); // Wake-up Type: Power Switch
    t.push_str("guesthouse-vmm"); // SKU Number
    t.push_str("Apple Silicon VM"); // Family
    t.finish(out);
}

fn emit_type2_baseboard(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    let mut t = TableBuilder::new(2, HANDLE_TYPE_2);
    t.push_str(&cfg.manufacturer);
    t.push_str("Guesthouse Virt Board"); // Product
    t.push_str(&cfg.version);
    t.push_str(&cfg.serial);
    t.push_u8(0); // Asset Tag (not specified)
    t.push_u8(0x01); // Feature Flags: Hosting Board (motherboard)
    t.push_u8(0); // Location in Chassis (not specified)
    t.push_u16(HANDLE_TYPE_3); // Chassis Handle -> Type 3
    t.push_u8(0x0A); // Board Type: Motherboard
    t.push_u8(0); // Contained Object Handles count
    t.finish(out);
}

fn emit_type3_enclosure(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    let mut t = TableBuilder::new(3, HANDLE_TYPE_3);
    t.push_str(&cfg.manufacturer);
    t.push_u8(0x01); // Type: Other
    t.push_str(&cfg.version);
    t.push_str(&cfg.serial);
    t.push_u8(0); // Asset Tag Number
    t.push_u8(0x03); // Boot-up State: Safe
    t.push_u8(0x03); // Power Supply State: Safe
    t.push_u8(0x03); // Thermal State: Safe
    t.push_u8(0x02); // Security Status: Unknown
    t.push_u32(0); // OEM-defined
    t.push_u8(0); // Height (unspecified)
    t.push_u8(0); // Number of Power Cords (unspecified)
    t.push_u8(0); // Contained Element Count
    t.push_u8(0); // Contained Element Record Length
    t.push_u8(0); // SKU Number
    t.finish(out);
}

fn emit_type4_processor(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    let cpus = cfg.num_cpus.max(1);
    let count_u8 = if cpus > u32::from(u8::MAX) { u8::MAX } else { cpus as u8 };
    let count_u16 = cpus.min(u32::from(u16::MAX)) as u16;

    let mut t = TableBuilder::new(4, HANDLE_TYPE_4);
    t.push_str("CPU0"); // Socket Designation
    t.push_u8(0x03); // Processor Type: Central Processor
    t.push_u8(0xFE); // Processor Family: indicator to use Processor Family 2
    t.push_str("Apple"); // Processor Manufacturer
    t.push_u64(0); // Processor ID
    t.push_str("Apple Silicon ARM64"); // Processor Version
    t.push_u8(0x00); // Voltage
    t.push_u16(0); // External Clock (Unknown)
    t.push_u16(DEFAULT_CPU_SPEED_MHZ); // Max Speed (MHz)
    t.push_u16(DEFAULT_CPU_SPEED_MHZ); // Current Speed (MHz)
    t.push_u8(0x41); // Status: Socket Populated (0x40) | CPU Enabled (0x01)
    t.push_u8(0x06); // Processor Upgrade: None
    t.push_u16(0xFFFF); // L1 Cache Handle: Not Provided
    t.push_u16(0xFFFF); // L2 Cache Handle: Not Provided
    t.push_u16(0xFFFF); // L3 Cache Handle: Not Provided
    t.push_u8(0); // Serial Number
    t.push_u8(0); // Asset Tag
    t.push_u8(0); // Part Number
    t.push_u8(count_u8); // Core Count
    t.push_u8(count_u8); // Core Enabled
    t.push_u8(count_u8); // Thread Count
    t.push_u16(0x00FC); // Processor Characteristics (64-bit, multi-core, NX, virt, power)
    t.push_u16(0x0101); // Processor Family 2: ARMv8
    t.push_u16(count_u16); // Core Count 2 (SMBIOS 3.0)
    t.push_u16(count_u16); // Core Enabled 2 (SMBIOS 3.0)
    t.push_u16(count_u16); // Thread Count 2 (SMBIOS 3.0)
    t.finish(out);
}

fn emit_type11_oem_strings(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    if cfg.oem_strings.is_empty() {
        return;
    }
    let mut t = TableBuilder::new(11, HANDLE_TYPE_11);
    t.push_u8(0); // count placeholder patched after adding non-empty strings
    let mut count = 0u8;
    for s in &cfg.oem_strings {
        if count == u8::MAX {
            break;
        }
        if t.add_str(s) != 0 {
            count += 1;
        }
    }
    if count == 0 {
        return;
    }
    t.formatted[4] = count;
    t.finish(out);
}

fn emit_type16_phys_mem_array(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    let (max_cap, ext_max_cap) = match cfg.memory_mb.checked_mul(1024) {
        Some(size_kb) if size_kb < MAX_T16_STD_KB => (size_kb as u32, 0u64),
        _ => (MAX_T16_STD_KB as u32, cfg.memory_mb.saturating_mul(1024 * 1024)),
    };

    let mut t = TableBuilder::new(16, HANDLE_TYPE_16);
    t.push_u8(0x01); // Location: Other
    t.push_u8(0x03); // Use: System Memory
    t.push_u8(0x06); // Memory Error Correction: Multi-bit ECC
    t.push_u32(max_cap); // Maximum Capacity (KiB, or 0x8000_0000 for extended)
    t.push_u16(0xFFFE); // Memory Error Information Handle: Not Provided
    t.push_u16(1); // Number of Memory Devices
    t.push_u64(ext_max_cap); // Extended Maximum Capacity (bytes)
    t.finish(out);
}

fn emit_type17_memory_device(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    let (size_mb, ext_size_mb) = if cfg.memory_mb < MAX_T17_STD_MB {
        (cfg.memory_mb as u16, 0u32)
    } else {
        (MAX_T17_STD_MB as u16, cfg.memory_mb.min(MAX_T17_EXT_MB) as u32)
    };

    let mut t = TableBuilder::new(17, HANDLE_TYPE_17);
    t.push_u16(HANDLE_TYPE_16); // Physical Memory Array Handle -> Type 16
    t.push_u16(0xFFFE); // Memory Error Information Handle: Not Provided
    t.push_u16(64); // Total Width (bits)
    t.push_u16(64); // Data Width (bits)
    t.push_u16(size_mb); // Size (MiB, or 0x7FFF for extended)
    t.push_u8(0x09); // Form Factor: DIMM
    t.push_u8(0x00); // Device Set: Not in a set
    t.push_str("DIMM 0"); // Device Locator
    t.push_u8(0); // Bank Locator (not specified)
    t.push_u8(0x1A); // Memory Type: DDR4
    t.push_u16(0x0080); // Type Detail: Synchronous
    t.push_u16(DEFAULT_MEM_SPEED_MTS); // Speed (MT/s)
    t.push_str(&cfg.manufacturer); // Manufacturer
    t.push_u8(0); // Serial Number
    t.push_u8(0); // Asset Tag
    t.push_u8(0); // Part Number
    t.push_u8(0x00); // Attributes (Unknown rank)
    t.push_u32(ext_size_mb); // Extended Size (MiB)
    t.push_u16(DEFAULT_MEM_SPEED_MTS); // Configured Memory Clock Speed (MT/s)
    t.push_u16(0); // Minimum Voltage (Unknown)
    t.push_u16(0); // Maximum Voltage (Unknown)
    t.push_u16(0); // Configured Voltage (Unknown)
    t.finish(out);
}

fn emit_type19_mem_array_mapped_addr(cfg: &SmbiosConfig, out: &mut Vec<u8>) {
    let start = RAM_BASE;
    let size_bytes = cfg.memory_mb.saturating_mul(1024 * 1024);
    let end = if size_bytes > 0 { start.saturating_add(size_bytes - 1) } else { start };
    let start_kb = start / 1024;
    let end_kb = end / 1024;

    let (std_start, std_end, ext_start, ext_end) =
        if start_kb < u64::from(u32::MAX) && end_kb < u64::from(u32::MAX) {
            (start_kb as u32, end_kb as u32, 0u64, 0u64)
        } else {
            (u32::MAX, u32::MAX, start, end)
        };

    let mut t = TableBuilder::new(19, HANDLE_TYPE_19);
    t.push_u32(std_start);
    t.push_u32(std_end);
    t.push_u16(HANDLE_TYPE_16); // Memory Array Handle -> Type 16
    t.push_u8(1); // Partition Width
    t.push_u64(ext_start);
    t.push_u64(ext_end);
    t.finish(out);
}

fn emit_type32_boot_info(out: &mut Vec<u8>) {
    let mut t = TableBuilder::new(32, HANDLE_TYPE_32);
    t.push_bytes(&[0u8; 6]); // Reserved
    t.push_u8(0x00); // Boot Status: No errors detected
    t.finish(out);
}

fn emit_type127_end_of_table(out: &mut Vec<u8>) {
    let t = TableBuilder::new(127, HANDLE_TYPE_127);
    t.finish(out);
}

fn build_smbios3_anchor(tables_len: usize) -> Vec<u8> {
    let mut anchor = Vec::with_capacity(SMBIOS3_ANCHOR_LEN);
    anchor.extend_from_slice(b"_SM3_"); // 0x00..0x05: Anchor String
    anchor.push(0); // 0x05: Checksum placeholder
    anchor.push(SMBIOS3_ANCHOR_LEN as u8); // 0x06: Entry Point Length (24)
    anchor.push(3); // 0x07: SMBIOS Major Version
    anchor.push(0); // 0x08: SMBIOS Minor Version
    anchor.push(0); // 0x09: SMBIOS Docrev
    anchor.push(0x01); // 0x0A: Entry Point Revision (SMBIOS 3.0)
    anchor.push(0x00); // 0x0B: Reserved
    anchor.extend_from_slice(&(tables_len as u32).to_le_bytes()); // 0x0C..0x10: Structure Table Max Size
    anchor.extend_from_slice(&0u64.to_le_bytes()); // 0x10..0x18: Structure Table Address (patched by EDK2)

    debug_assert_eq!(anchor.len(), SMBIOS3_ANCHOR_LEN);
    let sum = anchor.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    anchor[5] = 0u8.wrapping_sub(sum);
    anchor
}

/// Build the SMBIOS 3.0 `_SM3_` anchor and concatenated structure table blob for `cfg`.
pub fn build_smbios3(cfg: &SmbiosConfig) -> SmbiosBlobs {
    let mut tables = Vec::with_capacity(512);
    emit_type0_bios(&mut tables);
    emit_type1_system(cfg, &mut tables);
    emit_type2_baseboard(cfg, &mut tables);
    emit_type3_enclosure(cfg, &mut tables);
    emit_type4_processor(cfg, &mut tables);
    emit_type11_oem_strings(cfg, &mut tables);
    emit_type16_phys_mem_array(cfg, &mut tables);
    emit_type17_memory_device(cfg, &mut tables);
    emit_type19_mem_array_mapped_addr(cfg, &mut tables);
    emit_type32_boot_info(&mut tables);
    emit_type127_end_of_table(&mut tables);

    let anchor = build_smbios3_anchor(tables.len());
    SmbiosBlobs { anchor, tables }
}

/// Install SMBIOS 3.0 anchor and tables into QEMU-compatible `fw_cfg` for EDK2 `SmbiosPlatformDxe`.
pub fn install_fw_cfg(fw_cfg: &FwCfg, blobs: &SmbiosBlobs) {
    fw_cfg.add_file(FW_CFG_SMBIOS_TABLES, blobs.tables.clone());
    fw_cfg.add_file(FW_CFG_SMBIOS_ANCHOR, blobs.anchor.clone());
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use super::*;
    use crate::devices::fw_cfg::FW_CFG_FILE_DIR;
    use crate::layout::host_page_size;
    use crate::mem::GuestMemory;
    use crate::traits::MmioDevice;

    #[derive(Debug)]
    struct ParsedTable<'a> {
        table_type: u8,
        handle: u16,
        formatted: &'a [u8],
        strings: Vec<&'a str>,
    }

    impl<'a> ParsedTable<'a> {
        fn get_str(&self, index: u8) -> Option<&'a str> {
            if index == 0 {
                return None;
            }
            self.strings.get(usize::from(index - 1)).copied()
        }
    }

    /// Strict DMTF DSP0134 walker verifying double-NUL string-set termination for every table.
    fn walk_smbios_tables(blob: &[u8]) -> Vec<ParsedTable<'_>> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < blob.len() {
            assert!(pos + 4 <= blob.len(), "truncated SMBIOS header at offset {pos}");
            let table_type = blob[pos];
            let length = usize::from(blob[pos + 1]);
            assert!(length >= 4, "invalid formatted length {length} for type {table_type}");
            assert!(
                pos + length + 2 <= blob.len(),
                "truncated formatted area/terminator for type {table_type}"
            );
            let handle = u16::from_le_bytes([blob[pos + 2], blob[pos + 3]]);
            let formatted = &blob[pos..pos + length];

            let mut cur = pos + length;
            let mut strings = Vec::new();
            if blob[cur] == 0 && blob[cur + 1] == 0 {
                cur += 2;
            } else {
                loop {
                    let nul = blob[cur..].iter().position(|&b| b == 0).expect("unterminated SMBIOS string");
                    assert!(nul > 0, "unexpected empty string in SMBIOS string-set");
                    let s = std::str::from_utf8(&blob[cur..cur + nul]).expect("valid UTF-8 SMBIOS string");
                    strings.push(s);
                    cur += nul + 1;
                    assert!(cur < blob.len(), "missing double-NUL terminator");
                    if blob[cur] == 0 {
                        cur += 1;
                        break;
                    }
                }
            }

            out.push(ParsedTable { table_type, handle, formatted, strings });
            pos = cur;
            if table_type == 127 {
                break;
            }
        }
        assert_eq!(pos, blob.len(), "trailing bytes after Type 127 End-of-Table");
        out
    }

    fn read_u16(buf: &[u8], off: usize) -> u16 {
        u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())
    }

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    fn read_u64(buf: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
    }

    #[test]
    fn default_config_and_anchor_are_valid_smbios3() {
        let cfg = SmbiosConfig::default();
        assert_eq!(cfg.manufacturer, "Guesthouse");
        assert_eq!(cfg.product, "Guesthouse ARM64");
        assert_eq!(cfg.version, "1.0");
        assert_eq!(cfg.serial, "GH-0001");
        assert!(cfg.oem_strings.is_empty());
        // RFC 4122 version 4, variant 10xx, non-zero.
        assert_ne!(cfg.uuid, [0u8; 16]);
        assert_eq!(cfg.uuid[6] & 0xF0, 0x40);
        assert_eq!(cfg.uuid[8] & 0xC0, 0x80);

        let blobs = build_smbios3(&cfg);
        assert_eq!(blobs.anchor.len(), 24);
        assert_eq!(&blobs.anchor[0..5], b"_SM3_");
        let sum = blobs.anchor.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(sum, 0, "SMBIOS 3.0 anchor checksum must sum to 0");
        assert_eq!(blobs.anchor[6], 24);
        assert_eq!(blobs.anchor[7], 3);
        assert_eq!(blobs.anchor[8], 0);
        assert_eq!(blobs.anchor[9], 0);
        assert_eq!(blobs.anchor[10], 0x01);
        assert_eq!(blobs.anchor[11], 0x00);
        assert_eq!(read_u32(&blobs.anchor, 12), blobs.tables.len() as u32);
        assert_eq!(read_u64(&blobs.anchor, 16), 0);
    }

    #[test]
    fn all_structures_walk_cleanly_and_encode_required_fields() {
        let cfg = SmbiosConfig {
            num_cpus: 8,
            memory_mb: 4096,
            uuid: [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x46, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
                0xFF,
            ],
            ..SmbiosConfig::default()
        };
        let blobs = build_smbios3(&cfg);
        let tables = walk_smbios_tables(&blobs.tables);

        // Without oem_strings, Type 11 is omitted.
        let types: Vec<u8> = tables.iter().map(|t| t.table_type).collect();
        assert_eq!(types, vec![0, 1, 2, 3, 4, 16, 17, 19, 32, 127]);

        // All handles must be unique.
        let handles: HashSet<u16> = tables.iter().map(|t| t.handle).collect();
        assert_eq!(handles.len(), tables.len());

        // Type 0: BIOS Information.
        let t0 = &tables[0];
        assert_eq!(t0.formatted.len(), 24);
        assert_eq!(t0.get_str(t0.formatted[4]), Some("Guesthouse"));
        assert_eq!(t0.get_str(t0.formatted[5]), Some("EDK2-AAVMF"));
        assert_eq!(t0.get_str(t0.formatted[8]), Some("12/19/2026"));
        assert_ne!(t0.formatted[19] & (1 << 3), 0, "UEFI bit must be set");
        assert_ne!(t0.formatted[19] & (1 << 4), 0, "VM bit must be set");

        // Type 1: System Information (including SMBIOS 2.6+ mixed-endian UUID).
        let t1 = &tables[1];
        assert_eq!(t1.formatted.len(), 27);
        assert_eq!(t1.get_str(t1.formatted[4]), Some("Guesthouse"));
        assert_eq!(t1.get_str(t1.formatted[5]), Some("Guesthouse ARM64"));
        assert_eq!(t1.get_str(t1.formatted[6]), Some("1.0"));
        assert_eq!(t1.get_str(t1.formatted[7]), Some("GH-0001"));
        assert_eq!(
            &t1.formatted[8..24],
            &[0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x46, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
        );
        assert_eq!(t1.formatted[24], 0x06);
        assert_eq!(t1.get_str(t1.formatted[25]), Some("guesthouse-vmm"));
        assert_eq!(t1.get_str(t1.formatted[26]), Some("Apple Silicon VM"));

        // Type 2: Baseboard Information references Type 3 chassis handle.
        let t2 = &tables[2];
        let t3 = &tables[3];
        assert_eq!(t2.formatted.len(), 15);
        assert_eq!(t2.get_str(t2.formatted[5]), Some("Guesthouse Virt Board"));
        assert_eq!(read_u16(t2.formatted, 11), t3.handle);
        assert_eq!(t2.formatted[13], 0x0A);

        // Type 3: System Enclosure.
        assert_eq!(t3.formatted.len(), 22);
        assert_eq!(t3.get_str(t3.formatted[4]), Some("Guesthouse"));
        assert_eq!(t3.formatted[5], 0x01);

        // Type 4: Processor Information (ARMv8 Family2 = 0x0101, 8 cores/threads).
        let t4 = &tables[4];
        assert_eq!(t4.formatted.len(), 48);
        assert_eq!(t4.get_str(t4.formatted[4]), Some("CPU0"));
        assert_eq!(t4.formatted[5], 0x03);
        assert_eq!(t4.formatted[6], 0xFE);
        assert_eq!(t4.get_str(t4.formatted[7]), Some("Apple"));
        assert_eq!(t4.get_str(t4.formatted[16]), Some("Apple Silicon ARM64"));
        assert_eq!(t4.formatted[24], 0x41);
        assert_eq!(t4.formatted[25], 0x06);
        assert_eq!(t4.formatted[35], 8);
        assert_eq!(t4.formatted[36], 8);
        assert_eq!(t4.formatted[37], 8);
        assert_eq!(read_u16(t4.formatted, 38), 0x00FC);
        assert_eq!(read_u16(t4.formatted, 40), 0x0101);
        assert_eq!(read_u16(t4.formatted, 42), 8);
        assert_eq!(read_u16(t4.formatted, 44), 8);
        assert_eq!(read_u16(t4.formatted, 46), 8);

        // Type 16: Physical Memory Array (4 GiB = 4_194_304 KiB).
        let t16 = &tables[5];
        assert_eq!(t16.formatted.len(), 23);
        assert_eq!(t16.formatted[4], 0x01);
        assert_eq!(t16.formatted[5], 0x03);
        assert_eq!(read_u32(t16.formatted, 7), 4096 * 1024);
        assert_eq!(read_u16(t16.formatted, 13), 1);
        assert_eq!(read_u64(t16.formatted, 15), 0);

        // Type 17: Memory Device (4096 MiB fits in standard 16-bit field).
        let t17 = &tables[6];
        assert_eq!(t17.formatted.len(), 40);
        assert_eq!(read_u16(t17.formatted, 4), t16.handle);
        assert_eq!(read_u16(t17.formatted, 8), 64);
        assert_eq!(read_u16(t17.formatted, 10), 64);
        assert_eq!(read_u16(t17.formatted, 12), 4096);
        assert_eq!(t17.formatted[14], 0x09);
        assert_eq!(t17.get_str(t17.formatted[16]), Some("DIMM 0"));
        assert_eq!(t17.formatted[18], 0x1A);
        assert_eq!(read_u16(t17.formatted, 21), 6400);
        assert_eq!(read_u32(t17.formatted, 28), 0);

        // Type 19: Memory Array Mapped Address [RAM_BASE .. RAM_BASE + 4 GiB - 1].
        let t19 = &tables[7];
        assert_eq!(t19.formatted.len(), 31);
        let expected_start_kb = (RAM_BASE / 1024) as u32;
        let expected_end_kb = ((RAM_BASE + 4096 * 1024 * 1024 - 1) / 1024) as u32;
        assert_eq!(read_u32(t19.formatted, 4), expected_start_kb);
        assert_eq!(read_u32(t19.formatted, 8), expected_end_kb);
        assert_eq!(read_u16(t19.formatted, 12), t16.handle);
        assert_eq!(t19.formatted[14], 1);
        assert_eq!(read_u64(t19.formatted, 15), 0);
        assert_eq!(read_u64(t19.formatted, 23), 0);

        // Type 32: System Boot Information.
        let t32 = &tables[8];
        assert_eq!(t32.formatted.len(), 11);
        assert_eq!(&t32.formatted[4..10], &[0u8; 6]);
        assert_eq!(t32.formatted[10], 0);

        // Type 127: End-of-Table.
        let t127 = &tables[9];
        assert_eq!(t127.formatted.len(), 4);
        assert!(t127.strings.is_empty());
    }

    #[test]
    fn oem_strings_emit_type11_when_configured() {
        let cfg = SmbiosConfig {
            oem_strings: vec!["ds=nocloud;i=gh-01".to_string(), "guesthouse.mode=win11".to_string()],
            ..SmbiosConfig::default()
        };
        let blobs = build_smbios3(&cfg);
        let tables = walk_smbios_tables(&blobs.tables);
        let t11 = tables.iter().find(|t| t.table_type == 11).expect("Type 11 present");
        assert_eq!(t11.formatted.len(), 5);
        assert_eq!(t11.formatted[4], 2);
        assert_eq!(t11.strings, vec!["ds=nocloud;i=gh-01", "guesthouse.mode=win11"]);
    }

    #[test]
    fn large_ram_uses_extended_fields_in_type16_type17_and_type19() {
        // 64 GiB triggers Type 17 extended_size (>= 32767 MiB) while staying in Type 16/19 std range.
        let cfg_64g = SmbiosConfig { memory_mb: 65_536, ..SmbiosConfig::default() };
        let blobs_64g = build_smbios3(&cfg_64g);
        let tables_64g = walk_smbios_tables(&blobs_64g.tables);
        let t17 = tables_64g.iter().find(|t| t.table_type == 17).unwrap();
        assert_eq!(read_u16(t17.formatted, 12), 0x7FFF);
        assert_eq!(read_u32(t17.formatted, 28), 65_536);

        // 5 TiB triggers extended fields in ALL three: Type 16 (>= 2 TiB), Type 17, and Type 19 (>= 4 TiB).
        let mem_5t_mb: u64 = 5 * 1024 * 1024;
        let cfg_5t = SmbiosConfig {
            num_cpus: 300, // also verify > 255 vCPUs uses Type 4 Core Count 2
            memory_mb: mem_5t_mb,
            ..SmbiosConfig::default()
        };
        let blobs_5t = build_smbios3(&cfg_5t);
        let tables_5t = walk_smbios_tables(&blobs_5t.tables);

        let t4 = tables_5t.iter().find(|t| t.table_type == 4).unwrap();
        assert_eq!(t4.formatted[35], 0xFF);
        assert_eq!(read_u16(t4.formatted, 42), 300);
        assert_eq!(read_u16(t4.formatted, 44), 300);
        assert_eq!(read_u16(t4.formatted, 46), 300);

        let t16 = tables_5t.iter().find(|t| t.table_type == 16).unwrap();
        assert_eq!(read_u32(t16.formatted, 7), 0x8000_0000);
        assert_eq!(read_u64(t16.formatted, 15), mem_5t_mb * 1024 * 1024);

        let t17 = tables_5t.iter().find(|t| t.table_type == 17).unwrap();
        assert_eq!(read_u16(t17.formatted, 12), 0x7FFF);
        assert_eq!(read_u32(t17.formatted, 28), mem_5t_mb as u32);

        let t19 = tables_5t.iter().find(|t| t.table_type == 19).unwrap();
        assert_eq!(read_u32(t19.formatted, 4), u32::MAX);
        assert_eq!(read_u32(t19.formatted, 8), u32::MAX);
        assert_eq!(read_u64(t19.formatted, 15), RAM_BASE);
        assert_eq!(read_u64(t19.formatted, 23), RAM_BASE + mem_5t_mb * 1024 * 1024 - 1);
    }

    #[test]
    fn edge_cases_boundary_sizes_zero_inputs_and_nul_sanitization() {
        // Exact Type 17 boundary: 32766 MiB uses standard field, 32767 MiB switches to extended.
        let b_32766 = build_smbios3(&SmbiosConfig { memory_mb: 0x7FFE, ..SmbiosConfig::default() });
        let t17_a = walk_smbios_tables(&b_32766.tables).into_iter().find(|t| t.table_type == 17).unwrap();
        assert_eq!(read_u16(t17_a.formatted, 12), 0x7FFE);
        assert_eq!(read_u32(t17_a.formatted, 28), 0);

        let b_32767 = build_smbios3(&SmbiosConfig { memory_mb: 0x7FFF, ..SmbiosConfig::default() });
        let t17_b = walk_smbios_tables(&b_32767.tables).into_iter().find(|t| t.table_type == 17).unwrap();
        assert_eq!(read_u16(t17_b.formatted, 12), 0x7FFF);
        assert_eq!(read_u32(t17_b.formatted, 28), 0x7FFF);

        // Zero CPUs/memory, empty strings, and embedded NULs must never panic or break walking.
        let cfg = SmbiosConfig {
            num_cpus: 0,
            memory_mb: 0,
            manufacturer: String::new(),
            product: "Prod\0Name".to_string(),
            version: "\0".to_string(),
            serial: String::new(),
            uuid: [0u8; 16],
            oem_strings: vec!["\0".to_string(), "k=v\0tail".to_string()],
        };
        let blobs = build_smbios3(&cfg);
        let sum = blobs.anchor.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(sum, 0);
        let tables = walk_smbios_tables(&blobs.tables);
        let t1 = tables.iter().find(|t| t.table_type == 1).unwrap();
        assert_eq!(t1.get_str(t1.formatted[4]), None);
        assert_eq!(t1.get_str(t1.formatted[5]), Some("ProdName"));
        assert_eq!(t1.get_str(t1.formatted[6]), None);
        let t4 = tables.iter().find(|t| t.table_type == 4).unwrap();
        assert_eq!(t4.formatted[35], 1);
        let t11 = tables.iter().find(|t| t.table_type == 11).unwrap();
        assert_eq!(t11.formatted[4], 1);
        assert_eq!(t11.strings, vec!["k=vtail"]);
    }

    #[test]
    fn install_fw_cfg_exposes_anchor_and_tables_with_exact_bytes() {
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
        let fw = FwCfg::new(4, mem);
        let blobs = build_smbios3(&SmbiosConfig::default());
        install_fw_cfg(&fw, &blobs);

        // Read FW_CFG_FILE_DIR via MMIO selector + data reads and locate both SMBIOS files.
        fw.write(0x08, 2, u64::from(FW_CFG_FILE_DIR.swap_bytes()));
        let mut count_bytes = [0u8; 4];
        for b in &mut count_bytes {
            *b = fw.read(0x00, 1) as u8;
        }
        let count = u32::from_be_bytes(count_bytes) as usize;

        let mut anchor_entry = None;
        let mut tables_entry = None;
        for _ in 0..count {
            let mut rec = [0u8; 64];
            for b in &mut rec {
                *b = fw.read(0x00, 1) as u8;
            }
            let sz = u32::from_be_bytes(rec[0..4].try_into().unwrap()) as usize;
            let sel = u16::from_be_bytes(rec[4..6].try_into().unwrap());
            let nul = rec[8..].iter().position(|&b| b == 0).unwrap();
            let name = std::str::from_utf8(&rec[8..8 + nul]).unwrap();
            if name == FW_CFG_SMBIOS_ANCHOR {
                anchor_entry = Some((sel, sz));
            } else if name == FW_CFG_SMBIOS_TABLES {
                tables_entry = Some((sel, sz));
            }
        }

        let (anchor_sel, anchor_sz) = anchor_entry.expect("smbios-anchor registered in fw_cfg");
        let (tables_sel, tables_sz) = tables_entry.expect("smbios-tables registered in fw_cfg");
        assert_eq!(anchor_sz, blobs.anchor.len());
        assert_eq!(tables_sz, blobs.tables.len());

        // Read back anchor bytes and compare.
        fw.write(0x08, 2, u64::from(anchor_sel.swap_bytes()));
        let mut got_anchor = vec![0u8; anchor_sz];
        for b in &mut got_anchor {
            *b = fw.read(0x00, 1) as u8;
        }
        assert_eq!(got_anchor, blobs.anchor);

        // Read back tables bytes and compare.
        fw.write(0x08, 2, u64::from(tables_sel.swap_bytes()));
        let mut got_tables = vec![0u8; tables_sz];
        for b in &mut got_tables {
            *b = fw.read(0x00, 1) as u8;
        }
        assert_eq!(got_tables, blobs.tables);
    }
}
