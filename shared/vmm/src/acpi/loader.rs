// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! QEMU `bios-linker-loader` (`etc/table-loader`) binary command emitter.
//!
//! Produces exact 128-byte little-endian `BiosLinkerLoaderEntry` records
//! consumed by EDK2 `ArmVirtQemu` `AcpiPlatformDxe` (`QemuFwCfgAcpi.c`) to
//! allocate `etc/acpi/tables` and `etc/acpi/rsdp`, patch 64-bit table
//! pointers, and compute ACPI 8-bit two's-complement checksums.

/// `fw_cfg` path holding the concatenated ACPI tables (`DSDT`, `FADT`, `MADT`, ..., `XSDT`).
pub const ACPI_TABLES_FILE: &str = "etc/acpi/tables";
/// `fw_cfg` path holding the 36-byte ACPI 2.0+ RSDP structure.
pub const ACPI_RSDP_FILE: &str = "etc/acpi/rsdp";
/// `fw_cfg` path holding the 128-byte `BiosLinkerLoaderEntry` command stream.
pub const ACPI_LOADER_FILE: &str = "etc/table-loader";

/// Wire size of a single `BiosLinkerLoaderEntry` record in bytes.
pub const LOADER_ENTRY_SIZE: usize = 128;
/// Fixed NUL-terminated filename field width (`FW_CFG_MAX_FILE_PATH`).
pub const FILE_PATH_MAX: usize = 56;

/// `BIOS_LINKER_LOADER_COMMAND_ALLOCATE`.
pub const CMD_ALLOCATE: u32 = 1;
/// `BIOS_LINKER_LOADER_COMMAND_ADD_POINTER`.
pub const CMD_ADD_POINTER: u32 = 2;
/// `BIOS_LINKER_LOADER_COMMAND_ADD_CHECKSUM`.
pub const CMD_ADD_CHECKSUM: u32 = 3;

/// `BIOS_LINKER_LOADER_ALLOC_ZONE_HIGH` (arbitrary high RAM allocation).
pub const ZONE_HIGH: u8 = 1;
/// `BIOS_LINKER_LOADER_ALLOC_ZONE_FSEG` (RSDP zone; accepted identically on UEFI ARM64).
pub const ZONE_FSEG: u8 = 2;

/// Builder for the `etc/table-loader` command blob.
///
/// `ALLOCATE` entries are buffered separately and emitted before all
/// `ADD_POINTER` and `ADD_CHECKSUM` commands, matching QEMU's
/// `bios_linker_loader_alloc` prepend invariant.
#[derive(Clone, Debug, Default)]
pub struct BiosLinker {
    alloc_cmds: Vec<[u8; LOADER_ENTRY_SIZE]>,
    patch_cmds: Vec<[u8; LOADER_ENTRY_SIZE]>,
}

impl BiosLinker {
    /// Create an empty linker command builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Emit a `COMMAND_ALLOCATE` entry requesting guest allocation for `file`.
    ///
    /// `align` must be a non-zero power of two and `zone` must be [`ZONE_HIGH`] or [`ZONE_FSEG`].
    pub fn allocate(&mut self, file: &str, align: u32, zone: u8) {
        assert!(align.is_power_of_two(), "linker allocate align must be power of two: {align}");
        assert!(zone == ZONE_HIGH || zone == ZONE_FSEG, "invalid linker alloc zone: {zone}");

        let mut entry = [0u8; LOADER_ENTRY_SIZE];
        entry[0..4].copy_from_slice(&CMD_ALLOCATE.to_le_bytes());
        write_c_path(&mut entry[4..4 + FILE_PATH_MAX], file);
        entry[60..64].copy_from_slice(&align.to_le_bytes());
        entry[64] = zone;
        self.alloc_cmds.push(entry);
    }

    /// Pre-populate `dest_blob[dest_offset..dest_offset + size]` with `src_offset`
    /// (little-endian) and emit a `COMMAND_ADD_POINTER` entry.
    ///
    /// When firmware executes this command, it adds the guest allocation base of
    /// `src_file` to the pre-populated offset stored inside `dest_file`.
    pub fn add_pointer(
        &mut self,
        dest_file: &str,
        dest_blob: &mut [u8],
        dest_offset: u32,
        size: u8,
        src_file: &str,
        src_offset: u32,
    ) {
        assert!(matches!(size, 1 | 2 | 4 | 8), "invalid pointer size: {size}");
        let off = dest_offset as usize;
        let sz = usize::from(size);
        assert!(
            off.checked_add(sz).is_some_and(|end| end <= dest_blob.len()),
            "ADD_POINTER dest range {off}..+{} exceeds blob len {}",
            sz,
            dest_blob.len()
        );

        let le_src = u64::from(src_offset).to_le_bytes();
        dest_blob[off..off + sz].copy_from_slice(&le_src[..sz]);

        let mut entry = [0u8; LOADER_ENTRY_SIZE];
        entry[0..4].copy_from_slice(&CMD_ADD_POINTER.to_le_bytes());
        write_c_path(&mut entry[4..60], dest_file);
        write_c_path(&mut entry[60..116], src_file);
        entry[116..120].copy_from_slice(&dest_offset.to_le_bytes());
        entry[120] = size;
        self.patch_cmds.push(entry);
    }

