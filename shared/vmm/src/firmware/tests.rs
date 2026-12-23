// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;

#[test]
fn pflash1_cfi_query_devid_erase_single_and_buffered_program_persist() {
    let dir = tempfile::tempdir().unwrap();
    let vars_path = dir.path().join("vars.fd");
    let file =
        OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&vars_path).unwrap();

    // Use 2 sectors (512 KiB) for fast unit testing with full 256 KiB sector geometry.
    let bank_size = 2 * PFLASH_SECTOR_SIZE;
    let flash = PFlashNvram::new_with_backing(bank_size, PFLASH_SECTOR_SIZE, Some(file)).unwrap();

    // 1. CFI Query: Q / R / Y replicated across 2 x 16-bit interleaved chips.
    flash.write(0, 4, 0x0098_0098);
    assert_eq!(flash.read(0x10 * 4, 4), 0x0051_0051); // 'Q'
    assert_eq!(flash.read(0x11 * 4, 4), 0x0052_0052); // 'R'
    assert_eq!(flash.read(0x12 * 4, 4), 0x0059_0059); // 'Y'
    assert_eq!(flash.read(0x13 * 4, 4), 0x0001_0001); // Intel command set
    assert_eq!(flash.read(0x2A * 4, 4), 0x000B_000B); // write buffer shift
    flash.write(0, 4, 0x00FF_00FF); // Back to Read Array

    // 2. Device ID Query (0x90): 0x89 / 0x18.
    flash.write(0, 4, 0x0090_0090);
    assert_eq!(flash.read(0, 4), 0x0089_0089);
    assert_eq!(flash.read(4, 4), 0x0018_0018);
    flash.write(0, 4, 0x00FF_00FF);

    // 3. Single Word Program (0x40) + Status Register read.
    flash.write(0x100, 4, 0x0040_0040);
    flash.write(0x100, 4, 0xdead_beef);
    assert_eq!(flash.read(0, 4), 0x0080_0080); // Ready
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.read(0x100, 4), 0xdead_beef);

    // 4. Buffered Program (0xE8) of 4 words (count = 3) + confirm (0xD0).
    let base = 0x2000u64;
    flash.write(base, 4, 0x00E8_00E8);
    assert_eq!(flash.read(base, 4), 0x0080_0080);
    flash.write(base, 4, 0x0003_0003); // 3 + 1 = 4 words
    for i in 0..4u64 {
        flash.write(base + i * 4, 4, 0x1111_0000 + i);
    }
    flash.write(base, 4, 0x00D0_00D0); // Confirm
    assert_eq!(flash.read(base, 4), 0x0080_0080);
    flash.write(0, 4, 0x00FF_00FF);
    for i in 0..4u64 {
        assert_eq!(flash.read(base + i * 4, 4), 0x1111_0000 + i);
    }

    // 5. Sector Erase (0x20 + 0xD0) clears sector 0 back to 0xFF, leaves sector 1 intact.
    flash.write(PFLASH_SECTOR_SIZE as u64 + 0x10, 4, 0x0040_0040);
    flash.write(PFLASH_SECTOR_SIZE as u64 + 0x10, 4, 0xcafe_babe);
    flash.write(0, 4, 0x00FF_00FF);

    flash.write(0x100, 4, 0x0020_0020);
    flash.write(0x100, 4, 0x00D0_00D0);
    assert_eq!(flash.read(0, 4), 0x0080_0080);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.read(0x100, 4), 0xffff_ffff);
    assert_eq!(flash.read(base, 4), 0xffff_ffff);
    assert_eq!(flash.read(PFLASH_SECTOR_SIZE as u64 + 0x10, 4), 0xcafe_babe);

    // 6. Verify persistence by reopening vars.fd.
    flash.sync().unwrap();
    drop(flash);
    let reopened = OpenOptions::new().read(true).write(true).open(&vars_path).unwrap();
    let flash2 = PFlashNvram::new_with_backing(bank_size, PFLASH_SECTOR_SIZE, Some(reopened)).unwrap();
    assert_eq!(flash2.read(0x100, 4), 0xffff_ffff);
    assert_eq!(flash2.read(PFLASH_SECTOR_SIZE as u64 + 0x10, 4), 0xcafe_babe);
}

