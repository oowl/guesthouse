// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What waits for the disk of a virtio-blk device, and what doesn't.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::tests_perf::{BlkTestHarness, DATA_BASE, Q0_AVAIL};
use super::*;
use crate::storage::held_disk::{HeldDisk, SOON};

const A_WRITE: Option<(u64, u32, bool)> = Some((DATA_BASE, 4096, false));

pub(crate) fn blk_with_a_write_under_way(disk: &Arc<HeldDisk>) -> Arc<VirtioBlkDevice> {
    let mut h = BlkTestHarness::new(Arc::clone(disk) as _);
    h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
    h.kick();
    disk.wait_asked(1);
    h.blk
}

#[test]
fn a_pause_flushes_the_disk_after_the_write_it_is_at() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    thread::scope(|scope| {
        let hold = disk.hold();
        h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
        h.kick();
        disk.wait_asked(1);
        let pause = scope.spawn(|| h.blk.flush_sync(SOON));
        thread::sleep(Duration::from_millis(50));
        assert!(disk.flushes.lock().unwrap().is_empty(), "flushed with a write under way");
        drop(hold);
        pause.join().unwrap().unwrap();
    });
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);
}

#[test]
fn a_pause_waits_for_a_write_the_device_has_not_even_looked_at() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    for nth in 1..=60 {
        h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
        h.kick();
        h.blk.flush_sync(SOON).unwrap();
        assert_eq!(disk.flushes.lock().unwrap().last(), Some(&nth));
        h.wait_used_delta(1);
    }
}

#[test]
fn a_restart_does_not_wait_for_a_dead_disk_and_no_guest_starts_before_it_has_answered() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    let hold = disk.hold();
    h.queue_req(VIRTIO_BLK_T_IN, 0, Some((DATA_BASE, 4096, true)));
    h.kick();
    disk.wait_asked(1);
    h.bus.reset_all();
    let why = h.bus.wait_quiet(Duration::from_millis(10)).unwrap_err();
    assert!(why.contains("disk held0 has not ended"), "{why}");
    assert!(h.blk.flush_sync(Duration::ZERO).is_err(), "a pause must not take the disk for flushed");
    drop(hold);
    h.bus.wait_quiet(SOON).unwrap();
    assert!(h.blk.workers.lock().unwrap().is_none());
}

#[test]
fn a_pause_does_not_wait_for_a_ring_with_an_entry_that_cannot_be_read() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    // Its index is the last of the guest's memory, and its entries come after it.
    let ring = h.mem.base_ipa() + h.mem.size() as u64 - 4;
    h.activate(ring);
    h.mem.write_bytes(ring + 2, &1u16.to_le_bytes()).unwrap();
    h.bus.mmio64_device().write(h.bar4_rel + 0x1000, 2, 0);
    h.blk.flush_sync(SOON).unwrap();
    assert_eq!(*disk.flushes.lock().unwrap(), [0]);

    h.activate(Q0_AVAIL);
    h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
    h.kick();
    h.wait_used_delta(1);
}
