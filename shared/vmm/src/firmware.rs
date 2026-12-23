// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Dual 64 MiB Intel CFI `pflash0` (RO UEFI firmware) and `pflash1` (RW persistent NVRAM)
//! matching QEMU `virt`'s `pflash_cfi01` geometry for EDK2 `ArmVirtQemu` `NorFlashDxe`.
//!
//! Geometry per bank (identical to QEMU `virt_flash_create1`):
//! - Total bank size: 64 MiB (256 uniform sectors × 256 KiB)
//! - Bus width (`bank-width`): 4 bytes (`2 × 16-bit` interleaved Intel CFI devices)
//! - Device IDs: `0x0089` (Intel) / `0x0018`, CFI command set `0x0001`, write buffer 4096 bytes.
//!
//! `pflash0` is page-aligned (`mmap`) so it can be mapped directly into Stage-2 as `READ | EXEC`
//! for native-speed UEFI execution, while writes trap into `PFlash0` MMIO. `pflash1` runs as pure
//! MMIO so every CFI command (`0x98`, `0x90`, `0x70`, `0x50`, `0x20`/`0xD0`, `0x40`/`0x10`,
//! `0xE8`/`0xD0`, `0xFF`) is emulated accurately and persisted directly to the backing `vars.fd`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Mutex;

use crate::layout::{
    PFLASH_SECTOR_COUNT, PFLASH_SECTOR_SIZE, PFLASH0_BASE, PFLASH0_SIZE, PFLASH1_SIZE, host_page_size,
};
use crate::mem::GuestPhysReader;
use crate::traits::MmioDevice;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::error::VmmError;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use guesthouse_hvf_sys::{MemoryFlags, Vm};

const BANK_WIDTH: usize = 4;
const DEVICE_WIDTH: usize = 2;
const NUM_DEVICES: usize = BANK_WIDTH / DEVICE_WIDTH; // 2 interleaved 16-bit chips
const WRITEBLOCK_SIZE: usize = (1usize << 0x0B) * NUM_DEVICES; // 4096 bytes
const IDENT_MANUFACTURER: u16 = 0x0089;
const IDENT_DEVICE: u16 = 0x0018;

const STATUS_READY: u8 = 0x80;
const STATUS_ERASE_ERR: u8 = 0x20;
const STATUS_PROG_ERR: u8 = 0x10;
const SPARSE_BLOCK_SIZE: usize = 64 * 1024; // 64 KiB lazy NVRAM block (1024 slots for 64 MiB)
const UNIFORM_IO_CHUNK: usize = 16 * 1024;

#[inline]
fn is_all_byte(buf: &[u8], byte: u8) -> bool {
    let word = u64::from_ne_bytes([byte; 8]);
    // SAFETY: aligning a byte slice to `u64` always produces valid prefix/middle/suffix slices.
    let (prefix, words, suffix) = unsafe { buf.align_to::<u64>() };
    prefix.iter().all(|&b| b == byte) && words.iter().all(|&w| w == word) && suffix.iter().all(|&b| b == byte)
}

fn write_uniform_file_range(file: &File, mut offset: u64, end: u64, byte: u8) -> io::Result<()> {
    let chunk = [byte; UNIFORM_IO_CHUNK];
    while offset < end {
        let take = ((end - offset) as usize).min(chunk.len());
        file.write_all_at(&chunk[..take], offset)?;
        offset += take as u64;
    }
    Ok(())
}

/// Representation of a 64 KiB NOR flash block.
///
/// Real EDK2 `vars.fd` images (64 MiB) typically contain ~63 MiB of all-`0x00` padding plus
/// erased all-`0xFF` sectors and only a few hundred KiB of active EFI variable blocks.
/// Tracking both uniform fill values avoids allocating heap pages for unused NVRAM.
#[derive(Clone)]
enum SparseBlock {
    AllZero,
    AllFf,
    Data(Box<[u8; SPARSE_BLOCK_SIZE]>),
}

/// Sparse 64 KiB block-backed NOR flash storage: uniform `0x00` and `0xFF` blocks hold zero heap.
struct SparseFlashStorage {
    blocks: Vec<SparseBlock>,
    len: usize,
}

impl SparseFlashStorage {
    fn new_erased(len: usize) -> Self {
        Self { blocks: vec![SparseBlock::AllFf; len.div_ceil(SPARSE_BLOCK_SIZE)], len }
    }

