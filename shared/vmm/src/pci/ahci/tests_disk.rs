// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A SATA disk behind the controller, as a guest's driver uses it.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::regs::*;
use super::tests_harness::{AhciHarness, DATA_BASE_P0, FB_BASE_P0, TEST_RAM_SIZE};
use crate::layout::RAM_BASE;
use crate::pci::bus::PciDevice;
use crate::storage::BlockBackend;

const READ_DMA: u8 = 0xc8;
const READ_DMA_EXT: u8 = 0x25;
const READ_SECTORS: u8 = 0x20;
const READ_VERIFY_EXT: u8 = 0x42;
const WRITE_DMA_EXT: u8 = 0x35;
const WRITE_DMA_FUA_EXT: u8 = 0x3d;
const DATA_SET_MANAGEMENT: u8 = 0x06;
const SET_MULTIPLE: u8 = 0xc6;
const SECTORS: u64 = 4096;
const FAILED: u32 = PXIS_TFES | PXIS_DHRS;

/// A disk in memory that keeps what it was asked.
#[derive(Default)]
struct Disk {
    data: Mutex<Vec<u8>>,
    asked: Mutex<Vec<String>>,
    /// What it takes until the test lets it go on, if it holds anything.
    held: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    broken: AtomicBool,
    /// The one request that fails.
    fails: Mutex<String>,
    read_only: bool,
}

impl Disk {
    fn new() -> Arc<Self> {
        let data = (0..SECTORS * 512).map(|at| (at / 512) as u8 ^ at as u8).collect();
        Arc::new(Self { data: Mutex::new(data), ..Self::default() })
    }

    fn part(&self, sector: u64, len: usize) -> Vec<u8> {
        self.data.lock().unwrap()[sector as usize * 512..][..len].to_vec()
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }

    /// The disk's next request stays under way until the second channel is written or dropped. The first
    /// says that it is.
    fn hold_next(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (reached, reaches) = mpsc::channel();
        let (go_on, goes_on) = mpsc::channel();
        *self.held.lock().unwrap() = Some((reached, goes_on));
        (reaches, go_on)
    }

    fn note(&self, what: String) -> io::Result<()> {
        self.asked.lock().unwrap().push(what.clone());
        let held = self.held.lock().unwrap().take();
        if let Some((reached, goes_on)) = held {
            let _ = reached.send(());
            let _ = goes_on.recv();
        }
        let broken = self.broken.load(Ordering::Relaxed) || *self.fails.lock().unwrap() == what;
        if broken { Err(io::Error::other("broken")) } else { Ok(()) }
    }
}

impl BlockBackend for Disk {
    fn capacity_bytes(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn serial(&self) -> &str {
        "win0"
    }
    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        self.note(format!("read {offset}"))?;
        let mut at = offset as usize;
        for &mut (to, len) in slices {
            // SAFETY: the caller's span is writable for its length, and the source is indexed.
            unsafe { self.data.lock().unwrap()[at..at + len].as_ptr().copy_to(to, len) };
            at += len;
        }
        Ok(())
    }
    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        self.note(format!("write {offset}"))?;
        let mut at = offset as usize;
        for &(from, len) in slices {
            // SAFETY: the caller's span is readable for its length, and the target is indexed.
            unsafe { self.data.lock().unwrap()[at..at + len].as_mut_ptr().copy_from(from, len) };
            at += len;
        }
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.note("flush".into())
    }
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.note(format!("discard {offset} {len}"))
    }
    fn write_zeroes(&self, _offset: u64, _len: u64, _unmap: bool) -> io::Result<()> {
        unreachable!("no ATA command asks for it")
    }
}

fn started(disk: &Arc<Disk>) -> AhciHarness {
    let harness = AhciHarness::with_disk(disk.clone());
    harness.start_port(0, true);
    harness
}

fn command(command: u8, lba: u64, count: u16) -> [u8; 20] {
    let mut fis = [0; 20];
    let (lba, count) = (lba.to_le_bytes(), count.to_le_bytes());
    fis[..3].copy_from_slice(&[FIS_TYPE_REG_H2D, H2D_FLAG_CMD, command]);
    fis[4..7].copy_from_slice(&lba[..3]);
    fis[7] = 0x40;
    fis[8..11].copy_from_slice(&lba[3..6]);
    fis[12..14].copy_from_slice(&count);
    fis
}

