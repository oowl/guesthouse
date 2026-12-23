// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! QEMU-compatible `fw_cfg` MMIO + DMA device (`0x0902_0000`, `qemu,fw-cfg-mmio`)
//! required by EDK2 `ArmVirtQemu` and Linux `qemu_fw_cfg`.
//!
//! Wire semantics match QEMU `hw/nvram/fw_cfg.c` (`DEVICE_BIG_ENDIAN` on ARM64 LE guests):
//! - `+0x00` Data register (1/2/4/8 B reads returning stream bytes in host-memory order).
//! - `+0x08` Selector register (16-bit big-endian write selecting key and resetting cursor).
//! - `+0x10` DMA register (64-bit big-endian read returns `"QEMU CFG"`, 64-bit BE write or
//!   split 32-bit BE writes to `+0x10` high then `+0x14` low trigger DMA).

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;

use crate::mem::GuestMemory;
use crate::pci::PciBdf;
use crate::traits::MmioDevice;

// Standard QEMU fw_cfg selectors.
pub const FW_CFG_SIGNATURE: u16 = 0x0000;
pub const FW_CFG_ID: u16 = 0x0001;
pub const FW_CFG_NOGRAPHIC: u16 = 0x0004;
pub const FW_CFG_NB_CPUS: u16 = 0x0005;
pub const FW_CFG_KERNEL_SIZE: u16 = 0x0008;
pub const FW_CFG_INITRD_SIZE: u16 = 0x000b;
pub const FW_CFG_BOOT_MENU: u16 = 0x000e;
pub const FW_CFG_MAX_CPUS: u16 = 0x000f;
pub const FW_CFG_KERNEL_DATA: u16 = 0x0011;
pub const FW_CFG_INITRD_DATA: u16 = 0x0012;
pub const FW_CFG_CMDLINE_SIZE: u16 = 0x0014;
pub const FW_CFG_CMDLINE_DATA: u16 = 0x0015;
pub const FW_CFG_SETUP_SIZE: u16 = 0x0016;
pub const FW_CFG_SETUP_DATA: u16 = 0x0017;
pub const FW_CFG_FILE_DIR: u16 = 0x0019;
pub const FW_CFG_FILE_FIRST: u16 = 0x0020;

/// Maximum direct-boot kernel image size accepted via `fw_cfg` (256 MiB).
pub const MAX_KERNEL_BYTES: usize = 256 * 1024 * 1024;
/// Maximum direct-boot initrd image size accepted via `fw_cfg` (1 GiB).
pub const MAX_INITRD_BYTES: usize = 1024 * 1024 * 1024;
/// Maximum direct-boot kernel command line size including trailing NUL (64 KiB).
pub const MAX_CMDLINE_BYTES: usize = 64 * 1024;

// Feature flags in FW_CFG_ID.
const FW_CFG_VERSION: u32 = 0x01;
const FW_CFG_VERSION_DMA: u32 = 0x02;

// DMA control bits (big-endian u32 in FWCfgDmaAccess).
const FW_CFG_DMA_CTL_ERROR: u32 = 0x01;
const FW_CFG_DMA_CTL_READ: u32 = 0x02;
const FW_CFG_DMA_CTL_SKIP: u32 = 0x04;
const FW_CFG_DMA_CTL_SELECT: u32 = 0x08;
const FW_CFG_DMA_CTL_WRITE: u32 = 0x10;

// Register offsets inside the 24-byte MMIO window.
const REG_DATA: u64 = 0x00;
const REG_SELECTOR: u64 = 0x08;
const REG_DMA_HI: u64 = 0x10;
const REG_DMA_LO: u64 = 0x14;

/// Maximum filename length in a 64-byte `FWCfgFile` directory entry (including trailing NUL).
const FW_CFG_MAX_FILE_PATH: usize = 56;
/// Bounded chunk size for streaming DMA reads without whole-transfer host allocations.
const FW_CFG_DMA_CHUNK_SIZE: usize = 64 * 1024;
static FW_CFG_ZERO_CHUNK: [u8; FW_CFG_DMA_CHUNK_SIZE] = [0u8; FW_CFG_DMA_CHUNK_SIZE];

/// Callback invoked after a guest completes a DMA write to a writable `fw_cfg` file.
///
/// The slice contains the full file buffer after the write has been applied. The callback is
/// invoked in commit order without the `FwCfg` state mutex, so it may read `FwCfg` again.
pub type FwCfgWriteCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;