    fn load_from_file(file: &File, total_len: usize, readable_len: usize) -> io::Result<Self> {
        let mut storage = Self::new_erased(total_len);
        let mut buf = vec![0xffu8; SPARSE_BLOCK_SIZE];
        let mut off = 0usize;
        while off < readable_len {
            let chunk = (readable_len - off).min(SPARSE_BLOCK_SIZE);
            file.read_exact_at(&mut buf[..chunk], off as u64)?;
            if chunk < SPARSE_BLOCK_SIZE {
                buf[chunk..].fill(0xff);
            }
            let block = if is_all_byte(&buf, 0xff) {
                SparseBlock::AllFf
            } else if is_all_byte(&buf, 0x00) {
                SparseBlock::AllZero
            } else {
                let mut blk = Box::new([0xffu8; SPARSE_BLOCK_SIZE]);
                blk.copy_from_slice(&buf);
                SparseBlock::Data(blk)
            };
            storage.blocks[off / SPARSE_BLOCK_SIZE] = block;
            off += chunk;
        }
        Ok(storage)
    }

    fn len(&self) -> usize {
        self.len
    }

    fn allocated_blocks(&self) -> usize {
        self.blocks.iter().filter(|b| matches!(b, SparseBlock::Data(_))).count()
    }

    fn read_le(&self, offset: u64, size: usize) -> u64 {
        let size = size.min(8);
        let Ok(off) = usize::try_from(offset) else {
            return 0;
        };
        if size == 0 || off.checked_add(size).is_none_or(|end| end > self.len) {
            return 0;
        }
        let mut tmp = [0u8; 8];
        self.read_into(off, &mut tmp[..size]);
        u64::from_le_bytes(tmp)
    }

    fn read_into(&self, mut offset: usize, mut dst: &mut [u8]) {
        while !dst.is_empty() {
            let (blk_idx, rel) = (offset / SPARSE_BLOCK_SIZE, offset % SPARSE_BLOCK_SIZE);
            let take = dst.len().min(SPARSE_BLOCK_SIZE - rel);
            match self.blocks[blk_idx] {
                SparseBlock::Data(ref blk) => dst[..take].copy_from_slice(&blk[rel..rel + take]),
                SparseBlock::AllFf => dst[..take].fill(0xff),
                SparseBlock::AllZero => dst[..take].fill(0x00),
            }
            offset += take;
            dst = &mut dst[take..];
        }
    }

    fn write_slice(&mut self, mut offset: usize, mut src: &[u8]) {
        while !src.is_empty() {
            let (blk_idx, rel) = (offset / SPARSE_BLOCK_SIZE, offset % SPARSE_BLOCK_SIZE);
            let take = src.len().min(SPARSE_BLOCK_SIZE - rel);
            let chunk = &src[..take];
            match self.blocks[blk_idx] {
                SparseBlock::Data(ref mut blk) => {
                    blk[rel..rel + take].copy_from_slice(chunk);
                    if is_all_byte(chunk, 0xff) && is_all_byte(&blk[..], 0xff) {
                        self.blocks[blk_idx] = SparseBlock::AllFf;
                    } else if is_all_byte(chunk, 0x00) && is_all_byte(&blk[..], 0x00) {
                        self.blocks[blk_idx] = SparseBlock::AllZero;
                    }
                }
                SparseBlock::AllFf if is_all_byte(chunk, 0xff) => {}
                SparseBlock::AllZero if is_all_byte(chunk, 0x00) => {}
                SparseBlock::AllFf if rel == 0 && take == SPARSE_BLOCK_SIZE && is_all_byte(chunk, 0x00) => {
                    self.blocks[blk_idx] = SparseBlock::AllZero;
                }
                SparseBlock::AllZero if rel == 0 && take == SPARSE_BLOCK_SIZE && is_all_byte(chunk, 0xff) => {
                    self.blocks[blk_idx] = SparseBlock::AllFf;
                }
                SparseBlock::AllFf => {
                    let mut blk = Box::new([0xffu8; SPARSE_BLOCK_SIZE]);
                    blk[rel..rel + take].copy_from_slice(chunk);
                    self.blocks[blk_idx] = SparseBlock::Data(blk);
                }
                SparseBlock::AllZero => {
                    let mut blk = Box::new([0x00u8; SPARSE_BLOCK_SIZE]);
                    blk[rel..rel + take].copy_from_slice(chunk);
                    self.blocks[blk_idx] = SparseBlock::Data(blk);
                }
            }
            offset += take;
            src = &src[take..];
        }
    }

