// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Q35 byte-wide Intel CFI flash. The code bank can be mapped directly as a
//! KVM read-only slot. The variables bank handles all accesses through MMIO.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::smm::current_vcpu_in_smm;
use crate::os::sync_file_barrier;
use crate::traits::MmioDevice;

const SECTOR_SIZE: usize = 4096;
const BUFFER_SIZE: usize = 256;
const MAX_IMAGE_SIZE: u64 = 16 << 20;
const READY: u8 = 0x80;
const ERASE_ERROR: u8 = 0x20;
const PROGRAM_ERROR: u8 = 0x10;

fn open_image(path: &Path, writable: bool) -> io::Result<(File, usize)> {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || !(1..=MAX_IMAGE_SIZE).contains(&meta.len())
        || !meta.len().is_multiple_of(SECTOR_SIZE as u64)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "OVMF flash must be a nonempty regular file of whole 4 KiB sectors, at most 16 MiB",
        ));
    }
    Ok((file, meta.len() as usize))
}

/// Immutable page-aligned backing buffer for read-only `pflash0` ROM KVM slot mapping.
pub struct X86PFlashBacking {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the anonymous mapping is exclusively owned, initialized and protected
// read-only before publication, and remains mapped for the owner's lifetime.
unsafe impl Send for X86PFlashBacking {}
unsafe impl Sync for X86PFlashBacking {}

impl X86PFlashBacking {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self::from_slice(&bytes)
    }

    fn from_slice(bytes: &[u8]) -> Self {
        Self::load(bytes, bytes.len()).expect("allocate page-aligned flash backing")
    }

    fn load(mut source: impl Read, len: usize) -> io::Result<Self> {
        // SAFETY: private anonymous mapping, independent of subsequent file truncation.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len.max(1),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(ptr) = NonNull::new(raw.cast::<u8>()) else {
            // SAFETY: a successful mapping at address zero cannot back a Rust slice.
            unsafe { libc::munmap(raw, len.max(1)) };
            return Err(io::Error::other("null flash mapping"));
        };
        let backing = Self { ptr, len };
        // SAFETY: only this constructor can access the new writable mapping.
        source.read_exact(unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), len) })?;
        // SAFETY: this is the original page-aligned mapping and no mutable borrow remains.
        if unsafe { libc::mprotect(raw, len.max(1), libc::PROT_READ) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(backing)
    }
}

impl AsRef<[u8]> for X86PFlashBacking {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the mapping is initialized, immutable and retained by self.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for X86PFlashBacking {
    fn drop(&mut self) {
        // SAFETY: these are the original mapping address and size.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len.max(1)) };
    }
}

fn cfi_table(len: usize) -> [u8; 0x40] {
    let mut table = [0; 0x40];
    table[0x10..0x13].copy_from_slice(b"QRY");
    table[0x13] = 1; // Intel extended command set
    table[0x15] = 0x31; // Primary extended query table
    table[0x1b..0x1d].copy_from_slice(&[0x45, 0x55]); // Vcc range
    table[0x1f..0x26].copy_from_slice(&[7, 7, 10, 0, 4, 4, 4]); // Program and erase timeouts
    table[0x27] = len.checked_ilog2().unwrap_or(0) as u8;
    // Interface 0 = x8 only. Buffer size is the base-2 exponent in bytes.
    table[0x2a] = BUFFER_SIZE.ilog2() as u8;
    table[0x2c] = 1;
    let last_sector = (len / SECTOR_SIZE).saturating_sub(1) as u16;
    table[0x2d..0x2f].copy_from_slice(&last_sector.to_le_bytes());
    table[0x2f..0x31].copy_from_slice(&((SECTOR_SIZE / 256) as u16).to_le_bytes());
    table[0x31..0x36].copy_from_slice(b"PRI10");
    table
}

/// The variables, in memory and in their file. The file gets each change at once, so that it outlives
/// this process, and [`Self::flush`] puts it on the disk.
struct Nvram {
    bytes: Vec<u8>,
    file: Option<File>,
    /// Sectors that may not be on the disk yet, or not even in the file after an error.
    dirty: BTreeSet<usize>,
    #[cfg(test)]
    syncs: usize,
}

impl Nvram {
    fn new(bytes: Vec<u8>, file: Option<File>) -> Self {
        Self {
            bytes,
            file,
            dirty: BTreeSet::new(),
            #[cfg(test)]
            syncs: 0,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        if self.dirty.is_empty() {
            return Ok(());
        }
        for &base in &self.dirty {
            file.write_all_at(&self.bytes[base..base + SECTOR_SIZE], base as u64)?;
        }
        sync_file_barrier(file)?;
        #[cfg(test)]
        {
            self.syncs += 1;
        }
        // Retain every dirty sector across write or barrier failure for a later retry.
        self.dirty.clear();
        Ok(())
    }

    /// Change bytes of one sector. Firmware recovers from a power cut by the order of its writes, so
    /// what it changed in another sector before goes to the disk first.
    fn update(&mut self, offset: usize, len: usize, change: impl FnOnce(&mut [u8])) -> io::Result<()> {
        let sector = offset & !(SECTOR_SIZE - 1);
        let earlier = if self.dirty.iter().any(|&base| base != sector) { self.flush() } else { Ok(()) };
        change(&mut self.bytes[offset..offset + len]);
        let Some(file) = &self.file else { return Ok(()) };
        self.dirty.extend((sector..offset + len).step_by(SECTOR_SIZE));
        earlier.and(file.write_all_at(&self.bytes[offset..offset + len], offset as u64))
    }
}

enum Storage {
    Rom(Arc<X86PFlashBacking>),
    Nvram(Nvram),
}

impl Storage {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Rom(rom) => rom.as_ref().as_ref(),
            Self::Nvram(nvram) => &nvram.bytes,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Rom(_) => Ok(()),
            Self::Nvram(nvram) => nvram.flush(),
        }
    }