type SelectHandler = Box<dyn Fn(&mut [u8]) + Send + Sync>;
type BufferWrite = Box<dyn Fn(usize, &[u8]) + Send + Sync>;

enum WriteHandler {
    Deferred(FwCfgWriteCallback),
    Buffer(BufferWrite),
}

struct FwCfgFileEntry {
    data: Vec<u8>,
    on_select: Option<SelectHandler>,
    on_write: Option<WriteHandler>,
}

enum FwCfgEntry {
    Bytes(Vec<u8>),
    Named(String),
    File { file: File, len: usize },
}

enum ReadSource<'a> {
    Bytes(&'a [u8]),
    File { file: &'a File, len: usize },
}

impl ReadSource<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::File { len, .. } => *len,
        }
    }
}

impl FwCfgEntry {
    fn source<'a>(&'a self, files: &'a BTreeMap<String, FwCfgFileEntry>) -> ReadSource<'a> {
        match self {
            Self::Bytes(bytes) => ReadSource::Bytes(bytes),
            Self::Named(name) => ReadSource::Bytes(&files[name].data),
            Self::File { file, len } => ReadSource::File { file, len: *len },
        }
    }
}

fn read_file_exact_at(file: &File, offset: u64, mut dst: &mut [u8]) -> io::Result<()> {
    let mut pos = offset;
    while !dst.is_empty() {
        match file.read_at(dst, pos) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "fw_cfg backing file truncated during read",
                ));
            }
            Ok(n) => {
                pos = pos
                    .checked_add(n as u64)
                    .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "fw_cfg file offset overflow"))?;
                dst = &mut dst[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn open_boot_file(
    path: &Path,
    label: &str,
    max_bytes: usize,
    allow_empty: bool,
) -> io::Result<(File, usize)> {
    // O_NONBLOCK prevents hanging if `path` is a FIFO before we check `is_file()`.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, format!("{label} path is not a regular file")));
    }
    let len_u64 = meta.len();
    if !allow_empty && len_u64 == 0 {
        return Err(io::Error::new(ErrorKind::InvalidInput, format!("{label} image is empty")));
    }
    if len_u64 > max_bytes as u64 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{label} size {len_u64} exceeds cap {max_bytes}"),
        ));
    }
    let len = usize::try_from(len_u64)
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, format!("{label} size overflows usize")))?;
    Ok((file, len))
}

fn is_direct_boot_selector(selector: u16) -> bool {
    matches!(
        selector,
        FW_CFG_KERNEL_SIZE
            | FW_CFG_INITRD_SIZE
            | FW_CFG_KERNEL_DATA
            | FW_CFG_INITRD_DATA
            | FW_CFG_CMDLINE_SIZE
            | FW_CFG_CMDLINE_DATA
            | FW_CFG_SETUP_SIZE
            | FW_CFG_SETUP_DATA
    )
}

struct FwCfgInner {
    entries: BTreeMap<u16, FwCfgEntry>,
    files: BTreeMap<String, FwCfgFileEntry>,
    pending_writes: VecDeque<(FwCfgWriteCallback, Vec<u8>)>,
    cur_selector: u16,
    cur_offset: usize,
    dma_addr_hi: u64,
    /// Reusable bounded <= 64 KiB bounce buffer for streaming `FwCfgEntry::File` over DMA.
    dma_buf: Vec<u8>,
}

impl FwCfgInner {
    fn new(num_cpus: u32) -> Self {
        let mut inner = Self {
            entries: BTreeMap::new(),
            files: BTreeMap::new(),
            pending_writes: VecDeque::new(),
            cur_selector: 0,
            cur_offset: 0,
            dma_addr_hi: 0,
            dma_buf: Vec::new(),
        };
        inner.entries.insert(FW_CFG_SIGNATURE, FwCfgEntry::Bytes(b"QEMU".to_vec()));
        inner.entries.insert(
            FW_CFG_ID,
            FwCfgEntry::Bytes((FW_CFG_VERSION | FW_CFG_VERSION_DMA).to_le_bytes().to_vec()),
        );
        inner.entries.insert(FW_CFG_NOGRAPHIC, FwCfgEntry::Bytes(1u16.to_le_bytes().to_vec()));
        let cpus = (num_cpus.min(u32::from(u16::MAX)) as u16).to_le_bytes().to_vec();
        inner.entries.insert(FW_CFG_NB_CPUS, FwCfgEntry::Bytes(cpus.clone()));
        inner.entries.insert(FW_CFG_BOOT_MENU, FwCfgEntry::Bytes(1u16.to_le_bytes().to_vec()));
        inner.entries.insert(FW_CFG_MAX_CPUS, FwCfgEntry::Bytes(cpus));
        // Default EDK2 boot timeouts (0 seconds; skips 5 s FrontPage countdown).
        inner.add_file("etc/boot-fail-wait", 0u32.to_le_bytes().to_vec());
        inner.add_file("etc/boot-menu-wait", 0u16.to_le_bytes().to_vec());
        inner
    }