    fn erase_range(&mut self, mut offset: usize, mut rem: usize) {
        while rem > 0 {
            let (blk_idx, rel) = (offset / SPARSE_BLOCK_SIZE, offset % SPARSE_BLOCK_SIZE);
            let take = rem.min(SPARSE_BLOCK_SIZE - rel);
            if rel == 0 && take == SPARSE_BLOCK_SIZE {
                self.blocks[blk_idx] = SparseBlock::AllFf;
            } else {
                match self.blocks[blk_idx] {
                    SparseBlock::AllFf => {}
                    SparseBlock::AllZero => {
                        let mut blk = Box::new([0x00u8; SPARSE_BLOCK_SIZE]);
                        blk[rel..rel + take].fill(0xff);
                        self.blocks[blk_idx] = SparseBlock::Data(blk);
                    }
                    SparseBlock::Data(ref mut blk) => {
                        blk[rel..rel + take].fill(0xff);
                        if is_all_byte(&blk[..], 0xff) {
                            self.blocks[blk_idx] = SparseBlock::AllFf;
                        }
                    }
                }
            }
            offset += take;
            rem -= take;
        }
    }

    fn persist_range(&self, file: &File, mut offset: usize, end: usize) -> io::Result<()> {
        while offset < end {
            let (blk_idx, rel) = (offset / SPARSE_BLOCK_SIZE, offset % SPARSE_BLOCK_SIZE);
            let take = (end - offset).min(SPARSE_BLOCK_SIZE - rel);
            match self.blocks[blk_idx] {
                SparseBlock::Data(ref blk) => file.write_all_at(&blk[rel..rel + take], offset as u64)?,
                SparseBlock::AllFf => {
                    write_uniform_file_range(file, offset as u64, (offset + take) as u64, 0xff)?
                }
                SparseBlock::AllZero => {
                    write_uniform_file_range(file, offset as u64, (offset + take) as u64, 0x00)?
                }
            }
            offset += take;
        }
        Ok(())
    }
}

/// Build the 0x52-byte Intel CFI query table matching QEMU `pflash_cfi01_fill_cfi_table`.
fn build_cfi_table(num_blocks: usize, sector_len: usize) -> [u8; 0x52] {
    let mut table = [0u8; 0x52];
    let sector_len_per_dev = sector_len / NUM_DEVICES;
    let device_len = sector_len_per_dev * num_blocks;

    // Standard "QRY" header
    table[0x10] = b'Q';
    table[0x11] = b'R';
    table[0x12] = b'Y';
    // Intel command set (0x0001)
    table[0x13] = 0x01;
    table[0x14] = 0x00;
    // Primary extended table address (0x0031)
    table[0x15] = 0x31;
    table[0x16] = 0x00;
    // Vcc / Vpp / timing fields
    table[0x1B] = 0x45;
    table[0x1C] = 0x55;
    table[0x1F] = 0x07;
    table[0x20] = 0x07;
    table[0x21] = 0x0a;
    table[0x23] = 0x04;
    table[0x24] = 0x04;
    table[0x25] = 0x04;
    // Device size = 2^N bytes per chip (32 MiB -> 25 = 0x19)
    table[0x27] = device_len.trailing_zeros() as u8;
    // Flash device interface: x8/x16
    table[0x28] = 0x02;
    table[0x29] = 0x00;
    // Max bytes in multi-byte buffer write per chip (2^0x0B = 2048; 2 chips = 4096)
    table[0x2A] = 0x0B;
    table[0x2B] = 0x00;
    // Uniform erase block region (1 region)
    table[0x2C] = 0x01;
    let blocks_m1 = num_blocks - 1;
    table[0x2D] = (blocks_m1 & 0xff) as u8;
    table[0x2E] = ((blocks_m1 >> 8) & 0xff) as u8;
    table[0x2F] = ((sector_len_per_dev >> 8) & 0xff) as u8;
    table[0x30] = ((sector_len_per_dev >> 16) & 0xff) as u8;
    // Primary extended table "PRI10"
    table[0x31] = b'P';
    table[0x32] = b'R';
    table[0x33] = b'I';
    table[0x34] = b'1';
    table[0x35] = b'0';
    table[0x3F] = 0x01;

    table
}