fn feature(command: u8, feature: u8, count: u16) -> [u8; 20] {
    let mut fis = self::command(command, 0, count);
    fis[3] = feature;
    fis
}

fn word(page: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([page[at * 2], page[at * 2 + 1]])
}

#[test]
fn a_disk_shows_itself_as_one_and_not_as_a_drive_for_discs() {
    let harness = started(&Disk::new());
    assert_eq!(harness.read32(AhciHarness::port_off(0, PORT_SIG)), PXSIG_ATA);
    let mut fis = [0; 20];
    harness.mem.read_bytes(FB_BASE_P0 + RX_FIS_D2H_REG_OFF, &mut fis).unwrap();
    assert_eq!((&fis[4..7], fis[12]), (&[1, 0, 0][..], 1), "the signature of an ATA device");

    let whole = [(DATA_BASE_P0, 512, true)];
    let (is, tfd, moved) = harness.submit_cmd(0, 0, &command(ATA_CMD_IDENTIFY, 0, 0), None, &whole);
    assert_eq!((is & PXIS_TFES, tfd, moved), (0, PXTFD_READY, 512));
    assert_ne!(is & PXIS_PSS, 0);
    let mut page = [0; 512];
    harness.mem.read_bytes(DATA_BASE_P0, &mut page).unwrap();
    assert_eq!(word(&page, 0), 0x0040);
    let sectors = [word(&page, 60), word(&page, 61), word(&page, 100), word(&page, 101)];
    assert_eq!(sectors, [SECTORS as u16, 0, SECTORS as u16, 0]);
    assert_eq!(&page[20..24], b"iw0n", "the serial, two letters to a word");
    assert_eq!(word(&page, 106), 0x6003, "eight sectors to a physical one");
    assert_eq!((word(&page, 75), word(&page, 76) & 0x100), (0, 0), "no command queuing");
    assert_eq!(page.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)), 0, "its checksum");
    assert_eq!(harness.read32(REG_CAP) & (1 << 30), 0);

    let (is, tfd, _) = harness.submit_cmd(0, 1, &command(ATA_CMD_IDENTIFY_PACKET, 0, 0), None, &whole);
    assert_eq!((is & FAILED, tfd >> 8), (FAILED, u32::from(ATA_ERR_ABRT)));

    harness.write32(REG_GHC, GHC_AE | GHC_HR);
    assert_eq!(harness.read32(AhciHarness::port_off(0, PORT_SIG)), PXSIG_ATA, "after a reset too");
}

/// More than one chunk of the worker's, over pieces of memory that end inside a sector.
#[test]
fn what_the_guest_writes_is_on_the_disk_and_reads_back() {
    let disk = Disk::new();
    let harness = started(&disk);
    let len = 300 * 512;
    let written: Vec<u8> = (0..len).map(|at| (at % 253) as u8).collect();
    let (first, second) = (DATA_BASE_P0, DATA_BASE_P0 + 0x10_0000);
    harness.mem.write_bytes(first, &written[..1000]).unwrap();
    harness.mem.write_bytes(second, &written[1000..]).unwrap();
    let pieces = [(first, 1000, false), (second, len - 1000, true)];
    let (is, tfd, moved) = harness.submit_cmd(0, 3, &command(WRITE_DMA_EXT, 77, 300), None, &pieces);
    assert_eq!((is & PXIS_TFES, tfd, moved as usize), (0, PXTFD_READY, len));
    assert_eq!(is & (PXIS_DHRS | PXIS_DPS), PXIS_DHRS | PXIS_DPS);
    assert_eq!(disk.part(77, len), written);
    assert_eq!(disk.part(76, 512)[0], 76, "the sector before is as it was");

    for (read, sectors) in [(READ_DMA_EXT, 300usize), (READ_DMA, 255), (READ_SECTORS, 2)] {
        let to = DATA_BASE_P0 + 0x20_0000;
        let len = sectors * 512;
        let fis = command(read, 77, sectors as u16);
        let (is, _, moved) = harness.submit_cmd(0, 0, &fis, None, &[(to, len, false)]);
        assert_eq!((is & PXIS_TFES, moved as usize), (0, len));
        assert_eq!(is & PXIS_PSS != 0, read == READ_SECTORS);
        let mut back = vec![0; len];
        harness.mem.read_bytes(to, &mut back).unwrap();
        assert_eq!(back, written[..len]);
    }
    let (read, wrote) = harness.ahci.disk_bytes().unwrap();
    assert_eq!((read, wrote as usize), ((300 + 255 + 2) * 512, len));
}