    fn add_file(&mut self, name: &str, data: Vec<u8>) {
        self.add_file_entry(name, FwCfgFileEntry { data, on_select: None, on_write: None });
    }

    fn add_file_entry(&mut self, name: &str, entry: FwCfgFileEntry) {
        self.files.insert(name.to_owned(), entry);
        self.rebuild_file_dir();
    }

    fn remove_file(&mut self, name: &str) {
        if self.files.remove(name).is_some() {
            self.rebuild_file_dir();
        }
    }

    fn rebuild_file_dir(&mut self) {
        // Remove previous dynamic file selectors (>= FW_CFG_FILE_FIRST).
        self.entries.retain(|&k, _| k < FW_CFG_FILE_FIRST);

        let count = self.files.len() as u32;
        let mut dir = Vec::with_capacity(4 + self.files.len() * 64);
        dir.extend_from_slice(&count.to_be_bytes());

        // BTreeMap iterates in sorted lexicographic order, matching QEMU.
        let mut next_sel = FW_CFG_FILE_FIRST;
        for (name, file_entry) in &self.files {
            let sel = next_sel;
            next_sel = next_sel.wrapping_add(1);
            let size_be = (file_entry.data.len() as u32).to_be_bytes();
            let sel_be = sel.to_be_bytes();
            let mut name_buf = [0u8; FW_CFG_MAX_FILE_PATH];
            let copy_len = name.len().min(FW_CFG_MAX_FILE_PATH - 1);
            name_buf[..copy_len].copy_from_slice(&name.as_bytes()[..copy_len]);

            dir.extend_from_slice(&size_be);
            dir.extend_from_slice(&sel_be);
            dir.extend_from_slice(&0u16.to_be_bytes());
            dir.extend_from_slice(&name_buf);

            self.entries.insert(sel, FwCfgEntry::Named(name.clone()));
        }

        self.entries.insert(FW_CFG_FILE_DIR, FwCfgEntry::Bytes(dir));
    }

    fn select(&mut self, key: u16) {
        self.cur_selector = key;
        self.cur_offset = 0;
        if let Some(FwCfgEntry::Named(name)) = self.entries.get(&key)
            && let Some(FwCfgFileEntry { data, on_select: Some(select), .. }) = self.files.get_mut(name)
        {
            select(data);
        }
    }

    fn read_bytes(&mut self, dst: &mut [u8]) {
        let Some(entry) = self.entries.get(&self.cur_selector) else {
            return;
        };
        let source = entry.source(&self.files);
        let avail = source.len().saturating_sub(self.cur_offset).min(dst.len());
        if avail == 0 {
            return;
        }
        match source {
            ReadSource::Bytes(bytes) => {
                dst[..avail].copy_from_slice(&bytes[self.cur_offset..self.cur_offset + avail]);
            }
            ReadSource::File { file, .. } => {
                if read_file_exact_at(file, self.cur_offset as u64, &mut dst[..avail]).is_err() {
                    dst[..avail].fill(0);
                }
            }
        }
        self.cur_offset += avail;
    }