/// Page-aligned anonymous buffer backing `pflash0` (suitable for direct Stage-2 `READ_EXEC`).
struct AlignedFlashBuf {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: `AlignedFlashBuf` uniquely owns its `mmap` allocation.
unsafe impl Send for AlignedFlashBuf {}
unsafe impl Sync for AlignedFlashBuf {}

impl AlignedFlashBuf {
    fn new(len: usize) -> io::Result<Self> {
        if len == 0 || !len.is_multiple_of(host_page_size()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pflash0 size must be a non-zero multiple of the host page size",
            ));
        }
        // SAFETY: anonymous private mmap for read-only firmware image.
        let raw = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null for pflash0"))?;
        Ok(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: buffer is valid for `self.len` bytes for the lifetime of `self`.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` guarantees exclusive access during initial firmware load.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    fn host_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    fn protect_read_only(&self) -> io::Result<()> {
        // SAFETY: `self.ptr` and `self.len` are page-aligned and came from `libc::mmap`.
        if unsafe { libc::mprotect(self.ptr.as_ptr().cast(), self.len, libc::PROT_READ) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for AlignedFlashBuf {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` originated from `libc::mmap`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

/// Read-only `pflash0` firmware ROM (`edk2-aarch64-code.fd`, 64 MiB at `0x0000_0000`).
///
/// Mapped `READ | EXEC` into Stage-2 for native UEFI execution; guest writes trap into
/// [`MmioDevice::write`] and are handled as benign read-only CFI commands.
pub struct PFlashRom {
    buf: AlignedFlashBuf,
    cfi_table: [u8; 0x52],
    state: Mutex<PFlashRomState>,
}

struct PFlashRomState {
    cmd: u8,
    wcycle: u8,
    status: u8,
}

impl PFlashRom {
    /// Load a UEFI code firmware image from `path`, zero-padded to [`PFLASH0_SIZE`] (64 MiB),
    /// rejecting symlinks/non-regular files and protecting the host mapping read-only.
    pub fn from_file(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pflash0 firmware image must be a regular file",
            ));
        }
        let meta_len = meta.len();
        if meta_len > PFLASH0_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pflash0 image {meta_len} bytes exceeds 64 MiB bank"),
            ));
        }
        let mut buf = AlignedFlashBuf::new(PFLASH0_SIZE as usize)?;
        file.read_exact(&mut buf.as_mut_slice()[..meta_len as usize])?;
        Self::from_buf(buf)
    }

    /// Create a read-only `pflash0` bank directly from raw bytes (useful in unit tests).
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() as u64 > PFLASH0_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "pflash0 image exceeds 64 MiB"));
        }
        let mut buf = AlignedFlashBuf::new(PFLASH0_SIZE as usize)?;
        buf.as_mut_slice()[..bytes.len()].copy_from_slice(bytes);
        Self::from_buf(buf)
    }

    fn from_buf(buf: AlignedFlashBuf) -> io::Result<Self> {
        buf.protect_read_only()?;
        Ok(Self {
            buf,
            cfi_table: build_cfi_table(PFLASH_SECTOR_COUNT, PFLASH_SECTOR_SIZE),
            state: Mutex::new(PFlashRomState { cmd: 0x00, wcycle: 0, status: STATUS_READY }),
        })
    }

    /// Page-aligned host virtual address for Stage-2 mapping.
    pub fn host_ptr(&self) -> *mut u8 {
        self.buf.host_ptr()
    }

    /// Bank size in bytes (64 MiB).
    pub fn size(&self) -> usize {
        self.buf.len
    }

    /// Map `pflash0` read-only + executable into Stage-2 at [`PFLASH0_BASE`] (`0x0000_0000`).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn map_into_vm(&self, vm: &Vm) -> Result<(), VmmError> {
        // SAFETY: `self.buf` is 16 KiB aligned and stays alive until `unmap_from_vm` / VM exit.
        unsafe { vm.map(self.buf.host_ptr().cast(), PFLASH0_BASE, self.buf.len, MemoryFlags::READ_EXEC) }
            .map_err(VmmError::from)
    }

    /// Unmap `pflash0` from Stage-2.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn unmap_from_vm(&self, vm: &Vm) -> Result<(), VmmError> {
        vm.unmap(PFLASH0_BASE, self.buf.len).map_err(VmmError::from)
    }

    fn data_read(&self, offset: u64, size: usize) -> u64 {
        read_le_slice(self.buf.as_slice(), offset, size)
    }
}