    /// Zero `blob[checksum_offset]` and emit a `COMMAND_ADD_CHECKSUM` entry
    /// covering `blob[start..start + length]`.
    pub fn add_checksum(
        &mut self,
        file: &str,
        blob: &mut [u8],
        start: u32,
        length: u32,
        checksum_offset: u32,
    ) {
        let start_usize = start as usize;
        let len_usize = length as usize;
        let csum_usize = checksum_offset as usize;
        let end = start_usize.checked_add(len_usize).expect("ADD_CHECKSUM range overflow");
        assert!(end <= blob.len(), "ADD_CHECKSUM range {start_usize}..{end} exceeds {}", blob.len());
        assert!(
            csum_usize >= start_usize && csum_usize < end,
            "checksum offset {csum_usize} outside {start_usize}..{end}"
        );

        blob[csum_usize] = 0;

        let mut entry = [0u8; LOADER_ENTRY_SIZE];
        entry[0..4].copy_from_slice(&CMD_ADD_CHECKSUM.to_le_bytes());
        write_c_path(&mut entry[4..60], file);
        entry[60..64].copy_from_slice(&checksum_offset.to_le_bytes());
        entry[64..68].copy_from_slice(&start.to_le_bytes());
        entry[68..72].copy_from_slice(&length.to_le_bytes());
        self.patch_cmds.push(entry);
    }

    /// Serialize all commands into the flat `etc/table-loader` byte stream.
    pub fn finish(self) -> Vec<u8> {
        let total = (self.alloc_cmds.len() + self.patch_cmds.len()) * LOADER_ENTRY_SIZE;
        let mut out = Vec::with_capacity(total);
        for cmd in self.alloc_cmds {
            out.extend_from_slice(&cmd);
        }
        for cmd in self.patch_cmds {
            out.extend_from_slice(&cmd);
        }
        out
    }
}

fn write_c_path(dst: &mut [u8], path: &str) {
    assert_eq!(dst.len(), FILE_PATH_MAX);
    let bytes = path.as_bytes();
    assert!(bytes.len() < FILE_PATH_MAX, "fw_cfg path too long for loader entry: {path}");
    assert!(!bytes.contains(&0), "fw_cfg path contains interior NUL: {path}");
    dst.fill(0);
    dst[..bytes.len()].copy_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linker_encodes_exact_128_byte_wire_records_with_allocates_first() {
        let mut tables = vec![0u8; 64];
        let mut rsdp = vec![0u8; 36];
        let mut linker = BiosLinker::new();

        linker.allocate(ACPI_TABLES_FILE, 64, ZONE_HIGH);
        linker.add_checksum(ACPI_TABLES_FILE, &mut tables, 0, 64, 9);
        linker.allocate(ACPI_RSDP_FILE, 16, ZONE_FSEG);
        linker.add_pointer(ACPI_RSDP_FILE, &mut rsdp, 24, 8, ACPI_TABLES_FILE, 32);

        // Pre-populated offset inside RSDP before firmware executes ADD_POINTER.
        assert_eq!(u64::from_le_bytes(rsdp[24..32].try_into().unwrap()), 32);

        let stream = linker.finish();
        assert_eq!(stream.len(), 4 * LOADER_ENTRY_SIZE);

        // First two commands must be the ALLOCATE commands.
        let e0 = &stream[0..128];
        assert_eq!(u32::from_le_bytes(e0[0..4].try_into().unwrap()), CMD_ALLOCATE);
        assert_eq!(&e0[4..4 + ACPI_TABLES_FILE.len()], ACPI_TABLES_FILE.as_bytes());
        assert_eq!(e0[4 + ACPI_TABLES_FILE.len()], 0);
        assert_eq!(u32::from_le_bytes(e0[60..64].try_into().unwrap()), 64);
        assert_eq!(e0[64], ZONE_HIGH);

        let e1 = &stream[128..256];
        assert_eq!(u32::from_le_bytes(e1[0..4].try_into().unwrap()), CMD_ALLOCATE);
        assert_eq!(&e1[4..4 + ACPI_RSDP_FILE.len()], ACPI_RSDP_FILE.as_bytes());
        assert_eq!(u32::from_le_bytes(e1[60..64].try_into().unwrap()), 16);
        assert_eq!(e1[64], ZONE_FSEG);

        // Third command: ADD_CHECKSUM.
        let e2 = &stream[256..384];
        assert_eq!(u32::from_le_bytes(e2[0..4].try_into().unwrap()), CMD_ADD_CHECKSUM);
        assert_eq!(u32::from_le_bytes(e2[60..64].try_into().unwrap()), 9);
        assert_eq!(u32::from_le_bytes(e2[64..68].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(e2[68..72].try_into().unwrap()), 64);

        // Fourth command: ADD_POINTER.
        let e3 = &stream[384..512];
        assert_eq!(u32::from_le_bytes(e3[0..4].try_into().unwrap()), CMD_ADD_POINTER);
        assert_eq!(&e3[4..4 + ACPI_RSDP_FILE.len()], ACPI_RSDP_FILE.as_bytes());
        assert_eq!(&e3[60..60 + ACPI_TABLES_FILE.len()], ACPI_TABLES_FILE.as_bytes());
        assert_eq!(u32::from_le_bytes(e3[116..120].try_into().unwrap()), 24);
        assert_eq!(e3[120], 8);
    }
}