    /// Return whether this descriptor queued a callback. Reads never enter the dispatcher.
    fn execute_dma(&mut self, mem: &GuestMemory, dma_gpa: u64) -> bool {
        fence(Ordering::Acquire);
        let mut req = [0u8; 16];
        if mem.read_bytes(dma_gpa, &mut req).is_none() {
            return false;
        }
        let control = u32::from_be_bytes([req[0], req[1], req[2], req[3]]);
        let length = u32::from_be_bytes([req[4], req[5], req[6], req[7]]) as usize;
        let address =
            u64::from_be_bytes([req[8], req[9], req[10], req[11], req[12], req[13], req[14], req[15]]);

        if (control & FW_CFG_DMA_CTL_SELECT) != 0 {
            self.select((control >> 16) as u16);
        }

        let is_read = (control & FW_CFG_DMA_CTL_READ) != 0;
        let is_skip = (control & FW_CFG_DMA_CTL_SKIP) != 0;
        let is_write = (control & FW_CFG_DMA_CTL_WRITE) != 0;

        let mut error = false;
        let mut queued = false;
        if is_write {
            if is_read || is_skip {
                error = true;
            } else if let Some(FwCfgEntry::Named(name)) = self.entries.get(&self.cur_selector)
                && let Some(FwCfgFileEntry { data, on_write: Some(on_write), .. }) = self.files.get_mut(name)
            {
                match self.cur_offset.checked_add(length) {
                    Some(end) if end <= data.len() => {
                        if length > 0 {
                            if mem.checked_offset(address, length).is_none()
                                || mem.read_bytes(address, &mut data[self.cur_offset..end]).is_none()
                            {
                                error = true;
                            } else {
                                match on_write {
                                    WriteHandler::Deferred(callback) => {
                                        self.pending_writes.push_back((Arc::clone(callback), data.clone()));
                                        queued = true;
                                    }
                                    WriteHandler::Buffer(write) => {
                                        write(self.cur_offset, &data[self.cur_offset..end]);
                                    }
                                }
                                self.cur_offset = end;
                            }
                        }
                    }
                    _ => error = true,
                }
            } else {
                // Guest DMA writes are not supported for read-only or missing firmware config items.
                error = true;
            }
        } else if is_read {
            if length > 0 {
                // Validate full `[address, address + length)` bounds before writing any bytes,
                // then stream entry bytes and trailing zeros in bounded <= 64 KiB chunks so
                // large `-kernel`/`-initrd` transfers succeed with O(64 KiB) host memory.
                if mem.checked_offset(address, length).is_none() {
                    error = true;
                } else {
                    let mut written = 0usize;
                    if let Some(entry) = self.entries.get(&self.cur_selector) {
                        let source = entry.source(&self.files);
                        let avail = source.len().saturating_sub(self.cur_offset).min(length);
                        match source {
                            ReadSource::Bytes(bytes) => {
                                while written < avail {
                                    let n = (avail - written).min(FW_CFG_DMA_CHUNK_SIZE);
                                    let Some(dst_gpa) = address.checked_add(written as u64) else {
                                        error = true;
                                        break;
                                    };
                                    let src =
                                        &bytes[self.cur_offset + written..self.cur_offset + written + n];
                                    if mem.write_bytes(dst_gpa, src).is_none() {
                                        error = true;
                                        break;
                                    }
                                    written += n;
                                }
                            }
                            ReadSource::File { file, .. } => {
                                if avail > 0 {
                                    if self.dma_buf.len() < FW_CFG_DMA_CHUNK_SIZE {
                                        self.dma_buf.resize(FW_CFG_DMA_CHUNK_SIZE, 0);
                                    }
                                    while written < avail {
                                        let n = (avail - written).min(FW_CFG_DMA_CHUNK_SIZE);
                                        let Some(dst_gpa) = address.checked_add(written as u64) else {
                                            error = true;
                                            break;
                                        };
                                        let file_off = (self.cur_offset + written) as u64;
                                        if read_file_exact_at(file, file_off, &mut self.dma_buf[..n]).is_err()
                                            || mem.write_bytes(dst_gpa, &self.dma_buf[..n]).is_none()
                                        {
                                            error = true;
                                            break;
                                        }
                                        written += n;
                                    }
                                }
                            }
                        }
                        if !error {
                            self.cur_offset = self.cur_offset.saturating_add(length);
                        }
                    }
                    while !error && written < length {
                        let n = (length - written).min(FW_CFG_DMA_CHUNK_SIZE);
                        let Some(dst_gpa) = address.checked_add(written as u64) else {
                            error = true;
                            break;
                        };
                        if mem.write_bytes(dst_gpa, &FW_CFG_ZERO_CHUNK[..n]).is_none() {
                            error = true;
                            break;
                        }
                        written += n;
                    }
                }
            }
        } else if is_skip {
            self.cur_offset = self.cur_offset.saturating_add(length);
        }

        let status = if error { FW_CFG_DMA_CTL_ERROR } else { 0 };
        fence(Ordering::Release);
        let _ = mem.write_bytes(dma_gpa, &status.to_be_bytes());
        queued
    }
}

