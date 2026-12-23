// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The firmware's flash.

use super::*;

#[test]
fn pflash_secure_nvram_rejects_all_normal_writes_and_persists_smm_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("OVMF_VARS.fd");
    let mut expected = vec![0x5a; 8192];
    fs::write(&path, &expected).unwrap();
    let flash = X86PFlash::open_nvram(&path, true).unwrap();
    assert_eq!(flash.size(), 8192);
    assert!(!flash.read_only() && flash.smm_only_writes());
    let tamper = |device: &X86PFlash| {
        with_vcpu_smm_context(0, false, || {
            let writes = [0x98, 0x90, 0x70, 0x50, 0x20, 0xd0, 0x40, 0, 0x10, 0, 0xe8, 0, 0, 0xd0, 0xff, 0xf0];
            for byte in writes {
                device.write(0x1010, 1, byte);
            }
            assert_eq!(device.rejected_non_smm_writes(), writes.len() as u64);
        });
    };
    tamper(&flash);
    assert_eq!(flash.read(0x1010, 4), 0x5a5a_5a5a);
    assert_eq!(flash.backing_arc().as_ref().as_ref(), expected);
    assert_eq!(fs::read(&path).unwrap(), expected);
    with_vcpu_smm_context(0, true, || {
        assert_eq!(flash.read(0x1010, 1), 0x5a);
        flash.write(0x55, 1, 0x98);
        assert_eq!(flash.read(0x10, 4), u64::from(u32::from_le_bytes(*b"QRY\x01")));
        assert_eq!(flash.read(0x13, 2), 1);
        assert_eq!(flash.read(0x27, 1), 13);
        assert_eq!(flash.read(0x2a, 2), 8);
        assert_eq!(flash.read(0x2c, 1), 1);
        assert_eq!(flash.read(0x2d, 2), 1); // two sectors minus one
        assert_eq!(flash.read(0x2f, 2), 16); // units of 256 bytes
        with_vcpu_smm_context(1, false, || {
            flash.write(0, 1, 0xff);
            assert_eq!(flash.read(0x10, 1), 0x5a);
        });
        assert_eq!(flash.read(0x10, 1), u64::from(b'Q'));
        flash.write(0, 1, 0xff);
        flash.write(0, 1, 0x70);
        assert_eq!(flash.read(0, 1), 0x80);
        // QemuFlashDetected clears status and writes the original byte back.
        flash.write(0, 1, 0x50);
        flash.write(0, 1, 0x70);
        assert_eq!(flash.read(0, 1), 0);
        flash.write(0, 1, 0x10);
        flash.write(0, 1, 0x5a);
        flash.write(0, 1, 0x70);
        assert_eq!(flash.read(0, 1), 0x80);
        flash.write(0, 1, 0xff);

        flash.write(0x1010, 1, 0x20);
        with_vcpu_smm_context(1, false, || flash.write(0x1010, 1, 0xd0));
        assert_eq!(fs::read(&path).unwrap(), expected);
        flash.write(0x1010, 1, 0xd0);
        expected[4096..].fill(0xff);
        assert_eq!(fs::read(&path).unwrap(), expected);
        flash.write(0x1010, 2, 0x40);
        flash.write(0x1010, 2, 0xf0ff); // even command bytes are data while programming
        flash.write(0x1011, 1, 0x10);
        flash.write(0x1011, 1, 0x3f);
        expected[0x1011] = 0x30;
        assert_eq!(fs::read(&path).unwrap(), expected);

        flash.write(0x1000, 4, 0xe8);
        assert_eq!(flash.read(0x1000, 1), 0x80);
        flash.write(0x1000, 1, 1); // two dwords
        flash.write(0x1010, 4, 0x4433_55aa);
        flash.write(0x1014, 4, 0x8877_66d0);
        assert_eq!(fs::read(&path).unwrap(), expected);
        with_vcpu_smm_context(1, false, || {
            flash.write(0x1000, 1, 0xd0);
            assert_eq!(flash.read(0x1010, 2), 0x30ff);
        });
        flash.write(0x1000, 1, 0xd0);
        assert_eq!(flash.read(0, 1), 0x80);
        flash.write(0, 1, 0xf0);
        assert_eq!(flash.read(0x1010, 4), 0x4433_10aa);
        expected[0x1010..0x1018].copy_from_slice(&0x8877_66d0_4433_10aau64.to_le_bytes());
        assert_eq!(fs::read(&path).unwrap(), expected);
    });
    assert_eq!(current_vcpu_index(), None);
    flash.flush().unwrap();
    drop(flash);
    let reloaded = X86PFlash::open_nvram(&path, true).unwrap();
    tamper(&reloaded);
    reloaded.flush().unwrap();
    assert_eq!(reloaded.backing_arc().as_ref().as_ref(), expected);
    assert_eq!(fs::read(path).unwrap(), expected);
}