impl GuestPhysReader for PFlashRom {
    fn read_phys(&self, ipa: u64, dst: &mut [u8]) -> bool {
        let Some(off) = ipa.checked_sub(PFLASH0_BASE).and_then(|v| usize::try_from(v).ok()) else {
            return false;
        };
        let Some(end) = off.checked_add(dst.len()) else {
            return false;
        };
        if end > self.buf.len {
            return false;
        }
        dst.copy_from_slice(&self.buf.as_slice()[off..end]);
        true
    }
}

impl MmioDevice for PFlashRom {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let st = self.state.lock().unwrap();
        match st.cmd {
            0x00 => self.data_read(offset, size),
            0x98 => cfi_query_read(&self.cfi_table, offset, size),
            0x90 => devid_query_read(offset, size),
            0x10 | 0x20 | 0x28 | 0x40 | 0x50 | 0x60 | 0x70 | 0xe8 => status_read(st.status, size),
            _ => self.data_read(offset, size),
        }
    }

    fn write(&self, _offset: u64, _size: usize, value: u64) {
        let mut st = self.state.lock().unwrap();
        let cmd = (value & 0xff) as u8;
        match st.wcycle {
            0 => match cmd {
                0x00 | 0xf0 | 0xff => {
                    st.cmd = 0x00;
                    st.wcycle = 0;
                }
                0x50 => {
                    st.status = 0;
                    st.cmd = 0x00;
                    st.wcycle = 0;
                }
                0x70 | 0x90 => {
                    st.cmd = cmd;
                }
                0x98 => {
                    st.cmd = 0x98;
                    st.wcycle = 1;
                }
                0x20 => {
                    st.status |= STATUS_ERASE_ERR | STATUS_READY;
                    st.cmd = 0x20;
                    st.wcycle = 1;
                }
                0x10 | 0x40 => {
                    st.cmd = cmd;
                    st.wcycle = 1;
                }
                0x60 => {
                    st.cmd = 0x60;
                    st.wcycle = 1;
                }
                0xe8 => {
                    st.status |= STATUS_READY;
                    st.cmd = 0xe8;
                    st.wcycle = 1;
                }
                _ => {
                    st.cmd = 0x00;
                    st.wcycle = 0;
                }
            },
            1 => match st.cmd {
                0x10 | 0x40 => {
                    st.status |= STATUS_PROG_ERR | STATUS_READY;
                    st.wcycle = 0;
                }
                0x20 | 0x60 if cmd == 0xd0 || cmd == 0x01 => {
                    st.status |= STATUS_READY;
                    st.wcycle = 0;
                }
                0x98 if cmd == 0xff => {
                    st.cmd = 0x00;
                    st.wcycle = 0;
                }
                _ => {
                    st.cmd = 0x00;
                    st.wcycle = 0;
                }
            },
            _ => {
                st.cmd = 0x00;
                st.wcycle = 0;
            }
        }
    }

    fn name(&self) -> &'static str {
        "pflash0"
    }
}

/// Read-write Intel CFI `pflash1` NVRAM (`vars.fd`, 64 MiB at `0x0400_0000`) persisted to disk.
pub struct PFlashNvram {
    cfi_table: [u8; 0x52],
    sector_len: usize,
    inner: Mutex<PFlashNvramInner>,
}

struct PFlashNvramInner {
    storage: SparseFlashStorage,
    file: Option<File>,
    wcycle: u8,
    cmd: u8,
    status: u8,
    counter: u64,
    blk_offset: Option<usize>,
    blk_bytes: Vec<u8>,
}