#[test]
fn a_command_past_the_end_or_past_its_memory_touches_nothing() {
    let disk = Disk::new();
    let harness = started(&disk);
    let page = [(DATA_BASE_P0, 4096, false)];
    let not_found = |fis: &[u8; 20]| {
        let (is, tfd, moved) = harness.submit_cmd(0, 0, fis, None, &page);
        assert_eq!((is & FAILED, tfd >> 8, moved), (FAILED, 0x10, 0));
    };
    not_found(&command(WRITE_DMA_EXT, SECTORS - 7, 8));
    not_found(&command(READ_DMA_EXT, (1 << 48) - 1, 8));
    not_found(&command(READ_VERIFY_EXT, SECTORS, 1));
    // No sectors at all is the most of them, which this disk doesn't have, and neither is there the memory.
    not_found(&command(WRITE_DMA_EXT, 0, 0));
    let (is, _, moved) = harness.submit_cmd(0, 0, &command(WRITE_DMA_EXT, 0, 9), None, &page);
    assert_eq!((is & (PXIS_HBDS | PXIS_TFES), moved), (PXIS_HBDS | PXIS_TFES, 0));
    assert_eq!(disk.asked(), Vec::<String>::new());

    // Memory the guest doesn't have. What was there of the disk's stays.
    let outside = [(RAM_BASE + TEST_RAM_SIZE as u64, 512, false)];
    let (is, ..) = harness.submit_cmd(0, 0, &command(WRITE_DMA_EXT, 5, 1), None, &outside);
    assert_ne!(is & PXIS_HBDS, 0);
    assert_eq!(disk.asked(), Vec::<String>::new());
    let (is, ..) = harness.submit_cmd(0, 0, &command(READ_VERIFY_EXT, SECTORS - 1, 1), None, &[]);
    assert_eq!(is & PXIS_TFES, 0, "and the disk goes on");
}

#[test]
fn what_the_guest_was_told_is_kept_reaches_the_hosts_disk() {
    let disk = Disk::new();
    let harness = started(&disk);
    let sector = [(DATA_BASE_P0, 512, false)];
    let run = |fis: &[u8; 20], memory: &[(u64, usize, bool)]| {
        let (is, ..) = harness.submit_cmd(0, 0, fis, None, memory);
        (is & PXIS_TFES == 0, disk.asked())
    };
    let ok = |asked: &[&str]| (true, asked.iter().map(|what| (*what).to_owned()).collect::<Vec<_>>());
    assert_eq!(run(&command(WRITE_DMA_EXT, 1, 1), &sector), ok(&["write 512"]));
    assert_eq!(run(&command(ATA_CMD_FLUSH_CACHE_EXT, 0, 0), &[]), ok(&["flush"]));
    assert_eq!(run(&command(WRITE_DMA_FUA_EXT, 1, 1), &sector), ok(&["write 512", "flush"]));
    assert_eq!(run(&feature(ATA_CMD_SET_FEATURES, 0x82, 0), &[]), ok(&["flush"]), "the cache goes off");
    assert_eq!(run(&command(WRITE_DMA_EXT, 1, 1), &sector), ok(&["write 512", "flush"]));
    assert_eq!(run(&feature(ATA_CMD_SET_FEATURES, 0x02, 0), &[]), ok(&[]));
    assert_eq!(run(&command(WRITE_DMA_EXT, 1, 1), &sector), ok(&["write 512"]));
    assert_eq!(run(&command(ATA_CMD_STANDBY_IMMEDIATE, 0, 0), &[]), ok(&["flush"]));
    assert_eq!(run(&command(SET_MULTIPLE, 0, 16), &[]), ok(&[]));
    assert!(!run(&command(SET_MULTIPLE, 0, 3), &[]).0);
    assert!(!run(&feature(ATA_CMD_SET_FEATURES, 0x77, 0), &[]).0);

    disk.broken.store(true, Ordering::Relaxed);
    for fis in [command(WRITE_DMA_EXT, 1, 1), command(READ_DMA_EXT, 1, 1), command(ATA_CMD_FLUSH_CACHE, 0, 0)]
    {
        assert!(!run(&fis, &sector).0, "a disk that fails is never said to have done it");
    }
    assert!(harness.ahci.sync_disk(Duration::from_secs(5)).is_err());
    disk.broken.store(false, Ordering::Relaxed);
    disk.asked();
    assert_eq!(run(&command(READ_DMA_EXT, 1, 1), &sector), ok(&["read 512"]));
}