#[test]
fn pflash_buffered_write_limits_and_aborted_commands_are_atomic() {
    let flash = X86PFlash::from_bytes_nvram(vec![0xff; 8192], false);
    flash.write(0, 1, 0xe8);
    flash.write(0, 1, 255);
    for i in 0..256 {
        flash.write(i, 1, i);
    }
    flash.write(0, 1, 0xd0);
    flash.write(0, 1, 0xff);
    assert_eq!(flash.read(0, 4), 0x0302_0100);
    assert_eq!(flash.read(252, 4), 0xfffe_fdfc);
    let before = flash.backing_arc();
    for command in [0x20, 0xe8] {
        flash.write(0, 1, command);
        if command == 0xe8 {
            flash.write(0, 1, 0);
            flash.write(2, 1, 0);
        }
        flash.write(0, 1, 0xff); // cancel without confirmation
    }
    flash.write(0, 1, 0xe8);
    flash.write(0, 2, 256);
    assert_ne!(flash.read(0, 1) & 0x10, 0);
    flash.write(0, 1, 0x50);
    flash.write(0, 1, 0xe8);
    flash.write(0, 1, 1);
    flash.write(255, 1, 0);
    flash.write(256, 1, 0); // crosses the 256-byte buffer boundary
    assert_ne!(flash.read(0, 1) & 0x10, 0);
    flash.write(0, 1, 0xd0);
    flash.write(0, 1, 0x20);
    flash.write(4096, 1, 0xd0); // confirmation targets a different sector
    assert_ne!(flash.read(0, 1) & 0x20, 0);
    flash.write(8191, 1, 0x40);
    flash.write(8191, 4, 0);
    flash.write(u64::MAX, 4, 0x20);
    assert_eq!(flash.read(u64::MAX, 4), 0xffff_ffff);
    assert_eq!(flash.backing_arc().as_ref().as_ref(), before.as_ref().as_ref());
}

#[test]
fn pflash_rom_mapping_is_aligned_immutable_and_independent_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("OVMF_CODE.fd");
    let image = vec![0xa5; crate::os::host_page_size()];
    fs::write(&path, &image).unwrap();
    let rom = X86PFlash::open_rom(&path).unwrap();
    assert!(rom.read_only());
    let backing = rom.backing_arc();
    let mapped = backing.as_ref().as_ref();
    assert!((mapped.as_ptr() as usize).is_multiple_of(crate::os::host_page_size()));
    assert!(Arc::ptr_eq(&backing, &rom.backing_arc()));
    rom.write(0, 1, 0x90);
    assert_eq!(rom.read(0, 4), 0x1889);
    rom.write(0, 1, 0x98);
    assert_eq!(rom.read(0x10, 1), u64::from(b'Q'));
    for (setup, confirm) in [(0x20, 0xd0), (0x40, 0)] {
        rom.write(0, 1, 0x50);
        rom.write(0, 1, setup);
        rom.write(0, 1, confirm);
        rom.write(0, 1, 0x70);
        assert_eq!(rom.read(0, 1) & 0x30, 0x30);
        rom.write(0, 1, 0xff);
        assert_eq!(rom.read(0, 1), 0xa5);
    }
    rom.flush().unwrap();
    assert_eq!(fs::read(&path).unwrap(), image);
    drop(rom);
    fs::write(&path, []).unwrap();
    assert_eq!(mapped, image);
}

#[test]
fn pflash_rejects_symlinks_nonregular_and_invalid_image_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flash.fd");
    let link = dir.path().join("symlink");
    let file = fs::File::create(&path).unwrap();
    file.set_len(4096).unwrap();
    symlink(&path, &link).unwrap();
    let invalid = |path: &std::path::Path| {
        assert!(X86PFlash::open_rom(path).is_err());
        assert!(X86PFlash::open_nvram(path, true).is_err());
    };
    invalid(&link);
    invalid(dir.path());
    for len in [0, 4095, 4097, (16 << 20) + 4096] {
        file.set_len(len).unwrap();
        invalid(&path);
    }
}