#[test]
fn pflash0_rom_reads_firmware_and_handles_ro_cfi_probes() {
    let rom = PFlashRom::from_bytes(&[0x1f, 0x20, 0x03, 0xd5, 0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
    assert_eq!(rom.read(0, 4), 0xd503_201f);
    let mut fetched = [0u8; 4];
    assert!(rom.read_phys(PFLASH0_BASE, &mut fetched));
    assert_eq!(fetched, [0x1f, 0x20, 0x03, 0xd5]);

    // Write CFI query then return to read array.
    rom.write(0, 4, 0x0098_0098);
    assert_eq!(rom.read(0x10 * 4, 4), 0x0051_0051);
    rom.write(0, 4, 0x00FF_00FF);
    assert_eq!(rom.read(0, 4), 0xd503_201f);

    // Program attempt sets error bit without altering ROM contents.
    rom.write(0, 4, 0x0040_0040);
    rom.write(0, 4, 0x1234_5678);
    assert_eq!(rom.read(0, 4) & 0x90, 0x90);
    rom.write(0, 4, 0x00FF_00FF);
    assert_eq!(rom.read(0, 4), 0xd503_201f);
}

#[test]
fn pflash1_sparse_64mib_allocates_only_written_blocks_and_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let vars_path = dir.path().join("vars-sparse.fd");

    // Fresh 64 MiB NVRAM: 0 allocated blocks, reads 0xFF everywhere.
    let flash = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(flash.allocated_blocks(), 0);
    assert_eq!(flash.read(0, 4), 0xffff_ffff);
    assert_eq!(flash.read(PFLASH1_SIZE - 8, 8), u64::MAX);
    // Cross-64 KiB boundary read on unallocated flash returns all 0xFF.
    assert_eq!(flash.read(SPARSE_BLOCK_SIZE as u64 - 2, 4), 0xffff_ffff);

    // Single-word program in block 0 -> allocates exactly 1 block (64 KiB, not 64 MiB).
    flash.write(0x200, 4, 0x0040_0040);
    flash.write(0x200, 4, 0x1234_5678);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 1);
    assert_eq!(flash.read(0x200, 4), 0x1234_5678);
    assert_eq!(flash.read(SPARSE_BLOCK_SIZE as u64, 4), 0xffff_ffff);

    // Buffered program in block 1 (64 KiB + 0x1000) -> allocates block 1 (2 blocks total).
    let blk1_off = SPARSE_BLOCK_SIZE as u64 + 0x1000;
    flash.write(blk1_off, 4, 0x00E8_00E8);
    flash.write(blk1_off, 4, 0x0001_0001); // 2 words
    flash.write(blk1_off, 4, 0xaabb_ccdd);
    flash.write(blk1_off + 4, 4, 0xeeff_0011);
    flash.write(blk1_off, 4, 0x00D0_00D0);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 2);
    assert_eq!(flash.read(blk1_off, 4), 0xaabb_ccdd);
    assert_eq!(flash.read(blk1_off + 4, 4), 0xeeff_0011);

    // Reopen persisted 64 MiB vars.fd: still loads ONLY the 2 non-0xFF blocks!
    flash.sync().unwrap();
    drop(flash);
    let reloaded = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(reloaded.allocated_blocks(), 2);
    assert_eq!(reloaded.read(0x200, 4), 0x1234_5678);
    assert_eq!(reloaded.read(blk1_off, 4), 0xaabb_ccdd);
    assert_eq!(reloaded.read(blk1_off + 4, 4), 0xeeff_0011);
    assert_eq!(reloaded.read(32 * 1024 * 1024, 8), u64::MAX);

    // Sector erase (256 KiB sector 0 covering blocks 0..4) drops both blocks back to 0!
    reloaded.write(0, 4, 0x0020_0020);
    reloaded.write(0, 4, 0x00D0_00D0);
    reloaded.write(0, 4, 0x00FF_00FF);
    assert_eq!(reloaded.allocated_blocks(), 0);
    assert_eq!(reloaded.read(0x200, 4), 0xffff_ffff);
    assert_eq!(reloaded.read(blk1_off, 4), 0xffff_ffff);

    // Reopening after erase still allocates 0 blocks.
    reloaded.sync().unwrap();
    drop(reloaded);
    let after_erase = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(after_erase.allocated_blocks(), 0);
    assert_eq!(after_erase.read(0x200, 4), 0xffff_ffff);
}