impl PFlashNvram {
    /// Open or create a persistent `vars.fd` backing file at `path` (resized to 64 MiB),
    /// rejecting symlinks/non-regular files and allocating host RAM only for 64 KiB blocks
    /// containing non-uniform (`!= 0x00`, `!= 0xFF`) data.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pflash1 NVRAM backing path must be a regular file",
            ));
        }
        let cur_len = meta.len();
        if cur_len > PFLASH1_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pflash1 file {cur_len} bytes exceeds 64 MiB"),
            ));
        }
        let storage = SparseFlashStorage::load_from_file(&file, PFLASH1_SIZE as usize, cur_len as usize)?;
        if cur_len < PFLASH1_SIZE {
            file.set_len(PFLASH1_SIZE)?;
            // Initialize newly extended NVRAM tail to 0xFF (erased NOR flash state).
            write_uniform_file_range(&file, cur_len, PFLASH1_SIZE, 0xff)?;
        }
        Ok(Self::new_inner(storage, Some(file), PFLASH_SECTOR_SIZE))
    }

    /// Create an in-memory (or temp-file backed) `pflash1` of custom size (multiple of `sector_len`)
    /// for unit tests.
    pub fn new_with_backing(size: usize, sector_len: usize, file: Option<File>) -> io::Result<Self> {
        if size == 0 || sector_len == 0 || !size.is_multiple_of(sector_len) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pflash geometry"));
        }
        let storage = if let Some(ref f) = file {
            let cur_len = f.metadata()?.len() as usize;
            let to_read = cur_len.min(size);
            let s = SparseFlashStorage::load_from_file(f, size, to_read)?;
            if cur_len < size {
                f.set_len(size as u64)?;
                write_uniform_file_range(f, cur_len as u64, size as u64, 0xff)?;
            }
            s
        } else {
            SparseFlashStorage::new_erased(size)
        };
        Ok(Self::new_inner(storage, file, sector_len))
    }

    fn new_inner(storage: SparseFlashStorage, file: Option<File>, sector_len: usize) -> Self {
        let num_blocks = storage.len() / sector_len;
        Self {
            cfi_table: build_cfi_table(num_blocks, sector_len),
            sector_len,
            inner: Mutex::new(PFlashNvramInner {
                storage,
                file,
                wcycle: 0,
                cmd: 0x00,
                status: STATUS_READY,
                counter: 0,
                blk_offset: None,
                blk_bytes: vec![0u8; WRITEBLOCK_SIZE],
            }),
        }
    }

    /// Number of 64 KiB sparse RAM blocks currently allocated (non-uniform blocks only).
    pub fn allocated_blocks(&self) -> usize {
        self.inner.lock().unwrap().storage.allocated_blocks()
    }

    /// Flush backing `vars.fd` to stable storage.
    pub fn sync(&self) -> io::Result<()> {
        let inner = self.inner.lock().unwrap();
        if let Some(ref f) = inner.file {
            f.sync_data()?;
        }
        Ok(())
    }

    /// Reset CFI command state machine to Read Array mode (e.g. on VM reset).
    pub fn reset(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.wcycle = 0;
        inner.cmd = 0x00;
        inner.status = STATUS_READY;
        inner.blk_offset = None;
    }
}

impl PFlashNvramInner {
    fn persist(&mut self, offset: usize, len: usize) {
        if let Some(ref f) = self.file {
            let end = offset.saturating_add(len).min(self.storage.len());
            if offset < end && self.storage.persist_range(f, offset, end).is_err() {
                self.status |= STATUS_PROG_ERR;
            }
        }
    }

    fn set_read_array(&mut self) {
        self.wcycle = 0;
        self.cmd = 0x00;
        self.blk_offset = None;
    }

    fn write_data(&mut self, offset: usize, value: u64, width: usize) {
        let width = width.min(8);
        let bytes = value.to_le_bytes();
        if let Some(blk_off) = self.blk_offset {
            if offset < blk_off || offset.saturating_add(width) > blk_off + WRITEBLOCK_SIZE {
                self.status |= STATUS_PROG_ERR;
                return;
            }
            let rel = offset - blk_off;
            self.blk_bytes[rel..rel + width].copy_from_slice(&bytes[..width]);
        } else {
            if offset.saturating_add(width) > self.storage.len() {
                self.status |= STATUS_PROG_ERR;
                return;
            }
            self.storage.write_slice(offset, &bytes[..width]);
        }
    }
}

impl MmioDevice for PFlashNvram {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        match inner.cmd {
            0x00 => inner.storage.read_le(offset, size),
            0x10 | 0x20 | 0x28 | 0x40 | 0x50 | 0x60 | 0x70 | 0xe8 => status_read(inner.status, size),
            0x90 => devid_query_read(offset, size),
            0x98 => cfi_query_read(&self.cfi_table, offset, size),
            _ => {
                inner.set_read_array();
                inner.storage.read_le(offset, size)
            }
        }
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        let off = offset as usize;
        let cmd = (value & 0xff) as u8;

