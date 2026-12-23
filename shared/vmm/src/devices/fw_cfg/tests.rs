// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::ffi::CString;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;

use super::*;
use crate::layout::{RAM_BASE, host_page_size};

fn dma_exec(fw: &FwCfg, mem: &GuestMemory, desc_gpa: u64, ctrl: u32, len: u32, addr: u64) -> u32 {
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&len.to_be_bytes());
    req[8..16].copy_from_slice(&addr.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();
    fw.write(REG_DMA_HI, 8, desc_gpa.swap_bytes());
    let mut status = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut status).unwrap();
    u32::from_be_bytes(status)
}

fn read_u32_mmio(fw: &FwCfg, selector: u16) -> u32 {
    fw.write(REG_SELECTOR, 2, u64::from(selector.swap_bytes()));
    fw.read(REG_DATA, 4) as u32
}

fn find_file_dir_entry(fw: &FwCfg, mem: &GuestMemory, target: &str) -> Option<(u16, u32)> {
    let desc_gpa = RAM_BASE + 0x100;
    let dir_gpa = RAM_BASE + 0x1000;
    // Read count first, then read all directory entries.
    let status = dma_exec(
        fw,
        mem,
        desc_gpa,
        (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
        4,
        dir_gpa,
    );
    assert_eq!(status, 0);
    let mut count_be = [0u8; 4];
    mem.read_bytes(dir_gpa, &mut count_be).unwrap();
    let count = u32::from_be_bytes(count_be) as usize;
    let dir_len = 4 + count * 64;
    let status = dma_exec(
        fw,
        mem,
        desc_gpa,
        (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
        dir_len as u32,
        dir_gpa,
    );
    assert_eq!(status, 0);

    let mut dir_bytes = vec![0u8; dir_len];
    mem.read_bytes(dir_gpa, &mut dir_bytes).unwrap();
    for i in 0..count {
        let entry = &dir_bytes[4 + i * 64..4 + (i + 1) * 64];
        let sz = u32::from_be_bytes(entry[0..4].try_into().unwrap());
        let sel = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        let nul = entry[8..].iter().position(|&b| b == 0).unwrap();
        let name = std::str::from_utf8(&entry[8..8 + nul]).unwrap();
        if name == target {
            return Some((sel, sz));
        }
    }
    None
}

#[test]
fn fw_cfg_mmio_signature_id_file_dir_and_dma_64bit_and_split_32bit() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = FwCfg::new(4, mem.clone());
    fw.add_string("opt/com.ruxn.guesthouse/tso", "1");
    fw.add_string("opt/com.ruxn.guesthouse/graphics", "kosm");

    // 1. Read FW_CFG_SIGNATURE ("QEMU") via 16-bit BE selector + 32-bit MMIO data read.
    fw.write(REG_SELECTOR, 2, u64::from(FW_CFG_SIGNATURE.swap_bytes()));
    let sig_word = fw.read(REG_DATA, 4) as u32;
    assert_eq!(&sig_word.to_le_bytes(), b"QEMU");

    // 2. Read FW_CFG_ID (VERSION | DMA = 3) via MMIO.
    fw.write(REG_SELECTOR, 2, u64::from(FW_CFG_ID.swap_bytes()));
    assert_eq!(fw.read(REG_DATA, 4) as u32, 3);

    // 3. Read DMA signature at +0x10 (64-bit and split 32-bit).
    assert_eq!(fw.read(REG_DMA_HI, 8).swap_bytes(), 0x5145_4d55_2043_4647);
    assert_eq!((fw.read(REG_DMA_HI, 4) as u32).swap_bytes(), 0x5145_4d55);
    assert_eq!((fw.read(REG_DMA_LO, 4) as u32).swap_bytes(), 0x2043_4647);

    // 4. DMA SELECT | READ of FW_CFG_FILE_DIR via single 64-bit write at +0x10.
    let desc_gpa = RAM_BASE + 0x100;
    let dir_gpa = RAM_BASE + 0x1000;
    let dir_len = 4 + 4 * 64; // etc/boot-fail-wait + etc/boot-menu-wait + graphics + tso
    let ctrl = (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ;
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&(dir_len as u32).to_be_bytes());
    req[8..16].copy_from_slice(&dir_gpa.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();

    fw.write(REG_DMA_HI, 8, desc_gpa.swap_bytes());

    // Control word cleared to 0 on success.
    let mut ctrl_after = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut ctrl_after).unwrap();
    assert_eq!(u32::from_be_bytes(ctrl_after), 0);

    let mut dir_bytes = vec![0u8; dir_len];
    mem.read_bytes(dir_gpa, &mut dir_bytes).unwrap();
    let count = u32::from_be_bytes(dir_bytes[0..4].try_into().unwrap());
    assert_eq!(count, 4);

    // Find "opt/com.ruxn.guesthouse/graphics" selector and size.
    let mut gfx_sel = None;
    let mut gfx_size = 0u32;
    for i in 0..count as usize {
        let entry = &dir_bytes[4 + i * 64..4 + (i + 1) * 64];
        let sz = u32::from_be_bytes(entry[0..4].try_into().unwrap());
        let sel = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        let nul = entry[8..].iter().position(|&b| b == 0).unwrap();
        let name = std::str::from_utf8(&entry[8..8 + nul]).unwrap();
        if name == "opt/com.ruxn.guesthouse/graphics" {
            gfx_sel = Some(sel);
            gfx_size = sz;
        }
    }
    let gfx_sel = gfx_sel.expect("graphics entry present in FW_CFG_FILE_DIR");
    assert_eq!(gfx_size, 4);

    // 5. DMA SELECT | READ of "graphics" via SPLIT 32-bit hi (+0x10) then lo (+0x14) writes.
    let out_gpa = RAM_BASE + 0x2000;
    let ctrl2 = (u32::from(gfx_sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ;
    req[0..4].copy_from_slice(&ctrl2.to_be_bytes());
    req[4..8].copy_from_slice(&gfx_size.to_be_bytes());
    req[8..16].copy_from_slice(&out_gpa.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();

    let hi_be = ((desc_gpa >> 32) as u32).swap_bytes();
    let lo_be = (desc_gpa as u32).swap_bytes();
    fw.write(REG_DMA_HI, 4, u64::from(hi_be));
    // DMA must NOT execute before low 32 bits are written.
    mem.read_bytes(desc_gpa, &mut ctrl_after).unwrap();
    assert_eq!(u32::from_be_bytes(ctrl_after), ctrl2);

    fw.write(REG_DMA_LO, 4, u64::from(lo_be));
    mem.read_bytes(desc_gpa, &mut ctrl_after).unwrap();
    assert_eq!(u32::from_be_bytes(ctrl_after), 0);

    let mut gfx_val = [0u8; 4];
    mem.read_bytes(out_gpa, &mut gfx_val).unwrap();
    assert_eq!(&gfx_val, b"kosm");
}

#[test]
fn t_fwcfg_1_streams_large_dma_in_bounded_chunks_and_rejects_invalid_gpa_before_copy() {
    // 24 MiB guest RAM so a 20 MiB DMA transfer exceeds the old 16 MiB cap proposal and
    // spans > 300 chunks of FW_CFG_DMA_CHUNK_SIZE (64 KiB) without a whole-transfer alloc.
    const { assert!(FW_CFG_DMA_CHUNK_SIZE <= 64 * 1024) };
    let ram_size = 24 * 1024 * 1024;
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, ram_size).unwrap());
    let fw = FwCfg::new(2, mem.clone());

    // Multi-chunk file (150 KiB = 2 full 64 KiB chunks + partial 3rd chunk).
    let file_len = 150 * 1024;
    let payload: Vec<u8> = (0..file_len).map(|i: usize| ((i.wrapping_mul(31) ^ 0x5a) & 0xff) as u8).collect();
    fw.add_file("opt/test/large", payload.clone());

    let desc_gpa = RAM_BASE + 0x100;
    let (large_sel, _) = find_file_dir_entry(&fw, &mem, "opt/test/large").expect("large test file selector");

    // 1. Valid 20 MiB DMA read: pre-fill sentinel samples across entry and trailing-zero zones.
    let dma_len = 20 * 1024 * 1024usize;
    let dst_gpa = RAM_BASE + 0x10_0000;
    let sample_offsets = [0usize, 65535, 65536, file_len - 1, file_len, file_len + 65536, dma_len - 64];
    for &off in &sample_offsets {
        mem.write_bytes(dst_gpa + off as u64, &[0xa5u8; 64]).unwrap();
    }

    let ctrl = (u32::from(large_sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ;
    assert_eq!(dma_exec(&fw, &mem, desc_gpa, ctrl, dma_len as u32, dst_gpa), 0);

    let mut got_head = vec![0u8; file_len];
    mem.read_bytes(dst_gpa, &mut got_head).unwrap();
    assert_eq!(got_head, payload);

    // Verify trailing zeros across multiple chunks and the final bytes of the 20 MiB transfer.
    let mut zcheck = [0xffu8; 64];
    for &off in &[file_len, file_len + 65536, 16 * 1024 * 1024, dma_len - 64] {
        mem.read_bytes(dst_gpa + off as u64, &mut zcheck).unwrap();
        assert_eq!(zcheck, [0u8; 64], "expected zero fill at offset {off}");
    }

    // 2. Invalid GPA (partially past end of GuestMemory): error bit set, NO bytes overwritten.
    let partial_gpa = mem.end_ipa() - 32;
    let sentinel = [0x5cu8; 32];
    mem.write_bytes(partial_gpa, &sentinel).unwrap();
    assert_eq!(dma_exec(&fw, &mem, desc_gpa, ctrl, 64, partial_gpa), FW_CFG_DMA_CTL_ERROR);
    let mut after_partial = [0u8; 32];
    mem.read_bytes(partial_gpa, &mut after_partial).unwrap();
    assert_eq!(after_partial, sentinel, "invalid DMA range must not copy any bytes");

    // 3. u32::MAX length (larger than GuestMemory) and wrapping u64::MAX address -> error bit.
    let guard_gpa = RAM_BASE + 0x2_0000;
    mem.write_bytes(guard_gpa, &sentinel).unwrap();
    assert_eq!(dma_exec(&fw, &mem, desc_gpa, ctrl, u32::MAX, guard_gpa), FW_CFG_DMA_CTL_ERROR);
    let mut after_huge = [0u8; 32];
    mem.read_bytes(guard_gpa, &mut after_huge).unwrap();
    assert_eq!(after_huge, sentinel);

    assert_eq!(dma_exec(&fw, &mem, desc_gpa, ctrl, 64, u64::MAX - 16), FW_CFG_DMA_CTL_ERROR);
    assert_eq!(dma_exec(&fw, &mem, desc_gpa, ctrl, 64, RAM_BASE - 64), FW_CFG_DMA_CTL_ERROR);
}

#[test]
fn direct_boot_streams_file_backed_kernel_initrd_and_cmdline_over_dma_and_mmio() {
    let dir = tempfile::tempdir().unwrap();
    let kernel_path = dir.path().join("vmlinuz");
    let initrd_path = dir.path().join("initrd.img");

    // Multi-chunk payloads (> 2 * 64 KiB) with non-aligned lengths to test partial final chunks.
    let kernel_bytes: Vec<u8> =
        (0..(150 * 1024 + 13)).map(|i: usize| ((i.wrapping_mul(17) ^ 0x3c) & 0xff) as u8).collect();
    let initrd_bytes: Vec<u8> =
        (0..(140 * 1024 + 7)).map(|i: usize| ((i.wrapping_mul(29) ^ 0xa1) & 0xff) as u8).collect();
    fs::write(&kernel_path, &kernel_bytes).unwrap();
    fs::write(&initrd_path, &initrd_bytes).unwrap();

    let cmdline = "console=ttyAMA0 root=/dev/vda1 quiet";
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 2 * 1024 * 1024).unwrap());
    let fw = FwCfg::new(4, mem.clone());
    fw.set_direct_boot(&kernel_path, Some(&initrd_path), Some(cmdline)).unwrap();

    // Registering extra fw_cfg files afterwards must not disturb direct-boot selectors (< 0x20).
    fw.add_string("opt/test/after", "ok");

    assert_eq!(read_u32_mmio(&fw, FW_CFG_KERNEL_SIZE), kernel_bytes.len() as u32);
    assert_eq!(read_u32_mmio(&fw, FW_CFG_INITRD_SIZE), initrd_bytes.len() as u32);
    assert_eq!(read_u32_mmio(&fw, FW_CFG_CMDLINE_SIZE), (cmdline.len() + 1) as u32);
    assert_eq!(read_u32_mmio(&fw, FW_CFG_SETUP_SIZE), 0);

    // 1. DMA-stream kernel with extra trailing bytes to verify zero-padding past EOF.
    let desc_gpa = RAM_BASE + 0x100;
    let kernel_gpa = RAM_BASE + 0x1_0000;
    let padded_kernel_len = kernel_bytes.len() + 256;
    mem.write_bytes(kernel_gpa + kernel_bytes.len() as u64, &[0xeeu8; 256]).unwrap();
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_KERNEL_DATA) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            padded_kernel_len as u32,
            kernel_gpa,
        ),
        0
    );
    let mut got_kernel = vec![0u8; kernel_bytes.len()];
    mem.read_bytes(kernel_gpa, &mut got_kernel).unwrap();
    assert_eq!(got_kernel, kernel_bytes);
    let mut pad = [0xffu8; 256];
    mem.read_bytes(kernel_gpa + kernel_bytes.len() as u64, &mut pad).unwrap();
    assert_eq!(pad, [0u8; 256]);

    // 2. DMA-stream initrd.
    let initrd_gpa = RAM_BASE + 0x6_0000;
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_INITRD_DATA) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            initrd_bytes.len() as u32,
            initrd_gpa,
        ),
        0
    );
    let mut got_initrd = vec![0u8; initrd_bytes.len()];
    mem.read_bytes(initrd_gpa, &mut got_initrd).unwrap();
    assert_eq!(got_initrd, initrd_bytes);

    // 3. DMA-stream cmdline including trailing NUL byte.
    let cmd_gpa = RAM_BASE + 0xb_0000;
    let cmd_wire_len = cmdline.len() + 1;
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_CMDLINE_DATA) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            cmd_wire_len as u32,
            cmd_gpa,
        ),
        0
    );
    let mut got_cmd = vec![0xffu8; cmd_wire_len];
    mem.read_bytes(cmd_gpa, &mut got_cmd).unwrap();
    assert_eq!(&got_cmd[..cmdline.len()], cmdline.as_bytes());
    assert_eq!(got_cmd[cmdline.len()], 0);

    // 4. DMA SKIP + READ on file-backed kernel streams from skipped offset.
    let skip_off = 70_000usize;
    let tail_len = 1024usize;
    let tail_gpa = RAM_BASE + 0xc_0000;
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_KERNEL_DATA) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_SKIP,
            skip_off as u32,
            0,
        ),
        0
    );
    assert_eq!(dma_exec(&fw, &mem, desc_gpa, FW_CFG_DMA_CTL_READ, tail_len as u32, tail_gpa), 0);
    let mut got_tail = vec![0u8; tail_len];
    mem.read_bytes(tail_gpa, &mut got_tail).unwrap();
    assert_eq!(got_tail, kernel_bytes[skip_off..skip_off + tail_len]);

    // 5. MMIO REG_DATA 1/2/4/8-byte reads on file-backed entry (including EOF zero padding).
    fw.write(REG_SELECTOR, 2, u64::from(FW_CFG_KERNEL_DATA.swap_bytes()));
    let w8 = fw.read(REG_DATA, 8).to_le_bytes();
    assert_eq!(&w8, &kernel_bytes[0..8]);
    let w4 = (fw.read(REG_DATA, 4) as u32).to_le_bytes();
    assert_eq!(&w4, &kernel_bytes[8..12]);
    let w2 = (fw.read(REG_DATA, 2) as u16).to_le_bytes();
    assert_eq!(&w2, &kernel_bytes[12..14]);
    let w1 = fw.read(REG_DATA, 1) as u8;
    assert_eq!(w1, kernel_bytes[14]);

    // 6. T-FWCFG-1 security guarantees on file-backed entries:
    // invalid GPA writes zero bytes and sets error bit; DMA WRITE sets error bit.
    let partial_gpa = mem.end_ipa() - 16;
    let sentinel = [0x42u8; 16];
    mem.write_bytes(partial_gpa, &sentinel).unwrap();
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_KERNEL_DATA) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            64,
            partial_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    let mut after_err = [0u8; 16];
    mem.read_bytes(partial_gpa, &mut after_err).unwrap();
    assert_eq!(after_err, sentinel);

    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_KERNEL_DATA) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            16,
            RAM_BASE + 0x2000,
        ),
        FW_CFG_DMA_CTL_ERROR
    );

    // 7. Re-calling set_direct_boot with initrd=None, cmdline=None clears old entries.
    fw.set_direct_boot(&kernel_path, None, None).unwrap();
    assert_eq!(read_u32_mmio(&fw, FW_CFG_KERNEL_SIZE), kernel_bytes.len() as u32);
    assert_eq!(read_u32_mmio(&fw, FW_CFG_INITRD_SIZE), 0);
    assert_eq!(read_u32_mmio(&fw, FW_CFG_CMDLINE_SIZE), 0);

    // Empty Some("") cmdline has size 1 with trailing NUL, matching QEMU.
    fw.set_direct_boot(&kernel_path, None, Some("")).unwrap();
    assert_eq!(read_u32_mmio(&fw, FW_CFG_CMDLINE_SIZE), 1);
    fw.write(REG_SELECTOR, 2, u64::from(FW_CFG_CMDLINE_DATA.swap_bytes()));
    assert_eq!(fw.read(REG_DATA, 1), 0);
}