#[test]
fn freed_ranges_are_discarded_and_one_past_the_end_is_refused() {
    let disk = Disk::new();
    let harness = started(&disk);
    let trim = |entries: &[(u64, u64)]| {
        let mut list = [0; 512];
        for (slot, (lba, count)) in list.chunks_mut(8).zip(entries) {
            slot.copy_from_slice(&(lba | (count << 48)).to_le_bytes());
        }
        harness.mem.write_bytes(DATA_BASE_P0, &list).unwrap();
        let fis = feature(DATA_SET_MANAGEMENT, 1, 1);
        let (is, ..) = harness.submit_cmd(0, 0, &fis, None, &[(DATA_BASE_P0, 512, false)]);
        (is & PXIS_TFES == 0, disk.asked())
    };
    assert_eq!(
        trim(&[(8, 16), (0, 0), (100, 1)]),
        (true, vec!["discard 4096 8192".into(), "discard 51200 512".into()])
    );
    assert_eq!(trim(&[(SECTORS - 1, 2)]), (false, vec![]));
    let too_many = feature(DATA_SET_MANAGEMENT, 1, 9);
    let (is, ..) = harness.submit_cmd(0, 0, &too_many, None, &[(DATA_BASE_P0, 9 * 512, false)]);
    assert_ne!(is & PXIS_TFES, 0);
}

#[test]
fn a_disk_that_is_only_read_refuses_every_write() {
    let disk = Arc::new(Disk { data: Mutex::new(vec![7; 8192]), read_only: true, ..Disk::default() });
    let harness = started(&disk);
    let sector = [(DATA_BASE_P0, 512, false)];
    for fis in [command(WRITE_DMA_EXT, 0, 1), feature(DATA_SET_MANAGEMENT, 1, 1)] {
        assert_eq!(harness.submit_cmd(0, 0, &fis, None, &sector).0 & FAILED, FAILED);
    }
    assert_eq!(harness.submit_cmd(0, 0, &command(READ_DMA_EXT, 0, 1), None, &sector).0 & PXIS_TFES, 0);
    assert_eq!(disk.asked(), ["read 0"]);
}

/// A guest that restarts resets the port with a write under way. The write must not come after one of the
/// next guest's, and a pause must not say the disk is quiet before it is.
#[test]
fn a_write_that_a_reset_took_back_is_over_before_the_next_one_starts() {
    let disk = Disk::new();
    let harness = started(&disk);
    let (reached, reaches) = mpsc::channel();
    let (go_on, goes_on) = mpsc::channel::<()>();
    let goes_on = Mutex::new(goes_on);
    harness.ahci.set_read_hook(Some(Arc::new(move || {
        let _ = reached.send(());
        let _ = goes_on.lock().unwrap().recv();
    })));
    harness.mem.write_bytes(DATA_BASE_P0, &[0xaa; 512]).unwrap();
    let sector = [(DATA_BASE_P0, 512, false)];
    harness.submit_cmd_nowait(0, 0, &command(WRITE_DMA_EXT, 9, 1), None, &sector);
    reaches.recv_timeout(Duration::from_secs(5)).unwrap();
    let why = harness.ahci.wait_quiet(Duration::from_millis(20)).unwrap_err();
    assert!(why.contains("a request of the disk"), "{why}");

    harness.ahci.reset();
    harness.start_port(0, true);
    harness.mem.write_bytes(DATA_BASE_P0, &[0xbb; 512]).unwrap();
    harness.submit_cmd_nowait(0, 0, &command(WRITE_DMA_EXT, 9, 1), None, &sector);
    harness.ahci.set_read_hook(None);
    go_on.send(()).unwrap();
    harness.wait_slot_done(0, 0);
    harness.ahci.sync_disk(Duration::from_secs(5)).unwrap();
    assert_eq!(disk.part(9, 512), [0xbb; 512]);
    assert_eq!(disk.asked(), ["write 4608", "flush"]);
}