        match inner.wcycle {
            0 => match cmd {
                0x00 | 0xf0 | 0xff => inner.set_read_array(),
                0x10 | 0x40 => {
                    inner.cmd = cmd;
                    inner.wcycle = 1;
                }
                0x20 => {
                    // Block erase setup; sector erased upon 0xD0 confirmation in cycle 1
                    // (or immediately if guest relies on QEMU timing). We erase in cycle 1
                    // on 0xD0 confirm so an aborted erase (followed by 0xFF) preserves data.
                    inner.cmd = 0x20;
                    inner.wcycle = 1;
                    inner.status |= STATUS_READY;
                }
                0x50 => {
                    inner.status = 0;
                    inner.set_read_array();
                }
                0x60 => {
                    inner.cmd = 0x60;
                    inner.wcycle = 1;
                }
                0x70 | 0x90 => {
                    inner.cmd = cmd;
                }
                0x98 => {
                    inner.cmd = 0x98;
                    inner.wcycle = 1;
                }
                0xe8 => {
                    inner.status |= STATUS_READY;
                    inner.cmd = 0xe8;
                    inner.wcycle = 1;
                    inner.blk_offset = None;
                }
                _ => inner.set_read_array(),
            },
            1 => match inner.cmd {
                0x10 | 0x40 => {
                    inner.write_data(off, value, size);
                    inner.persist(off, size);
                    inner.status |= STATUS_READY;
                    inner.wcycle = 0;
                }
                0x20 | 0x28 => {
                    if cmd == 0xd0 {
                        let sector_base = off & !(self.sector_len - 1);
                        if sector_base + self.sector_len <= inner.storage.len() {
                            inner.storage.erase_range(sector_base, self.sector_len);
                            inner.persist(sector_base, self.sector_len);
                        } else {
                            inner.status |= STATUS_ERASE_ERR;
                        }
                        inner.status |= STATUS_READY;
                        inner.wcycle = 0;
                    } else {
                        inner.set_read_array();
                    }
                }
                0xe8 => {
                    // Low 16 bits hold word count minus 1 (per 16-bit device in 32-bit bank).
                    inner.counter = value & 0xffff;
                    inner.wcycle = 2;
                }
                0x60 => {
                    if cmd == 0xd0 || cmd == 0x01 {
                        inner.status |= STATUS_READY;
                        inner.wcycle = 0;
                    } else {
                        inner.set_read_array();
                    }
                }
                0x98 => {
                    if cmd == 0xff {
                        inner.set_read_array();
                    }
                }
                _ => inner.set_read_array(),
            },
            2 => match inner.cmd {
                0xe8 => {
                    if inner.blk_offset.is_none() {
                        let blk_base = off & !(WRITEBLOCK_SIZE - 1);
                        if blk_base + WRITEBLOCK_SIZE <= inner.storage.len() {
                            inner.storage.read_into(blk_base, &mut inner.blk_bytes);
                            inner.blk_offset = Some(blk_base);
                        } else {
                            inner.status |= STATUS_PROG_ERR;
                        }
                    }
                    if inner.blk_offset.is_some() {
                        inner.write_data(off, value, size);
                    }
                    inner.status |= STATUS_READY;
                    if inner.counter == 0 {
                        inner.wcycle = 3;
                    } else {
                        inner.counter -= 1;
                    }
                }
                _ => inner.set_read_array(),
            },
            3 => match inner.cmd {
                0xe8 => {
                    if cmd == 0xd0 && (inner.status & STATUS_PROG_ERR) == 0 {
                        if let Some(blk_base) = inner.blk_offset.take() {
                            inner.storage.write_slice(blk_base, &inner.blk_bytes);
                            inner.persist(blk_base, WRITEBLOCK_SIZE);
                        }
                        inner.status |= STATUS_READY;
                        inner.wcycle = 0;
                    } else {
                        inner.set_read_array();
                    }
                }
                _ => inner.set_read_array(),
            },
            _ => inner.set_read_array(),
        }
    }

    fn name(&self) -> &'static str {
        "pflash1"
    }
}

// ---------------------------------------------------------------------------
// Shared CFI Query / Status / Data helpers (bank_width=4, device_width=2)
// ---------------------------------------------------------------------------

fn read_le_slice(storage: &[u8], offset: u64, size: usize) -> u64 {
    let size = size.min(8);
    let Ok(off) = usize::try_from(offset) else {
        return 0;
    };
    let Some(end) = off.checked_add(size) else {
        return 0;
    };
    if end > storage.len() {
        return 0;
    }
    let mut tmp = [0u8; 8];
    tmp[..size].copy_from_slice(&storage[off..end]);
    u64::from_le_bytes(tmp)
}