#[test]
fn direct_boot_validates_caps_regular_files_symlinks_fifo_and_cmdline() {
    let dir = tempfile::tempdir().unwrap();
    let valid_kernel = dir.path().join("kernel.bin");
    fs::write(&valid_kernel, b"MZ\x00\x00kernel-ok").unwrap();

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = FwCfg::new(2, mem.clone());
    fw.set_direct_boot(&valid_kernel, None, Some("initial")).unwrap();

    // Empty kernel rejected.
    let empty_kernel = dir.path().join("empty.bin");
    fs::write(&empty_kernel, b"").unwrap();
    assert_eq!(fw.set_direct_boot(&empty_kernel, None, None).unwrap_err().kind(), ErrorKind::InvalidInput);

    // Oversized sparse kernel (> MAX_KERNEL_BYTES) rejected.
    let huge_kernel = dir.path().join("huge-kernel.bin");
    {
        let f = File::create(&huge_kernel).unwrap();
        f.set_len(MAX_KERNEL_BYTES as u64 + 1).unwrap();
    }
    assert_eq!(fw.set_direct_boot(&huge_kernel, None, None).unwrap_err().kind(), ErrorKind::InvalidInput);

    // Oversized sparse initrd (> MAX_INITRD_BYTES) rejected.
    let huge_initrd = dir.path().join("huge-initrd.bin");
    {
        let f = File::create(&huge_initrd).unwrap();
        f.set_len(MAX_INITRD_BYTES as u64 + 1).unwrap();
    }
    assert_eq!(
        fw.set_direct_boot(&valid_kernel, Some(&huge_initrd), None).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    // Symlink kernel or initrd rejected via O_NOFOLLOW.
    let sym_kernel = dir.path().join("kernel.lnk");
    symlink(&valid_kernel, &sym_kernel).unwrap();
    assert!(fw.set_direct_boot(&sym_kernel, None, None).is_err());
    assert!(fw.set_direct_boot(&valid_kernel, Some(&sym_kernel), None).is_err());

    // Directory rejected as non-regular file.
    assert_eq!(fw.set_direct_boot(dir.path(), None, None).unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(
        fw.set_direct_boot(&valid_kernel, Some(dir.path()), None).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    // FIFO rejected immediately without blocking.
    let fifo_path = dir.path().join("boot.fifo");
    let fifo_cstr = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path for `mkfifo`.
    assert_eq!(unsafe { libc::mkfifo(fifo_cstr.as_ptr(), 0o600) }, 0);
    assert_eq!(fw.set_direct_boot(&fifo_path, None, None).unwrap_err().kind(), ErrorKind::InvalidInput);

    // Embedded NUL in cmdline rejected.
    assert_eq!(
        fw.set_direct_boot(&valid_kernel, None, Some("a=1\0b=2")).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    // Oversized cmdline (>= MAX_CMDLINE_BYTES because trailing NUL makes wire len > cap) rejected.
    let too_long_cmd = "x".repeat(MAX_CMDLINE_BYTES);
    assert_eq!(
        fw.set_direct_boot(&valid_kernel, None, Some(&too_long_cmd)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    // Failed calls must leave previous direct-boot configuration intact.
    assert_eq!(read_u32_mmio(&fw, FW_CFG_KERNEL_SIZE), 13);
    assert_eq!(read_u32_mmio(&fw, FW_CFG_CMDLINE_SIZE), 8); // "initial\0"
}

#[test]
fn direct_boot_dma_signals_error_if_backing_file_truncated_externally() {
    let dir = tempfile::tempdir().unwrap();
    let kernel_path = dir.path().join("trunc.bin");
    {
        let mut f = File::create(&kernel_path).unwrap();
        f.write_all(&[0xab; 4096]).unwrap();
    }

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = FwCfg::new(1, mem.clone());
    fw.set_direct_boot(&kernel_path, None, None).unwrap();

    // Truncate backing file externally after opening.
    File::options().write(true).open(&kernel_path).unwrap().set_len(128).unwrap();

    let desc_gpa = RAM_BASE + 0x100;
    let dst_gpa = RAM_BASE + 0x1000;
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_KERNEL_DATA) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            4096,
            dst_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
}

#[test]
fn bootorder_and_ofw_pci_path_helpers_match_edk2_format() {
    assert_eq!(ofw_pci_sata_path(PciBdf::new(0, 1, 0), 0), "/pci@i0cf8/pci8086,2922@1/drive@0/disk@0");
    assert_eq!(ofw_pci_sata_path(PciBdf::new(0, 0x0a, 2), 3), "/pci@i0cf8/pci8086,2922@a,2/drive@3/disk@0");
    assert_eq!(ofw_pci_nvme_path(PciBdf::new(0, 2, 0), 1), "/pci@i0cf8/nvme@2/namespace@1");
    assert_eq!(ofw_pci_nvme_path(PciBdf::new(0, 0x10, 1), 2), "/pci@i0cf8/nvme@10,1/namespace@2");
    assert_eq!(ofw_pci_virtio_blk_path(PciBdf::new(0, 3, 0)), "/pci@i0cf8/scsi@3/disk@0,0");
    assert_eq!(ofw_pci_virtio_blk_path(PciBdf::new(0, 0x1f, 7)), "/pci@i0cf8/scsi@1f,7/disk@0,0");

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = FwCfg::new(2, mem.clone());

    // Initially absent; clearing when absent is a no-op.
    assert!(find_file_dir_entry(&fw, &mem, "bootorder").is_none());
    fw.set_bootorder(&[]);
    assert!(find_file_dir_entry(&fw, &mem, "bootorder").is_none());

    // Register bootorder with SATA CD-ROM first, NVMe system disk second.
    let entries =
        vec![ofw_pci_sata_path(PciBdf::new(0, 4, 0), 0), ofw_pci_nvme_path(PciBdf::new(0, 2, 0), 1)];
    fw.set_bootorder(&entries);

    let (sel, sz) = find_file_dir_entry(&fw, &mem, "bootorder").expect("bootorder entry present");
    let expected = "/pci@i0cf8/pci8086,2922@4/drive@0/disk@0\n/pci@i0cf8/nvme@2/namespace@1\n\0";
    assert_eq!(sz as usize, expected.len());

    let desc_gpa = RAM_BASE + 0x100;
    let out_gpa = RAM_BASE + 0x2000;
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            sz,
            out_gpa,
        ),
        0
    );
    let mut got = vec![0u8; expected.len()];
    mem.read_bytes(out_gpa, &mut got).unwrap();
    assert_eq!(got, expected.as_bytes());

    // Clearing bootorder removes the file from FW_CFG_FILE_DIR.
    fw.set_bootorder(&[]);
    assert!(find_file_dir_entry(&fw, &mem, "bootorder").is_none());
}

#[test]
fn dynamic_files_snapshot_on_select_and_apply_partial_dma_writes_in_order() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = FwCfg::new(1, mem.clone());
    let buffer = Arc::new(Mutex::new([1, 2, 3, 4]));
    let reader = buffer.clone();
    let writer = buffer.clone();
    fw.add_dynamic_file(
        "etc/request",
        4,
        move |dst| dst.copy_from_slice(&*reader.lock().unwrap()),
        Some(Box::new(move |offset, bytes| {
            writer.lock().unwrap()[offset..offset + bytes.len()].copy_from_slice(bytes);
        })),
    );
    let response = buffer.clone();
    fw.add_dynamic_file("etc/response", 4, move |dst| dst.copy_from_slice(&*response.lock().unwrap()), None);
    fw.add_string("etc/first", "rebuild directory");
    let (request, 4) = find_file_dir_entry(&fw, &mem, "etc/request").unwrap() else { panic!() };
    let (response, 4) = find_file_dir_entry(&fw, &mem, "etc/response").unwrap() else { panic!() };

    fw.select_selector(response);
    assert_eq!(fw.read_data_bytes(2), 0x0201);
    *buffer.lock().unwrap() = [5, 6, 7, 8];
    assert_eq!(fw.read_data_bytes(2), 0x0403);
    assert_eq!(read_u32_mmio(&fw, response), 0x0807_0605);

    let desc = RAM_BASE + 0x100;
    let addr = RAM_BASE + 0x200;
    let select = |key| (u32::from(key) << 16) | FW_CFG_DMA_CTL_SELECT;
    mem.write_bytes(addr, &[9, 10]).unwrap();
    assert_eq!(dma_exec(&fw, &mem, desc, select(request) | FW_CFG_DMA_CTL_SKIP, 1, 0), 0);
    assert_eq!(dma_exec(&fw, &mem, desc, FW_CFG_DMA_CTL_WRITE, 2, addr), 0);
    assert_eq!(*buffer.lock().unwrap(), [5, 9, 10, 8]);
    assert_eq!(dma_exec(&fw, &mem, desc, select(response) | FW_CFG_DMA_CTL_READ, 4, addr), 0);
    assert_eq!(mem.read_u32_le(addr), Some(0x080a_0905));
    assert_eq!(
        dma_exec(&fw, &mem, desc, select(response) | FW_CFG_DMA_CTL_WRITE, 4, addr),
        FW_CFG_DMA_CTL_ERROR
    );
}

#[test]
fn concurrent_dma_callbacks_follow_commit_order_across_pio_and_mmio() {
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    const TIMEOUT: Duration = Duration::from_secs(3);
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = Arc::new(FwCfg::new(3, mem.clone()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = seen.clone();
    let device = Arc::downgrade(&fw);
    let (started, ready) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    fw.add_writable_file(
        "etc/ordered",
        vec![0],
        Arc::new(move |snapshot| {
            if snapshot[0] == 1 {
                started.send(()).unwrap();
                wait.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
            }
            // Re-enter the device while the dispatcher is running.
            let fw = device.upgrade().unwrap();
            assert_eq!(read_u32_mmio(&fw, FW_CFG_SIGNATURE).to_le_bytes(), *b"QEMU");
            observed.lock().unwrap().push(snapshot[0]);
        }),
    );
    let (sel, _) = find_file_dir_entry(&fw, &mem, "etc/ordered").unwrap();
    let ctrl = (u32::from(sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE;
    let write = |value: u8| {
        let desc = RAM_BASE + 0x200 + u64::from(value) * 32;
        let src = desc + 16;
        mem.write_bytes(src, &[value]).unwrap();
        mem.write_bytes(desc, &ctrl.to_be_bytes()).unwrap();
        mem.write_bytes(desc + 4, &1u32.to_be_bytes()).unwrap();
        mem.write_bytes(desc + 8, &src.to_be_bytes()).unwrap();
        match value {
            1 => fw.write_dma_addr(desc),
            2 => fw.write(REG_DMA_HI, 8, desc.swap_bytes()),
            _ => {
                fw.write(REG_DMA_HI, 4, u64::from(((desc >> 32) as u32).swap_bytes()));
                fw.write(REG_DMA_LO, 4, u64::from((desc as u32).swap_bytes()));
            }
        }
        assert_eq!(mem.read_u32_le(desc), Some(0));
    };
    thread::scope(|scope| {
        scope.spawn(|| write(1));
        ready.recv_timeout(TIMEOUT).unwrap();
        // Keep callback 1 suspended until both later writes have committed.
        for value in [2, 3] {
            let write = &write;
            scope.spawn(move || write(value));
            let deadline = Instant::now() + TIMEOUT;
            while fw.inner.lock().unwrap().files["etc/ordered"].data != [value] {
                assert!(Instant::now() < deadline, "DMA write {value} stalled");
                thread::yield_now();
            }
        }
        assert!(seen.lock().unwrap().is_empty());
        resume.send(()).unwrap();
    });
    fw.select_selector(sel);
    let committed = fw.read_data_bytes(1) as u8;
    let seen = seen.lock().unwrap();
    assert_eq!(*seen, [1, 2, 3]);
    assert_eq!(seen.last(), Some(&committed));
}

#[test]
fn reentrant_writable_dma_inside_callback_completes_in_fifo_order_without_deadlock() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = Arc::new(FwCfg::new(1, Arc::clone(&mem)));
    let seen = Arc::new(Mutex::new(Vec::<u8>::new()));
    let observed = Arc::clone(&seen);
    let device = Arc::downgrade(&fw);
    let mem_cb = Arc::clone(&mem);
    let sel_cell = Arc::new(Mutex::new(0u16));
    let sel_cb = Arc::clone(&sel_cell);

    fw.add_writable_file(
        "etc/reentrant",
        vec![0],
        Arc::new(move |snapshot| {
            observed.lock().unwrap().push(snapshot[0]);
            if snapshot[0] == 1 {
                let fw = device.upgrade().unwrap();
                let sel = *sel_cb.lock().unwrap();
                let ctrl = (u32::from(sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE;
                let desc = RAM_BASE + 0x400;
                let src = desc + 16;
                mem_cb.write_bytes(src, &[2u8]).unwrap();
                mem_cb.write_bytes(desc, &ctrl.to_be_bytes()).unwrap();
                mem_cb.write_bytes(desc + 4, &1u32.to_be_bytes()).unwrap();
                mem_cb.write_bytes(desc + 8, &src.to_be_bytes()).unwrap();
                fw.write_dma_addr(desc);
                assert_eq!(mem_cb.read_u32_le(desc), Some(0));
            }
        }),
    );

    let (sel, _) = find_file_dir_entry(&fw, &mem, "etc/reentrant").unwrap();
    *sel_cell.lock().unwrap() = sel;
    let ctrl = (u32::from(sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE;
    let desc = RAM_BASE + 0x300;
    let src = desc + 16;
    mem.write_bytes(src, &[1u8]).unwrap();
    mem.write_bytes(desc, &ctrl.to_be_bytes()).unwrap();
    mem.write_bytes(desc + 4, &1u32.to_be_bytes()).unwrap();
    mem.write_bytes(desc + 8, &src.to_be_bytes()).unwrap();
    fw.write_dma_addr(desc);
    assert_eq!(mem.read_u32_le(desc), Some(0));

    assert_eq!(*seen.lock().unwrap(), [1, 2]);
}

#[test]
fn writable_file_dma_write_callback_readback_persistence_and_pio_helpers() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = Arc::new(FwCfg::new(2, mem.clone()));
    let writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let fw_in_cb = Arc::downgrade(&fw);
    let writes_cb = Arc::clone(&writes);
    let reentered_sig = Arc::new(Mutex::new(None::<u32>));
    let reentered_cb = Arc::clone(&reentered_sig);

    fw.add_writable_file(
        "etc/test-rw",
        vec![0x11; 8],
        Arc::new(move |data: &[u8]| {
            writes_cb.lock().unwrap().push(data.to_vec());
            // Re-enter FwCfg once from callback to prove state mutex was released before invocation.
            let mut slot = reentered_cb.lock().unwrap();
            if slot.is_none()
                && let Some(fw) = fw_in_cb.upgrade()
            {
                fw.select_selector(FW_CFG_SIGNATURE);
                *slot = Some(fw.read_data_bytes(4) as u32);
            }
        }),
    );

    let (sel, sz) = find_file_dir_entry(&fw, &mem, "etc/test-rw").expect("writable file registered");
    assert_eq!(sz, 8);

    // 1. Full DMA SELECT | WRITE via write_dma_addr helper.
    let desc_gpa = RAM_BASE + 0x100;
    let src_gpa = RAM_BASE + 0x1000;
    let payload = [0xaa, 0xbb, 0xcc, 0xdd, 0x01, 0x02, 0x03, 0x04];
    mem.write_bytes(src_gpa, &payload).unwrap();

    let ctrl = (u32::from(sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE;
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    req[8..16].copy_from_slice(&src_gpa.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();
    fw.write_dma_addr(desc_gpa);

    let mut status = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut status).unwrap();
    assert_eq!(u32::from_be_bytes(status), 0);
    assert_eq!(*writes.lock().unwrap(), vec![payload.to_vec()]);
    assert_eq!(*reentered_sig.lock().unwrap(), Some(u32::from_le_bytes(*b"QEMU")));

    // 2. Read back written bytes via PIO helpers.
    fw.select_selector(sel);
    assert_eq!(fw.read_data_bytes(8).to_le_bytes(), payload);

    // 3. Adding another file triggers rebuild_file_dir(); writable data and callback must persist.
    fw.add_string("opt/other", "keep-me");
    let (sel_after, _) = find_file_dir_entry(&fw, &mem, "etc/test-rw").expect("writable file still present");
    let out_gpa = RAM_BASE + 0x2000;
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            8,
            out_gpa,
        ),
        0
    );
    let mut readback = [0u8; 8];
    mem.read_bytes(out_gpa, &mut readback).unwrap();
    assert_eq!(readback, payload);

    // 4. Sequential partial DMA writes advance cursor and fire callback after each write.
    let part1 = [0x10, 0x20, 0x30];
    let part2 = [0x40, 0x50];
    mem.write_bytes(src_gpa, &part1).unwrap();
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            part1.len() as u32,
            src_gpa,
        ),
        0
    );
    mem.write_bytes(src_gpa, &part2).unwrap();
    assert_eq!(dma_exec(&fw, &mem, desc_gpa, FW_CFG_DMA_CTL_WRITE, part2.len() as u32, src_gpa), 0);
    let expected_partial = [0x10, 0x20, 0x30, 0x40, 0x50, 0x02, 0x03, 0x04];
    fw.select_selector(sel_after);
    assert_eq!(fw.read_data_bytes(8).to_le_bytes(), expected_partial);
    assert_eq!(writes.lock().unwrap().last().unwrap(), &expected_partial);

    // 5. Reject cursor overflow on writable file (no mutation, no callback).
    let cb_count = writes.lock().unwrap().len();
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            9,
            src_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    assert_eq!(writes.lock().unwrap().len(), cb_count);

    // Seek to offset 5 then try writing 4 bytes (5 + 4 > 8).
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_SKIP,
            5,
            0,
        ),
        0
    );
    assert_eq!(dma_exec(&fw, &mem, desc_gpa, FW_CFG_DMA_CTL_WRITE, 4, src_gpa), FW_CFG_DMA_CTL_ERROR);
    assert_eq!(writes.lock().unwrap().len(), cb_count);
    fw.select_selector(sel_after);
    assert_eq!(fw.read_data_bytes(8).to_le_bytes(), expected_partial);

    // 6. Reject DMA write with out-of-bounds GuestMemory address (no mutation, no callback).
    let oob_gpa = mem.end_ipa() - 4;
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            8,
            oob_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            8,
            u64::MAX - 4,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    assert_eq!(writes.lock().unwrap().len(), cb_count);

    // 7. Reject conflicting WRITE|READ and WRITE|SKIP control bits.
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE | FW_CFG_DMA_CTL_READ,
            4,
            src_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_after) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE | FW_CFG_DMA_CTL_SKIP,
            4,
            src_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    assert_eq!(writes.lock().unwrap().len(), cb_count);

    // 8. Reject DMA write to read-only file, built-in selector, and missing selector.
    let (ro_sel, _) = find_file_dir_entry(&fw, &mem, "opt/other").expect("read-only file present");
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(ro_sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            4,
            src_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_SIGNATURE) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            4,
            src_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (0x00ffu32 << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            4,
            src_gpa,
        ),
        FW_CFG_DMA_CTL_ERROR
    );
}