/// QEMU-compatible `fw_cfg` MMIO+DMA peripheral.
pub struct FwCfg {
    mem: Arc<GuestMemory>,
    inner: Mutex<FwCfgInner>,
    callback_dispatcher: (Mutex<Option<ThreadId>>, Condvar),
}

impl FwCfg {
    /// Create a new `fw_cfg` instance configured for `num_cpus` and backed by `mem` for DMA.
    pub fn new(num_cpus: u32, mem: Arc<GuestMemory>) -> Self {
        Self {
            mem,
            inner: Mutex::new(FwCfgInner::new(num_cpus)),
            callback_dispatcher: (Mutex::new(None), Condvar::new()),
        }
    }

    /// Register or replace a named firmware configuration file (e.g. `"opt/com.ruxn.guesthouse/tso"`).
    pub fn add_file(&self, name: &str, data: Vec<u8>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).add_file(name, data);
    }

    /// Register or replace a writable named firmware configuration file (e.g. `"etc/ramfb"`).
    ///
    /// Guest DMA writes (`FW_CFG_DMA_CTL_WRITE`) within `initial.len()` update the backing buffer
    /// and invoke `on_write` with the full updated buffer after releasing the `FwCfg` mutex.
    pub fn add_writable_file(&self, name: &str, initial: Vec<u8>, on_write: FwCfgWriteCallback) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).add_file_entry(
            name,
            FwCfgFileEntry {
                data: initial,
                on_select: None,
                on_write: Some(WriteHandler::Deferred(on_write)),
            },
        );
    }

    /// Snapshot a device-owned buffer when selected via PIO, MMIO or DMA. Optional
    /// writes update that buffer synchronously so a later select sees all committed
    /// bytes, even while unrelated deferred callbacks are pending. Both hooks run
    /// under the fw_cfg mutex and must only access local state, never re-enter fw_cfg.
    pub(crate) fn add_dynamic_file(
        &self,
        name: &str,
        len: usize,
        on_select: impl Fn(&mut [u8]) + Send + Sync + 'static,
        on_write: Option<BufferWrite>,
    ) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).add_file_entry(
            name,
            FwCfgFileEntry {
                data: vec![0; len],
                on_select: Some(Box::new(on_select)),
                on_write: on_write.map(WriteHandler::Buffer),
            },
        );
    }

    /// Drop the selected entry, a half-written DMA address and everything the guest wrote to
    /// device-owned files. Call with all vCPUs parked, so no DMA or callback is in flight.
    pub fn reset(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.cur_selector = 0;
        st.cur_offset = 0;
        st.dma_addr_hi = 0;
        st.pending_writes.clear();
        for file in st.files.values_mut() {
            if matches!(file.on_write, Some(WriteHandler::Deferred(_))) {
                file.data.fill(0);
            }
        }
    }

    /// Select a `fw_cfg` entry and reset its stream cursor to offset 0 (used by x86_64 PIO).
    pub fn select_selector(&self, selector: u16) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).select(selector);
    }

    /// Read up to 8 stream bytes from the currently selected `fw_cfg` entry in little-endian
    /// register order (used by x86_64 PIO and ARM64 MMIO data reads).
    pub fn read_data_bytes(&self, size: usize) -> u64 {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = size.min(8);
        let mut bytes = [0u8; 8];
        st.read_bytes(&mut bytes[..n]);
        u64::from_le_bytes(bytes)
    }

    /// Execute a `fw_cfg` DMA descriptor at guest physical address `addr` immediately
    /// (used by x86_64 PIO DMA port writes).
    pub fn write_dma_addr(&self, addr: u64) {
        let queued = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.dma_addr_hi = 0;
            st.execute_dma(&self.mem, addr)
        };
        if queued {
            self.dispatch_callbacks();
        }
    }

    // Writers enqueue under `inner`, release it, then serialize callback dispatch in
    // FIFO commit order without holding `inner`. Same-thread re-entrant writable DMA
    // returns immediately because its queued callback is drained by the outer frame.
    fn dispatch_callbacks(&self) {
        struct DispatchGuard<'a>(&'a (Mutex<Option<ThreadId>>, Condvar));
        impl Drop for DispatchGuard<'_> {
            fn drop(&mut self) {
                let mut owner = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
                *owner = None;
                self.0.1.notify_all();
            }
        }

        let me = std::thread::current().id();
        {
            let mut owner = self.callback_dispatcher.0.lock().unwrap_or_else(|e| e.into_inner());
            if *owner == Some(me) {
                return;
            }
            while owner.is_some() {
                owner = self.callback_dispatcher.1.wait(owner).unwrap_or_else(|e| e.into_inner());
            }
            *owner = Some(me);
        }
        let _guard = DispatchGuard(&self.callback_dispatcher);
        loop {
            let next = self.inner.lock().unwrap_or_else(|e| e.into_inner()).pending_writes.pop_front();
            let Some((on_write, snapshot)) = next else { break };
            on_write(&snapshot);
        }
    }

    /// Convenience helper registering a UTF-8 string file (without trailing NUL, matching QEMU `-fw_cfg string=`).
    pub fn add_string(&self, name: &str, value: &str) {
        self.add_file(name, value.as_bytes().to_vec());
    }

    /// Configure QEMU-compatible direct Linux boot selectors (`FW_CFG_KERNEL_*`,
    /// `FW_CFG_INITRD_*`, `FW_CFG_CMDLINE_*`, `FW_CFG_SETUP_*`) consumed by EDK2
    /// `ArmVirtQemu` `QemuKernelLoaderFsDxe`.
    ///
    /// Kernel and initrd files are streamed on demand via `FileExt::read_at` in bounded
    /// `<= 64 KiB` chunks without duplicating the images onto the VMM heap.
    pub fn set_direct_boot(
        &self,
        kernel: &Path,
        initrd: Option<&Path>,
        cmdline: Option<&str>,
    ) -> io::Result<()> {
        let (kernel_file, kernel_len) = open_boot_file(kernel, "kernel", MAX_KERNEL_BYTES, false)?;
        let opened_initrd = match initrd {
            Some(path) => Some(open_boot_file(path, "initrd", MAX_INITRD_BYTES, true)?),
            None => None,
        };
        let cmdline_bytes = match cmdline {
            Some(text) => {
                if text.as_bytes().contains(&0) {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "kernel cmdline must not contain embedded NUL bytes",
                    ));
                }
                let wire_len = text.len().saturating_add(1);
                if wire_len > MAX_CMDLINE_BYTES {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        format!("kernel cmdline size {wire_len} exceeds cap {MAX_CMDLINE_BYTES}"),
                    ));
                }
                let mut buf = Vec::with_capacity(wire_len);
                buf.extend_from_slice(text.as_bytes());
                buf.push(0);
                Some(buf)
            }
            None => None,
        };

        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.entries.insert(FW_CFG_KERNEL_SIZE, FwCfgEntry::Bytes((kernel_len as u32).to_le_bytes().to_vec()));
        st.entries.insert(FW_CFG_KERNEL_DATA, FwCfgEntry::File { file: kernel_file, len: kernel_len });

        match opened_initrd {
            Some((file, len)) if len > 0 => {
                st.entries.insert(FW_CFG_INITRD_SIZE, FwCfgEntry::Bytes((len as u32).to_le_bytes().to_vec()));
                st.entries.insert(FW_CFG_INITRD_DATA, FwCfgEntry::File { file, len });
            }
            _ => {
                st.entries.insert(FW_CFG_INITRD_SIZE, FwCfgEntry::Bytes(0u32.to_le_bytes().to_vec()));
                st.entries.remove(&FW_CFG_INITRD_DATA);
            }
        }

        match cmdline_bytes {
            Some(buf) => {
                let sz = (buf.len() as u32).to_le_bytes().to_vec();
                st.entries.insert(FW_CFG_CMDLINE_SIZE, FwCfgEntry::Bytes(sz));
                st.entries.insert(FW_CFG_CMDLINE_DATA, FwCfgEntry::Bytes(buf));
            }
            None => {
                st.entries.insert(FW_CFG_CMDLINE_SIZE, FwCfgEntry::Bytes(0u32.to_le_bytes().to_vec()));
                st.entries.remove(&FW_CFG_CMDLINE_DATA);
            }
        }

        st.entries.insert(FW_CFG_SETUP_SIZE, FwCfgEntry::Bytes(0u32.to_le_bytes().to_vec()));
        st.entries.insert(FW_CFG_SETUP_DATA, FwCfgEntry::Bytes(Vec::new()));
        if is_direct_boot_selector(st.cur_selector) {
            st.cur_offset = 0;
        }
        Ok(())
    }

    /// Set or clear the EDK2 `"bootorder"` `fw_cfg` file.
    ///
    /// When `entries` is empty, `"bootorder"` is removed if previously registered; otherwise
    /// EDK2 expects newline-terminated OpenFirmware paths followed by one NUL.
    pub fn set_bootorder(&self, entries: &[String]) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if entries.is_empty() {
            st.remove_file("bootorder");
        } else {
            let mut body = entries.join("\n");
            body.push_str("\n\0");
            st.add_file("bootorder", body.into_bytes());
        }
    }
}

