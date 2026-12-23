// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A Linux kernel started without firmware.

use super::*;

const PAYLOAD: usize = 5 * 512;

fn bzimage() -> Vec<u8> {
    let mut image = vec![0; PAYLOAD + 8192];
    image[0x1ef] = 0xff; // Kernel sentinel must not be copied.
    image[0x1f1] = 4;
    image[0x1fe..0x202].copy_from_slice(&[0x55, 0xaa, 0xeb, 0x6a]);
    image[0x202..0x206].copy_from_slice(b"HdrS");
    image[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
    image[0x211] = 1;
    image[0x218..0x220].fill(0xff);
    image[0x22c..0x230].copy_from_slice(&0x00bf_ffffu32.to_le_bytes());
    image[0x230..0x234].copy_from_slice(&0x20_0000u32.to_le_bytes());
    image[0x234] = 1;
    image[0x236] = 1;
    image[0x238..0x23c].copy_from_slice(&2047u32.to_le_bytes());
    image[0x258..0x260].copy_from_slice(&0x40_0000u64.to_le_bytes());
    image[0x260..0x264].copy_from_slice(&0x60_0000u32.to_le_bytes());
    image[0x26c..PAYLOAD].fill(0xff);
    image[PAYLOAD..].fill(0xab);
    image[PAYLOAD + 0x200] = 0xfc;
    image
}

fn read_ram(mem: &GuestMemory, gpa: u64, size: usize) -> Vec<u8> {
    let mut data = vec![0; size];
    mem.read_bytes(gpa, &mut data).unwrap();
    data
}

#[test]
fn direct_linux_sets_zero_page_payload_initrd_and_split_e820() {
    let mem = GuestMemory::new_split(0, 16 << 20, 1 << 32, 18 << 20).unwrap();
    let kernel = bzimage();
    let initrd = vec![0x5c; 8193];
    let params = load_direct_linux_bzimage(&mem, &kernel, Some(&initrd), "console=ttyS0").unwrap();
    assert_eq!(params.entry_rip, 0x40_0200);
    assert_eq!(params.boot_params_gpa, 0x7000);
    assert_eq!(read_ram(&mem, 0x40_0000, 8192), &kernel[PAYLOAD..]);
    let zero = read_ram(&mem, 0x7000, 4096);
    assert_eq!(zero[0x1ef], 0);
    assert_eq!(zero[0x26c], 0);
    assert_eq!(&zero[0x202..0x206], b"HdrS");
    assert_eq!(zero[0x210], 0xff);
    assert_eq!(dword(&zero, 0x214), 0x40_0000);
    let addr = dword(&zero, 0x218);
    assert_eq!(addr, 0x00bf_d000);
    assert_eq!(dword(&zero, 0x21c), 8193);
    assert_eq!(read_ram(&mem, u64::from(addr), 8193), initrd);
    assert_eq!(dword(&zero, 0x228), 0x2_0000);
    assert_eq!(read_ram(&mem, 0x2_0000, 14), b"console=ttyS0\0");
    assert_eq!(zero[0x1e8], 5);
    assert_eq!(
        e820_records(&zero[0x2d0..0x334]),
        [
            (0, 0x9_fc00, 1),
            (0x9_fc00, 0x5_0400, 2),
            (0xf_0000, 0x1_0000, 3),
            (0x10_0000, 15 << 20, 1),
            (1 << 32, 2 << 20, 1),
        ]
    );
}

fn check_direct_acpi(mem: &GuestMemory, boot: DirectLinuxBootInfo, cfg: &X86AcpiConfig) -> u64 {
    let zero = read_ram(mem, boot.boot_params_gpa, 4096);
    let map = e820_records(&zero[0x2d0..0x2d0 + usize::from(zero[0x1e8]) * 20]);
    for pair in map.windows(2) {
        assert!(pair[0].0 + pair[0].1 <= pair[1].0);
    }
    let mut acpi = map.iter().filter(|entry| entry.2 == 3);
    let &(base, len, _) = acpi.next().expect("E820_ACPI reservation");
    assert!(acpi.next().is_none());
    assert_eq!(base % 4096, 0);
    assert_eq!(len % 4096, 0);
    assert!(base >= u64::from(dword(&zero, 0x228)) + 14); // after cmdline, GDT, page tables and zero page
    assert!(base + len <= u64::from(dword(&zero, 0x214))); // before kernel and initrd

    let rsdp = qword(&zero, 0x070);
    assert_ne!(rsdp, 0);
    assert_eq!(rsdp % 16, 0);
    assert!(rsdp >= base && rsdp + 36 <= base + len);
    // Resolve every pointer relative to just the reserved region, so that
    // even a correctly checksummed table outside it fails the test.
    let image = read_ram(mem, base, len as usize);
    check_acpi(&image, base, &read_ram(mem, rsdp, 36), cfg);
    rsdp
}

#[test]
fn direct_linux_acpi_is_discoverable_and_can_be_replaced_before_startup() {
    let mem = GuestMemory::new_split(0, 16 << 20, X86_HIGH_RAM_BASE, 18 << 20).unwrap();
    let kernel = bzimage();
    let boot = load_direct_linux_bzimage(&mem, &kernel, Some(&[42]), "console=ttyS0").unwrap();
    let mut cfg = X86AcpiConfig {
        num_cpus: 1,
        low_ram_size: 16 << 20,
        high_ram_size: 2 << 20,
        tpm_enabled: false,
        smm_enabled: false,
        pci_mmio64_base: 256 << 30,
        pci_mmio64_size: 512 << 30,
        vmbus: None,
    };
    check_direct_acpi(&mem, boot, &cfg);
    let mut zero = read_ram(&mem, boot.boot_params_gpa, 4096);
    cfg.num_cpus = 256;
    cfg.tpm_enabled = true;
    cfg.pci_mmio64_base = 300 << 30;
    let rsdp = install_direct_boot_acpi(&mem, &cfg).unwrap();
    assert_eq!(check_direct_acpi(&mem, boot, &cfg), rsdp);
    zero[0x070..0x078].copy_from_slice(&rsdp.to_le_bytes());
    assert_eq!(read_ram(&mem, boot.boot_params_gpa, 4096), zero);

    cfg.num_cpus = 4;
    let boot = load_direct_linux_bzimage_with_acpi(&mem, &kernel, None, "console=ttyS0", &cfg).unwrap();
    check_direct_acpi(&mem, boot, &cfg);
    let prev = read_ram(&mem, 0, 1 << 20);
    cfg.num_cpus = 0;
    assert!(install_direct_boot_acpi(&mem, &cfg).is_err());
    assert!(load_direct_linux_bzimage_with_acpi(&mem, &kernel, None, "", &cfg).is_err());
    assert_eq!(read_ram(&mem, 0, 1 << 20), prev);
}

#[test]
fn direct_linux_maps_every_two_mib_frame_and_installs_flat_gdt() {
    let mem = GuestMemory::new_shm(0, 16 << 20).unwrap();
    let mut image = bzimage();
    image[0x1f1] = 0; // Default setup size
    image[0x206..0x208].copy_from_slice(&0x206u16.to_le_bytes());
    image[0x230..0x234].fill(0);
    let boot = load_direct_linux_bzimage(&mem, &image, None, "").unwrap();
    assert_eq!(boot.entry_rip, 0x10_0200);
    assert_eq!(read_ram(&mem, boot.entry_rip, 1), [0xfc]);
    assert_eq!(mem.read_u64_le(boot.boot_params_gpa + 0x218), Some(0));
    assert_eq!(boot.page_table_gpa, 0x9000);
    assert_eq!(mem.read_u64_le(boot.page_table_gpa), Some(0xa003));
    assert_eq!(mem.read_u64_le(boot.page_table_gpa + 8), Some(0));
    for gib in 0..4 {
        let directory = 0xb000 + gib * 4096;
        assert_eq!(mem.read_u64_le(0xa000 + gib * 8), Some(directory | 3));
        for n in 0..512 {
            assert_eq!(mem.read_u64_le(directory + 8 * n), Some((gib << 30) | (n << 21) | 0x83));
        }
    }
    assert_eq!(mem.read_u64_le(0xa020), Some(0));
    assert_eq!(boot.gdt_gpa, 0xf000);
    assert_eq!(mem.read_u64_le(boot.gdt_gpa + 16), Some(0x00af_9b00_0000_ffff));
    assert_eq!(mem.read_u64_le(boot.gdt_gpa + 24), Some(0x00cf_9300_0000_ffff));
}

#[test]
fn direct_linux_reserves_the_aligned_decompression_target_in_low_ram() {
    let mem = GuestMemory::new_shm(0, 16 << 20).unwrap();
    let mut image = bzimage();
    // A lower copy of the compressed image would fit, but the decompressor
    // still targets at least 12 MiB and needs another 6 MiB.
    for preferred in [12u64 << 20, u64::MAX, u64::MAX - (2 << 20) + 1] {
        image[0x258..0x260].copy_from_slice(&preferred.to_le_bytes());
        assert!(load_direct_linux_bzimage(&mem, &image, None, "").is_err());
    }

    // The aligned target is 6 MiB. Its workspace ends exactly at the default
    // test image's 12 MiB initrd ceiling, leaving no room even for one byte.
    image[0x258..0x260].copy_from_slice(&(5u64 << 20).to_le_bytes());
    assert!(load_direct_linux_bzimage(&mem, &image, Some(&[1]), "").is_err());
    image[0x234] = 0;
    assert!(load_direct_linux_bzimage(&mem, &image, None, "").is_err());
    assert_eq!(mem.read_u64_le(0x7000 + 0x200), Some(0));
    assert_eq!(mem.read_u64_le(2 << 20), Some(0));

    image[0x234] = 1;
    image[0x22c..0x230].copy_from_slice(&0x00c0_0fffu32.to_le_bytes());
    let boot = load_direct_linux_bzimage(&mem, &image, Some(&[1]), "").unwrap();
    assert_eq!(boot.entry_rip, 0x60_0200);
    assert_eq!(dword(&read_ram(&mem, boot.boot_params_gpa, 4096), 0x218), 12 << 20);
}

#[test]
fn direct_linux_rejects_bad_headers_and_overlaps_before_any_guest_writes() {
    let mem = GuestMemory::new_shm(0, 16 << 20).unwrap();
    let image = bzimage();
    let bad = |kernel: &[u8], initrd: Option<&[u8]>, cmd: &str| {
        assert!(load_direct_linux_bzimage(&mem, kernel, initrd, cmd).is_err());
    };
    for len in [0, 0x205, 0x206, PAYLOAD, PAYLOAD + 512] {
        bad(&image[..len], None, "");
    }
    for (offset, byte) in [
        (0x202, 0),
        (0x206, 5),
        (0x201, 12),
        (0x201, 0x60), // setup header ends inside init_size
        (0x236, 0),
        (0x230, 3),
        (0x232, 0), // zero kernel_alignment
        (0x262, 0), // zero init_size
        (0x263, 1),
    ] {
        let mut corrupt = image.clone();
        corrupt[offset] = byte;
        bad(&corrupt, None, "");
    }
    bad(&image, None, "bad\0cmd");
    bad(&image, None, &"x".repeat(2048));
    // Fits beyond the compressed payload, but collides with init_size.
    bad(&image, Some(&vec![1; (2 << 20) + 1]), "");
    assert_eq!(mem.read_u64_le(0x7000 + 0x200), Some(0));
    assert_eq!(mem.read_u64_le(0x40_0000), Some(0));
    assert_eq!(mem.read_u64_le(0x9000), Some(0));
    let wrong_base = GuestMemory::new_shm(1 << 30, 16 << 20).unwrap();
    assert!(load_direct_linux_bzimage(&wrong_base, &image, None, "").is_err());
}