#[inline]
fn replicate_16bit_pair(val: u16) -> u32 {
    let v = u32::from(val);
    v | (v << 16)
}

fn cfi_query_word(table: &[u8; 0x52], offset: u64) -> u32 {
    // bank_width = 4, device_width = 2, max_device_width = 2 => boff = offset >> 2
    let boff = (offset >> 2) as usize;
    if boff >= table.len() {
        return 0;
    }
    replicate_16bit_pair(u16::from(table[boff]))
}

fn cfi_query_read(table: &[u8; 0x52], offset: u64, size: usize) -> u64 {
    match size {
        1 => {
            let word = cfi_query_word(table, offset);
            u64::from((word >> ((offset & 3) * 8)) & 0xff)
        }
        2 => {
            let word = cfi_query_word(table, offset);
            u64::from((word >> ((offset & 2) * 8)) & 0xffff)
        }
        4 => u64::from(cfi_query_word(table, offset)),
        8 => {
            let lo = u64::from(cfi_query_word(table, offset));
            let hi = u64::from(cfi_query_word(table, offset + 4));
            lo | (hi << 32)
        }
        _ => 0,
    }
}

fn devid_query_word(offset: u64) -> u32 {
    match (offset >> 2) & 0xff {
        0 => replicate_16bit_pair(IDENT_MANUFACTURER),
        1 => replicate_16bit_pair(IDENT_DEVICE),
        _ => 0,
    }
}

fn devid_query_read(offset: u64, size: usize) -> u64 {
    match size {
        1 => u64::from((devid_query_word(offset) >> ((offset & 3) * 8)) & 0xff),
        2 => u64::from((devid_query_word(offset) >> ((offset & 2) * 8)) & 0xffff),
        4 => u64::from(devid_query_word(offset)),
        8 => u64::from(devid_query_word(offset)) | (u64::from(devid_query_word(offset + 4)) << 32),
        _ => 0,
    }
}

fn status_read(status: u8, size: usize) -> u64 {
    let s = u64::from(status);
    match size {
        1 | 2 => s,
        4 => s | (s << 16),
        8 => s | (s << 16) | (s << 32) | (s << 48),
        _ => s,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn pflash_open_rejects_symlinks_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let code = dir.path().join("code.fd");
        let vars = dir.path().join("vars.fd");
        std::fs::write(&code, [0xaa_u8; 4096]).unwrap();
        std::fs::write(&vars, [0xff_u8; 4096]).unwrap();

        let code_link = dir.path().join("code-link.fd");
        let vars_link = dir.path().join("vars-link.fd");
        symlink(&code, &code_link).unwrap();
        symlink(&vars, &vars_link).unwrap();

        assert!(PFlashRom::from_file(&code_link).is_err(), "symlink pflash0 must fail");
        assert!(PFlashRom::from_file(dir.path()).is_err(), "directory pflash0 must fail");
        assert!(PFlashRom::from_file(&code).is_ok());

        assert!(PFlashNvram::open(&vars_link).is_err(), "symlink pflash1 must fail");
        assert!(PFlashNvram::open(dir.path()).is_err(), "directory pflash1 must fail");
        assert!(PFlashNvram::open(&vars).is_ok());
    }

    #[test]
    fn pflash0_host_mapping_is_mprotected_read_only() {
        let rom = PFlashRom::from_bytes(&[0x1f, 0x20, 0x03, 0xd5]).unwrap();
        let ptr = rom.host_ptr();
        // SAFETY: child performs only one volatile store into `ptr` and `_exit(0)` with no locks/alloc.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // SAFETY: testing that writing to `PROT_READ` ROM triggers SIGBUS/SIGSEGV.
            unsafe {
                core::ptr::write_volatile(ptr, 0x99);
                libc::_exit(0);
            }
        }
        let mut status: libc::c_int = 0;
        // SAFETY: waiting for our direct child `pid`.
        let waited = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(waited, pid);
        assert!(libc::WIFSIGNALED(status), "expected write to PROT_READ pflash0 to fault, status={status}");
        let sig = libc::WTERMSIG(status);
        assert!(sig == libc::SIGBUS || sig == libc::SIGSEGV, "unexpected fault signal {sig}");
    }
}