fn format_pci_slot(bdf: PciBdf) -> String {
    if bdf.func == 0 { format!("{:x}", bdf.dev) } else { format!("{:x},{:x}", bdf.dev, bdf.func) }
}

/// Format an OpenFirmware PCI AHCI/SATA device path matching EDK2 `QemuBootOrderLib`
/// (`Sata(port, 0xFFFF, 0)`).
pub fn ofw_pci_sata_path(bdf: PciBdf, port: u8) -> String {
    format!("/pci@i0cf8/pci8086,2922@{}/drive@{port}/disk@0", format_pci_slot(bdf))
}

/// Format an OpenFirmware PCI NVMe namespace device path matching EDK2 `QemuBootOrderLib`.
pub fn ofw_pci_nvme_path(bdf: PciBdf, nsid: u32) -> String {
    format!("/pci@i0cf8/nvme@{}/namespace@{nsid}", format_pci_slot(bdf))
}

/// Format an OpenFirmware PCI `virtio-blk-pci` device path matching EDK2 `QemuBootOrderLib`.
pub fn ofw_pci_virtio_blk_path(bdf: PciBdf) -> String {
    format!("/pci@i0cf8/scsi@{}/disk@0,0", format_pci_slot(bdf))
}

/// Format an OpenFirmware PCI xHCI USB Mass Storage device path matching EDK2 `QemuBootOrderLib`
/// (`USB(port - 1, 0)`).
pub fn ofw_pci_usb_storage_path(bdf: PciBdf, port: u8) -> String {
    format!("/pci@i0cf8/usb@{}/storage@{:x}/disk@0,0", format_pci_slot(bdf), port)
}