#[test]
fn pflash1_sparse_edk2_all_zero_vars_allocates_only_active_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let vars_path = dir.path().join("vars-edk2-zeros.fd");

    // Simulate real EDK2 64 MiB vars.fd:
    // - 1,012 blocks of 0x00 (sparse zero-filled file via set_len)
    // - 8 blocks of 0xFF (erased sectors at blocks 4..12)
    // - 4 active non-uniform blocks (blocks 0..4)
    {
        let f =
            OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&vars_path).unwrap();
        f.set_len(PFLASH1_SIZE).unwrap();
        for blk in 0..4usize {
            let off = (blk * SPARSE_BLOCK_SIZE) as u64;
            f.write_all_at(&[0x55, 0xAA, blk as u8, 0x11], off + 0x10).unwrap();
        }
        let ff_block = vec![0xffu8; SPARSE_BLOCK_SIZE];
        for blk in 4..12usize {
            f.write_all_at(&ff_block, (blk * SPARSE_BLOCK_SIZE) as u64).unwrap();
        }
        f.sync_data().unwrap();
    }

    let flash = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(flash.allocated_blocks(), 4);

    // Reads across data, 0xFF, and 0x00 blocks (including 64 KiB boundary).
    assert_eq!(flash.read(0x10, 4), 0x1100_aa55);
    assert_eq!(flash.read(4 * SPARSE_BLOCK_SIZE as u64, 4), 0xffff_ffff);
    assert_eq!(flash.read(12 * SPARSE_BLOCK_SIZE as u64, 8), 0);
    assert_eq!(flash.read(PFLASH1_SIZE - 8, 8), 0);
    // Boundary crossing from block 11 (0xFF) into block 12 (0x00).
    assert_eq!(flash.read(12 * SPARSE_BLOCK_SIZE as u64 - 2, 4), 0x0000_ffff);

    // Writing zero to an AllZero block stays unallocated.
    let zero_off = 16 * SPARSE_BLOCK_SIZE as u64 + 0x100;
    flash.write(zero_off, 4, 0x0040_0040);
    flash.write(zero_off, 4, 0x0000_0000);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 4);

    // Writing non-zero to an AllZero block allocates only that 1 block and preserves surrounding 0x00s.
    flash.write(zero_off, 4, 0x0040_0040);
    flash.write(zero_off, 4, 0xdead_c0de);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 5);
    assert_eq!(flash.read(zero_off, 4), 0xdead_c0de);
    assert_eq!(flash.read(zero_off - 4, 4), 0);
    assert_eq!(flash.read(zero_off + 4, 4), 0);

    // Writing back to zero collapses that block back to AllZero.
    flash.write(zero_off, 4, 0x0040_0040);
    flash.write(zero_off, 4, 0x0000_0000);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 4);
    assert_eq!(flash.read(zero_off, 4), 0);

    // Sector erase (256 KiB) over an AllZero sector turns it cleanly into AllFf (0 heap allocs).
    let sector4 = 4 * PFLASH_SECTOR_SIZE as u64; // blocks 16..20
    flash.write(sector4, 4, 0x0020_0020);
    flash.write(sector4, 4, 0x00D0_00D0);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 4);
    assert_eq!(flash.read(sector4, 8), u64::MAX);
    assert_eq!(flash.read(sector4 + PFLASH_SECTOR_SIZE as u64, 8), 0);

    // Reopen persisted file: still 4 allocated blocks, exact values preserved.
    flash.sync().unwrap();
    drop(flash);
    let reopened = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(reopened.allocated_blocks(), 4);
    assert_eq!(reopened.read(0x10, 4), 0x1100_aa55);
    assert_eq!(reopened.read(sector4, 8), u64::MAX);
    assert_eq!(reopened.read(sector4 + PFLASH_SECTOR_SIZE as u64, 8), 0);
}