/// The ways a guest takes a command back that is under way.
fn take_back(harness: &AhciHarness, way: &str) {
    let control = AhciHarness::port_off(0, PORT_SCTL);
    match way {
        "stop" => harness.stop_port(0),
        "port reset" => {
            harness.write32(control, PXSCTL_DET_COMRESET);
            harness.write32(control, 0);
        }
        _ => harness.write32(REG_GHC, GHC_AE | GHC_HR),
    }
    assert_eq!(harness.read32(AhciHarness::port_off(0, PORT_CI)), 0, "{way}");
}

#[test]
fn a_read_that_was_taken_back_leaves_the_memory_alone_that_the_guest_uses_again() {
    for way in ["stop", "port reset", "controller reset"] {
        let disk = Disk::new();
        let harness = started(&disk);
        let (reached, go_on) = disk.hold_next();
        let whole = [(DATA_BASE_P0, 4096, false)];
        harness.submit_cmd_nowait(0, 0, &command(READ_DMA_EXT, 9, 8), None, &whole);
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        take_back(&harness, way);
        harness.mem.write_bytes(DATA_BASE_P0, &[0x5a; 4096]).unwrap();
        go_on.send(()).unwrap();
        harness.ahci.wait_quiet(Duration::from_secs(5)).unwrap();
        let mut now = [0; 4096];
        harness.mem.read_bytes(DATA_BASE_P0, &mut now).unwrap();
        assert!(now == [0x5a; 4096], "{way}: the disk wrote into memory it had given back");
    }
}

/// What the guest puts in the memory afterwards is neither data for the disk nor a list of what to discard.
#[test]
fn a_write_or_a_discard_that_was_taken_back_goes_no_further() {
    let disk = Disk::new();
    let harness = started(&disk);
    let (chunk, len) = (STREAM_CHUNK_BYTES, 2 * STREAM_CHUNK_BYTES);
    harness.mem.write_bytes(DATA_BASE_P0, &vec![0xaa; len]).unwrap();
    let after = disk.part((chunk / 512) as u64, chunk);
    let (reached, go_on) = disk.hold_next();
    let write = command(WRITE_DMA_EXT, 0, (len / 512) as u16);
    harness.submit_cmd_nowait(0, 0, &write, None, &[(DATA_BASE_P0, len, false)]);
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    take_back(&harness, "stop");
    harness.mem.write_bytes(DATA_BASE_P0, &vec![0xbb; len]).unwrap();
    go_on.send(()).unwrap();
    harness.ahci.wait_quiet(Duration::from_secs(5)).unwrap();
    assert!(disk.part(0, chunk) == vec![0xaa; chunk] && disk.part((chunk / 512) as u64, chunk) == after);
    assert_eq!(disk.asked(), ["write 0"]);

    harness.start_port(0, true);
    let list: Vec<u8> = [8u64 | 8 << 48, 64 | 8 << 48].iter().flat_map(|entry| entry.to_le_bytes()).collect();
    harness.mem.write_bytes(DATA_BASE_P0, &[0; 512]).unwrap();
    harness.mem.write_bytes(DATA_BASE_P0, &list).unwrap();
    let (reached, go_on) = disk.hold_next();
    let trim = feature(DATA_SET_MANAGEMENT, 1, 1);
    harness.submit_cmd_nowait(0, 0, &trim, None, &[(DATA_BASE_P0, 512, false)]);
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    take_back(&harness, "stop");
    go_on.send(()).unwrap();
    harness.ahci.wait_quiet(Duration::from_secs(5)).unwrap();
    assert_eq!(disk.asked(), ["discard 4096 4096"]);
}