    fn update(&mut self, offset: usize, len: usize, error: u8, change: impl FnOnce(&mut [u8])) -> u8 {
        let Self::Nvram(nvram) = self else {
            return READY | ERASE_ERROR | PROGRAM_ERROR;
        };
        if offset.checked_add(len).is_none_or(|end| end > nvram.bytes.len()) {
            return READY | error;
        }
        if nvram.update(offset, len, change).is_err() { READY | error } else { READY }
    }

    fn program(&mut self, offset: usize, data: &[u8]) -> u8 {
        self.update(offset, data.len(), PROGRAM_ERROR, |dst| {
            for (byte, new) in dst.iter_mut().zip(data) {
                *byte &= new;
            }
        })
    }

    /// Finish an operation by putting it on the disk.
    fn commit(&mut self, status: u8, error: u8) -> u8 {
        if self.flush().is_err() { status | READY | error } else { status }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Array,
    Query,
    Identify,
    Status,
    Program,
    Erase { sector: usize },
    Count { sector: usize },
    Buffer { sector: usize, base: Option<usize>, remaining: usize, written: usize },
    Confirm { base: usize },
}

struct FlashState {
    storage: Storage,
    phase: Phase,
    status: u8,
    buffer: [u8; BUFFER_SIZE],
}

impl FlashState {
    fn write(&mut self, offset: usize, size: usize, value: u64) {
        let cmd = value as u8;
        let sector = offset & !(SECTOR_SIZE - 1);
        let phase = self.phase;
        // A completed or failed operation leaves the device in status mode.
        self.phase = Phase::Status;
        if offset.checked_add(size).is_none_or(|end| end > self.storage.bytes().len()) {
            self.status |= READY | PROGRAM_ERROR | ERASE_ERROR;
            return;
        }

        match phase {
            Phase::Program => {
                self.status |= self.storage.program(offset, &value.to_le_bytes()[..size]);
            }
            Phase::Erase { sector: target } => match cmd {
                0xd0 if sector == target => {
                    let status = self.storage.update(sector, SECTOR_SIZE, ERASE_ERROR, |dst| dst.fill(0xff));
                    self.status |= self.storage.commit(status, ERASE_ERROR);
                }
                0xff | 0xf0 => self.phase = Phase::Array,
                _ => self.status |= READY | ERASE_ERROR,
            },
            Phase::Count { sector: target } => {
                // Intel encodes the number of transfers minus one, including 0xff for 256 bytes.
                let count = value & (u64::MAX >> (64 - 8 * size));
                if sector != target || count >= BUFFER_SIZE as u64 {
                    self.status |= READY | PROGRAM_ERROR;
                    return;
                }
                self.buffer.fill(0xff);
                self.phase = Phase::Buffer { sector, base: None, remaining: count as usize + 1, written: 0 };
            }
            Phase::Buffer { sector: target, base, remaining, written } => {
                let base = base.unwrap_or(offset & !(BUFFER_SIZE - 1));
                if sector != target
                    || offset < base
                    || offset + size > base + BUFFER_SIZE
                    || written + size > BUFFER_SIZE
                {
                    self.status |= READY | PROGRAM_ERROR;
                    return;
                }
                let pos = offset - base;
                for (byte, new) in self.buffer[pos..pos + size].iter_mut().zip(value.to_le_bytes()) {
                    *byte &= new;
                }
                self.phase = if remaining == 1 {
                    Phase::Confirm { base }
                } else {
                    Phase::Buffer {
                        sector,
                        base: Some(base),
                        remaining: remaining - 1,
                        written: written + size,
                    }
                };
            }
            Phase::Confirm { base } => match cmd {
                0xd0 if sector == base & !(SECTOR_SIZE - 1) => {
                    let status = self.storage.program(base, &self.buffer);
                    self.status |= self.storage.commit(status, PROGRAM_ERROR);
                }
                0xff | 0xf0 => self.phase = Phase::Array,
                _ => self.status |= READY | PROGRAM_ERROR,
            },
            Phase::Array | Phase::Status | Phase::Identify | Phase::Query => {
                // OVMF writes byte by byte and says "read array" after the last. Only that run is
                // put on the disk: when the store of variables is full, it moves half a million
                // bytes, and a wait for the disk after each took minutes before the OS started.
                if !matches!(cmd, 0x10 | 0x40) {
                    self.status = self.storage.commit(self.status, PROGRAM_ERROR);
                }
                match cmd {
                    0xff | 0xf0 => self.phase = Phase::Array,
                    0x98 => self.phase = Phase::Query,
                    0x90 => self.phase = Phase::Identify,
                    0x70 => self.phase = Phase::Status,
                    0x50 => {
                        // OVMF's flash presence probe expects zero on the following
                        // Read Status, then checks the error bits after a byte program.
                        self.status = 0;
                        self.phase = Phase::Array;
                    }
                    0x20 => self.phase = Phase::Erase { sector },
                    0x10 | 0x40 => self.phase = Phase::Program,
                    0xe8 => {
                        self.status |= READY;
                        self.phase = Phase::Count { sector };
                    }
                    _ => self.phase = Phase::Array,
                }
            }
        }
    }
}

/// x86_64 Q35 Intel CFI flash bank (`pflash0` or SMM-gated `pflash1`).
pub struct X86PFlash {
    state: Mutex<FlashState>,
    cfi: [u8; 0x40],
    smm_only_writes: bool,
    rejected_non_smm_writes: AtomicU64,
}

impl X86PFlash {
    pub fn open_rom(path: &Path) -> io::Result<Self> {
        let (file, len) = open_image(path, false)?;
        Ok(Self::new(Storage::Rom(Arc::new(X86PFlashBacking::load(file, len)?)), false))
    }

