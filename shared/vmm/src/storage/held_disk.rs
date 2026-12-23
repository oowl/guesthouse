// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! For tests: a disk whose storage doesn't answer until it is told to.

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::BlockBackend;

/// How long a test waits for what must come.
pub(crate) const SOON: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Held {
    #[default]
    Nothing,
    Requests,
    Flushes,
}

#[derive(Default)]
pub(crate) struct HeldDisk {
    held: Mutex<Held>,
    answer: Condvar,
    asked: AtomicU32,
    pub(crate) written: AtomicU32,
    /// How many writes had ended when each flush was asked for.
    pub(crate) flushes: Mutex<Vec<u32>>,
}

/// The disk answers when this goes, also with a check that fails, or its device would wait for good.
pub(crate) struct Hold(Arc<HeldDisk>);

impl Drop for Hold {
    fn drop(&mut self) {
        *self.0.held.lock().unwrap_or_else(|e| e.into_inner()) = Held::Nothing;
        self.0.answer.notify_all();
    }
}

impl HeldDisk {
    /// Reads and writes.
    pub(crate) fn hold(self: &Arc<Self>) -> Hold {
        *self.held.lock().unwrap() = Held::Requests;
        Hold(Arc::clone(self))
    }

    pub(crate) fn hold_flushes(self: &Arc<Self>) -> Hold {
        *self.held.lock().unwrap() = Held::Flushes;
        Hold(Arc::clone(self))
    }

    /// Until the device has asked for its `count`th read or write.
    pub(crate) fn wait_asked(&self, count: u32) {
        until("the disk was not asked", || self.asked.load(Ordering::Acquire) >= count);
    }

    fn request(&self) {
        self.asked.fetch_add(1, Ordering::AcqRel);
        self.wait_while(Held::Requests);
    }

    fn wait_while(&self, this: Held) {
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.answer.wait_while(held, |held| *held == this).unwrap_or_else(|e| e.into_inner()));
    }
}

pub(crate) fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + SOON;
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(1));
    }
}

impl BlockBackend for HeldDisk {
    fn capacity_bytes(&self) -> u64 {
        4 << 20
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
        false
    }
    fn serial(&self) -> &str {
        "held0"
    }
    unsafe fn readv(&self, _offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        self.request();
        for &(ptr, len) in slices.iter() {
            // SAFETY: the caller has checked that `len` bytes at `ptr` are the guest's.
            unsafe { ptr.write_bytes(0x5a, len) };
        }
        Ok(())
    }
    unsafe fn writev(&self, _offset: u64, _slices: &[(*const u8, usize)]) -> io::Result<()> {
        self.request();
        self.written.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.flushes.lock().unwrap().push(self.written.load(Ordering::Acquire));
        self.wait_while(Held::Flushes);
        Ok(())
    }
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
    fn write_zeroes(&self, _offset: u64, _len: u64, _unmap: bool) -> io::Result<()> {
        Ok(())
    }
}