/// A driver finds the command that failed by the port's registers, and gives the ones after it again.
#[test]
fn an_error_halts_the_port_until_the_guest_starts_it_again() {
    let [ci, is, tfd, cmd] = [PORT_CI, PORT_IS, PORT_TFD, PORT_CMD].map(|reg| AhciHarness::port_off(0, reg));
    let sector = [(DATA_BASE_P0, 512, false)];
    let past_the_end = command(WRITE_DMA_EXT, SECTORS, 1);
    // One fails on the worker, the other before it gets there.
    for (failing, error) in [(command(WRITE_DMA_EXT, 2, 1), ATA_ERR_ABRT), (past_the_end, 0x10)] {
        let disk = Disk::new();
        let harness = started(&disk);
        harness.stage_cmd_slot(0, 0, &command(READ_DMA_EXT, 1, 1), None, &sector);
        harness.stage_cmd_slot(0, 1, &failing, None, &sector);
        harness.stage_cmd_slot(0, 2, &command(WRITE_DMA_EXT, 3, 1), None, &sector);
        let (reached, go_on) = disk.hold_next();
        harness.write32(ci, 0b111);
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        *disk.fails.lock().unwrap() = "write 1024".into();
        go_on.send(()).unwrap();
        harness.wait_slot_ended(0, 1);
        harness.ahci.wait_quiet(Duration::from_secs(5)).unwrap();
        let halted = || {
            assert_eq!(harness.read32(ci) & 0b111, 0b110, "the one that failed and the one after it");
            assert_eq!(harness.read32(tfd) >> 8, u32::from(error));
            assert_eq!((harness.read32(cmd) & PXCMD_CCS_MASK) >> PXCMD_CCS_SHIFT, 1);
        };
        halted();
        harness.write32(is, u32::MAX);
        harness.write32(ci, 0b1000);
        halted();
        assert!(!disk.asked().contains(&"write 1536".into()));

        // The machine can be paused and ended like this.
        let asked = Instant::now();
        harness.ahci.sync_disk(Duration::from_secs(5)).unwrap();
        assert!(asked.elapsed() < Duration::from_secs(5));

        harness.stop_port(0);
        assert_eq!(harness.read32(ci), 0);
        harness.start_port(0, true);
        harness.submit_cmd_nowait(0, 2, &command(WRITE_DMA_EXT, 3, 1), None, &sector);
        harness.wait_slot_done(0, 2);
        assert_eq!((harness.read32(is) & PXIS_TFES, harness.read32(tfd)), (0, PXTFD_READY));
        assert_eq!(disk.asked(), ["flush", "write 1536"]);

        harness.submit_cmd_nowait(0, 0, &command(READ_DMA_EXT, SECTORS, 1), None, &sector);
        assert_eq!(harness.read32(ci), 1);
        harness.ahci.reset();
        harness.start_port(0, true);
        harness.submit_cmd_nowait(0, 0, &command(READ_DMA_EXT, 0, 1), None, &sector);
        harness.wait_slot_done(0, 0);
    }
}

/// What Windows and Linux give a disk for a megabyte of memory that is in single pages and starts inside one.
#[test]
fn a_megabyte_in_single_pages_is_one_command() {
    let disk = Disk::new();
    let harness = started(&disk);
    let page = 4096;
    let mut pieces = vec![(DATA_BASE_P0 + page / 2, 2048, false)];
    pieces.extend((1..256).map(|at| (DATA_BASE_P0 + 2 * at * page, 4096, false)));
    pieces.push((DATA_BASE_P0 + 2 * 256 * page, 2048, false));
    let (is, _, moved) = harness.submit_cmd(0, 0, &command(READ_DMA_EXT, 7, 2048), None, &pieces);
    assert_eq!((is & PXIS_TFES, moved), (0, 1 << 20));
    let mut back = Vec::new();
    for (at, len, _) in pieces {
        let mut piece = vec![0; len];
        harness.mem.read_bytes(at, &mut piece).unwrap();
        back.extend(piece);
    }
    assert!(back == disk.part(7, 1 << 20));
}