    pub fn open_nvram(path: &Path, smm_only_writes: bool) -> io::Result<Self> {
        let (mut file, len) = open_image(path, true)?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes)?;
        Ok(Self::new(Storage::Nvram(Nvram::new(bytes, Some(file))), smm_only_writes))
    }

    pub fn from_bytes_nvram(bytes: Vec<u8>, smm_only_writes: bool) -> Self {
        Self::new(Storage::Nvram(Nvram::new(bytes, None)), smm_only_writes)
    }

    fn new(storage: Storage, smm_only_writes: bool) -> Self {
        Self {
            cfi: cfi_table(storage.bytes().len()),
            state: Mutex::new(FlashState {
                storage,
                phase: Phase::Array,
                status: READY,
                buffer: [0xff; BUFFER_SIZE],
            }),
            smm_only_writes,
            rejected_non_smm_writes: AtomicU64::new(0),
        }
    }

    pub fn size(&self) -> u64 {
        self.state.lock().unwrap().storage.bytes().len() as u64
    }

    /// Retain the immutable mapping for ROM. For mutable NVRAM, take an
    /// immutable snapshot so later MMIO writes cannot alias a shared slice.
    pub fn backing_arc(&self) -> Arc<X86PFlashBacking> {
        match &self.state.lock().unwrap().storage {
            Storage::Rom(rom) => Arc::clone(rom),
            Storage::Nvram(nvram) => Arc::new(X86PFlashBacking::from_slice(&nvram.bytes)),
        }
    }

    pub fn read_only(&self) -> bool {
        matches!(self.state.lock().unwrap().storage, Storage::Rom(_))
    }

    pub fn smm_only_writes(&self) -> bool {
        self.smm_only_writes
    }

    pub fn rejected_non_smm_writes(&self) -> u64 {
        self.rejected_non_smm_writes.load(Ordering::Acquire)
    }

    pub fn flush(&self) -> io::Result<()> {
        self.state.lock().unwrap().storage.flush()
    }
}

impl MmioDevice for X86PFlash {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let state = self.state.lock().unwrap();
        let data = state.storage.bytes();
        // Non-SMM readers of a secure bank always see the array, even while
        // firmware is querying or programming the device on another vCPU.
        let phase = if self.smm_only_writes && !current_vcpu_in_smm() { Phase::Array } else { state.phase };
        let mut out = [0; 8];
        for (i, byte) in out.iter_mut().take(size).enumerate() {
            let off = offset.saturating_add(i as u64);
            if off >= data.len() as u64 {
                *byte = 0xff;
                continue;
            }
            let off = off as usize;
            *byte = match phase {
                Phase::Array => data[off],
                Phase::Query => self.cfi.get(off & 0xff).copied().unwrap_or(0),
                Phase::Identify => match off % SECTOR_SIZE {
                    0 => 0x89,
                    1 => 0x18,
                    _ => 0,
                },
                _ => state.status,
            };
        }
        u64::from_le_bytes(out)
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        if self.smm_only_writes && !current_vcpu_in_smm() {
            self.rejected_non_smm_writes.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if matches!(size, 1 | 2 | 4)
            && let Ok(offset) = usize::try_from(offset)
        {
            self.state.lock().unwrap().write(offset, size, value);
        }
    }

