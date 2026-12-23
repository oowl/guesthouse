// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What waits for the disk of an NVMe controller, and what doesn't.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::regs::*;
use super::tests::{ACQ_GPA, IO_SQ1_GPA, NvmeTestHarness, RD_DATA_BASE, WR_DATA_BASE};
use super::tests_perf::create_io_q1;
use crate::pci::bus::PciDevice;
use crate::storage::held_disk::{HeldDisk, SOON, until};

const QUEUE: u16 = 64;

fn controller(disk: &Arc<HeldDisk>) -> NvmeTestHarness {
    let mut h = NvmeTestHarness::with_backend(4, Arc::clone(disk) as _);
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);
    h
}

/// Gives the controller its `nth` command, one alone.
fn give(h: &NvmeTestHarness, nth: u16, opcode: u8, gpa: u64) {
    h.write_sqe(IO_SQ1_GPA, nth % QUEUE, opcode, nth, 1, gpa, 0, 0, 0, 7, 0);
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from((nth + 1) % QUEUE));
}

#[test]
fn a_pause_flushes_the_disk_after_the_write_it_is_at() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    thread::scope(|scope| {
        let hold = disk.hold();
        give(&h, 0, IO_WRITE, WR_DATA_BASE);
        disk.wait_asked(1);
        let pause = scope.spawn(|| h.nvme.sync(SOON));
        thread::sleep(Duration::from_millis(50));
        assert!(disk.flushes.lock().unwrap().is_empty(), "flushed with a write under way");
        drop(hold);
        pause.join().unwrap().unwrap();
    });
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);
}

#[test]
fn a_pause_waits_for_a_write_the_controller_has_not_even_looked_at() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    // Never more than fit in the completion queue, which nobody reads here.
    for nth in 0..QUEUE - 2 {
        give(&h, nth, IO_WRITE, WR_DATA_BASE);
        h.nvme.sync(SOON).unwrap();
        assert_eq!(disk.flushes.lock().unwrap().last(), Some(&(u32::from(nth) + 1)));
    }
}

#[test]
fn a_pause_does_not_wait_for_a_guest_that_leaves_its_completion_queue_full() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let room = QUEUE - 1;
    for nth in 0..room {
        give(&h, nth, IO_WRITE, WR_DATA_BASE);
        until("the write has not ended", || disk.written.load(Ordering::Acquire) == u32::from(nth) + 1);
    }
    // One write goes on to the disk and finds no room for its completion, and the next is not begun.
    give(&h, room, IO_WRITE, WR_DATA_BASE);
    h.nvme.sync(SOON).unwrap();
    assert_eq!(disk.flushes.lock().unwrap().last(), Some(&u32::from(QUEUE)));
}

#[test]
fn a_restart_does_not_wait_for_a_dead_disk_and_no_guest_starts_before_it_has_answered() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let hold = disk.hold();
    give(&h, 0, IO_READ, RD_DATA_BASE);
    disk.wait_asked(1);
    h.bus.reset_all();
    let why = h.bus.wait_quiet(Duration::from_millis(10)).unwrap_err();
    assert!(why.contains("GH-TEST-001 has not ended"), "{why}");
    assert!(!h.nvme.is_quiet(), "a pause must not take the disk for flushed");
    drop(hold);
    h.bus.wait_quiet(SOON).unwrap();
    assert!(h.nvme.is_quiet());
    for register in [REG_CC, REG_CSTS, REG_AQA, REG_ASQ] {
        assert_eq!(h.nvme.bar_read(0, register, 4), 0, "register {register:#x}");
    }
}

#[test]
fn a_controller_says_that_it_is_off_only_after_its_last_request() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let enabled = h.reg_read(REG_CC, 4);
    thread::scope(|scope| {
        let hold = disk.hold();
        give(&h, 0, IO_READ, RD_DATA_BASE);
        disk.wait_asked(1);
        scope.spawn(|| h.reg_write(REG_CC, 4, enabled & !u64::from(CC_EN)));
        until("nobody turns it off", || h.reg_read(REG_CC, 4) != enabled);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY), "off, and it still writes to guest memory");
        drop(hold);
    });
    assert_eq!(h.reg_read(REG_CSTS, 4), 0);
}

/// A guest's firmware can close memory a queue is in, as that of its system management mode.
#[test]
fn a_pause_does_not_wait_for_a_queue_whose_commands_cannot_be_read_any_more() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = controller(&disk);
    give(&h, 0, IO_WRITE, WR_DATA_BASE);
    disk.wait_asked(1);
    h.write_sqe(IO_SQ1_GPA, 1, IO_WRITE, 1, 1, WR_DATA_BASE, 0, 0, 0, 7, 0);
    h.mem.set_smm_dma_exclusions(false, Some((IO_SQ1_GPA, 4096)));
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 2);
    h.nvme.sync(SOON).unwrap();
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);

    h.mem.set_smm_dma_exclusions(false, None);
    h.reg_write(REG_CC, 4, 0);
    h.mem.write_bytes(ACQ_GPA, &[0; 4096]).unwrap();
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);
    give(&h, 0, IO_WRITE, WR_DATA_BASE);
    h.nvme.sync(SOON).unwrap();
    assert_eq!(*disk.flushes.lock().unwrap(), [1, 2]);
}