impl MmioDevice for FwCfg {
    fn read(&self, offset: u64, size: usize) -> u64 {
        match offset {
            REG_DATA => {
                // On ARM64 little-endian guests, QEMU's DEVICE_BIG_ENDIAN swaps the big-endian
                // shift-register output so the guest register holds stream bytes in little-endian
                // order (storing the register writes stream bytes [b0, b1, ...] in memory order).
                self.read_data_bytes(size)
            }
            REG_DMA_HI => {
                // DMA signature "QEMU CFG" in big-endian register order (swapped for LE guest).
                match size {
                    8 => u64::from_le_bytes(*b"QEMU CFG"),
                    4 => u64::from(u32::from_le_bytes(*b"QEMU")),
                    _ => 0,
                }
            }
            REG_DMA_LO => match size {
                4 => u64::from(u32::from_le_bytes(*b" CFG")),
                _ => 0,
            },
            _ => 0,
        }
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        let queued = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match offset {
                REG_SELECTOR => {
                    // Guest writes big-endian 16-bit selector via SwapBytes16/cpu_to_be16.
                    let key = match size {
                        2 => (value as u16).swap_bytes(),
                        4 => ((value & 0xffff) as u16).swap_bytes(),
                        1 => value as u16,
                        _ => (value as u16).swap_bytes(),
                    };
                    st.select(key);
                    false
                }
                REG_DMA_HI => {
                    if size == 8 {
                        let dma_gpa = value.swap_bytes();
                        st.dma_addr_hi = 0;
                        st.execute_dma(&self.mem, dma_gpa)
                    } else if size == 4 {
                        let hi = (value as u32).swap_bytes();
                        st.dma_addr_hi = u64::from(hi) << 32;
                        false
                    } else {
                        false
                    }
                }
                REG_DMA_LO if size == 4 => {
                    let lo = (value as u32).swap_bytes();
                    let dma_gpa = st.dma_addr_hi | u64::from(lo);
                    st.dma_addr_hi = 0;
                    st.execute_dma(&self.mem, dma_gpa)
                }
                _ => false,
            }
        };
        if queued {
            self.dispatch_callbacks();
        }
    }

    fn name(&self) -> &'static str {
        "fw_cfg"
    }
}