    // The array is nonvolatile. An unfinished command sequence is not, and a sector that
    // failed to reach the file earlier gets another attempt before firmware reads it back.
    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.phase = Phase::Array;
        state.status = READY;
        state.buffer.fill(0xff);
        if let Err(err) = state.storage.flush() {
            eprintln!("guesthouse-vmm: flush OVMF NVRAM on reset failed: {err}");
        }
    }

    fn name(&self) -> &'static str {
        if self.smm_only_writes { "x86-pflash1-smm" } else { "x86-pflash" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvram(flash: &X86PFlash) -> (usize, usize) {
        match &flash.state.lock().unwrap().storage {
            Storage::Nvram(nvram) => (nvram.syncs, nvram.dirty.len()),
            Storage::Rom(_) => unreachable!(),
        }
    }

    /// As OVMF's `QemuFlashWrite` does it.
    fn write_as_ovmf(flash: &X86PFlash, at: u64, data: &[u8]) {
        for (at, byte) in (at..).zip(data) {
            flash.write(at, 1, 0x10);
            flash.write(at, 1, u64::from(*byte));
        }
        flash.write(at + data.len() as u64 - 1, 1, 0xff);
    }

    #[test]
    fn a_run_of_byte_programs_waits_for_the_disk_once_and_is_in_the_file_from_the_first_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("OVMF_VARS.fd");
        std::fs::write(&path, vec![0xff; 4 * SECTOR_SIZE]).unwrap();
        let flash = X86PFlash::open_nvram(&path, false).unwrap();
        write_as_ovmf(&flash, 0x1000, &[0x5a; SECTOR_SIZE]);
        assert_eq!(nvram(&flash), (1, 0));
        assert_eq!(std::fs::read(&path).unwrap()[0x1000..0x2000], [0x5a; SECTOR_SIZE]);

        // Another process of ours reads it from the file even if this one ends here.
        flash.write(0x2000, 1, 0x40);
        flash.write(0x2000, 1, 0x12);
        assert_eq!(std::fs::read(&path).unwrap()[0x2000], 0x12);
        assert_eq!(nvram(&flash), (1, 1));
        // The next sector's bytes must not reach the disk before this one's.
        flash.write(0x3000, 1, 0x40);
        flash.write(0x3000, 1, 0x34);
        assert_eq!(nvram(&flash), (2, 1));
        // Firmware that looks at the status finds the byte on the disk.
        flash.write(0x3000, 1, 0x70);
        assert_eq!((flash.read(0x3000, 1), nvram(&flash)), (0x80, (3, 0)));
        flash.write(0x3000, 1, 0x20);
        flash.write(0x3000, 1, 0xd0);
        assert_eq!(nvram(&flash), (4, 0));
        assert_eq!(std::fs::read(&path).unwrap()[0x3000], 0xff);

        // Commands that change nothing wait for nothing, and a reset finishes what was left.
        for command in [0xff, 0x70, 0x50, 0x98, 0xff] {
            flash.write(0, 1, command);
        }
        flash.write(0, 1, 0x40);
        flash.write(0, 1, 0);
        assert_eq!(nvram(&flash), (4, 1));
        MmioDevice::reset(&flash);
        assert_eq!(nvram(&flash), (5, 0));
    }

    #[test]
    fn what_did_not_reach_the_file_is_an_error_and_is_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("OVMF_VARS.fd");
        std::fs::write(&path, vec![0xff; 2 * SECTOR_SIZE]).unwrap();
        let flash = X86PFlash::open_nvram(&path, false).unwrap();
        let swap = |file: File| match &mut flash.state.lock().unwrap().storage {
            Storage::Nvram(nvram) => nvram.file.replace(file).unwrap(),
            Storage::Rom(_) => unreachable!(),
        };
        let good = swap(File::open(&path).unwrap()); // Not for writing.
        write_as_ovmf(&flash, 0x10, &[1, 2, 3]);
        flash.write(0, 1, 0x70);
        assert_ne!(flash.read(0, 1) & u64::from(PROGRAM_ERROR), 0);
        assert_eq!(std::fs::read(&path).unwrap()[0x10], 0xff);
        swap(good);
        flash.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap()[0x10..0x13], [1, 2, 3]);
        assert_eq!(nvram(&flash).1, 0);
    }
}