/// The host's disk may take longer for one command than a pause waits, and what the guest wrote before is
/// lost with the PC's power until it is flushed.
#[test]
fn the_end_of_the_machine_flushes_a_disk_however_long_it_takes() {
    let disk = Disk::new();
    let harness = started(&disk);
    let sector = [(DATA_BASE_P0, 512, false)];
    let (reached, go_on) = disk.hold_next();
    harness.submit_cmd_nowait(0, 0, &command(READ_DMA_EXT, 1, 1), None, &sector);
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    harness.ahci.reset();
    // What a pause does, once the command has been under way for longer than that waits.
    assert!(harness.ahci.sync_disk(Duration::from_millis(10)).is_err());
    assert_eq!(disk.asked(), ["read 512"]);
    std::thread::scope(|scope| {
        // Dropped with a check that fails, or the scope would wait for good.
        let go_on = go_on;
        let ends = scope.spawn(|| harness.ahci.shutdown_disk());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!ends.is_finished() && disk.asked().is_empty(), "flushed with a command under way");
        go_on.send(()).unwrap();
    });
    assert_eq!(disk.asked(), ["flush"]);

    // A disk that breaks is no reason not to end.
    disk.broken.store(true, Ordering::Relaxed);
    harness.ahci.shutdown_disk();
}

#[test]
#[cfg(target_os = "linux")]
fn the_end_of_the_machine_waits_for_a_slow_disk_and_not_for_a_dead_one() {
    let disk = Disk::new();
    let harness = started(&disk);
    let (reached, go_on) = disk.hold_next();
    let sector = [(DATA_BASE_P0, 512, false)];
    harness.submit_cmd_nowait(0, 0, &command(READ_DMA_EXT, 1, 1), None, &sector);
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    let ahci = Arc::clone(&harness.ahci);
    crate::storage::last_saves::tests::a_dead_disk_is_given_up_and_a_slow_one_is_saved(
        move || ahci.shutdown_disk(),
        || go_on.send(()).unwrap(),
    );
    assert_eq!(disk.asked(), ["read 512", "flush"]);
}

#[test]
fn the_last_flush_waits_for_a_command_that_runs_on_a_vcpu() {
    let disk = Disk::new();
    let harness = started(&disk);
    let shared = &harness.ahci.shared;
    // As when the host has no thread left for a worker.
    *shared.running.lock().unwrap() += 1;
    let flushed_early = std::thread::scope(|scope| {
        scope.spawn(|| harness.ahci.shutdown_disk());
        std::thread::sleep(Duration::from_millis(50));
        let early = disk.asked();
        *shared.running.lock().unwrap() -= 1;
        shared.running_cv.notify_all();
        early
    });
    assert!(flushed_early.is_empty(), "{flushed_early:?}");
    assert_eq!(disk.asked(), ["flush"]);
}

#[test]
fn a_pause_that_waits_for_a_disk_ends_with_the_machine() {
    let disk = Disk::new();
    let harness = started(&disk);
    let (reached, go_on) = disk.hold_next();
    // Two pieces, so that it ends between them and its command never does.
    let length = 2 * STREAM_CHUNK_BYTES;
    let read = command(READ_DMA_EXT, 0, (length / 512) as u16);
    harness.submit_cmd_nowait(0, 0, &read, None, &[(DATA_BASE_P0, length, false)]);
    reached.recv_timeout(Duration::from_secs(5)).unwrap();
    let asked = Instant::now();
    std::thread::scope(|scope| {
        let go_on = go_on;
        let pause = scope.spawn(|| harness.ahci.sync_disk(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(20));
        scope.spawn(|| harness.ahci.shutdown_disk());
        std::thread::sleep(Duration::from_millis(20));
        go_on.send(()).unwrap();
        assert_eq!(pause.join().unwrap().unwrap_err().kind(), io::ErrorKind::Interrupted);
    });
    assert!(asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());
    assert_eq!(disk.asked(), ["read 0", "flush"]);
}
