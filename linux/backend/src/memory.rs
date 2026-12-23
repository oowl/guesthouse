//! How the host reaches memory it shares with the guest.

use crate::BackendError;
use std::fmt;
use std::io;
use std::ops::Range;
use std::os::fd::{BorrowedFd, OwnedFd};

/// Default guest physical base address for the shared memory window on wide-address CPUs.
pub const WINDOW_BASE: u64 = 1 << 40;

/// How big the window is: 64 GiB, which QEMU is told too. It is sized, not filled, so it costs RAM only
/// as far as the guest's locked allocations go.
pub const WINDOW_SIZE: u64 = 64 << 30;

/// Computes the shared window GPA for the current host CPU's physical address width.
/// CPUs limited to 39 physical bits cannot map memory at [`WINDOW_BASE`].
pub fn window_base() -> u64 {
    window_base_for(cpu_phys_bits())
}

/// Places the window at [`WINDOW_BASE`] when `bits > 40`, otherwise at the midpoint of the GPA space.
pub fn window_base_for(bits: u32) -> u64 {
    if bits > 40 { WINDOW_BASE } else { 1u64 << (bits.clamp(37, 40) - 1) }
}

fn cpu_phys_bits() -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        const EXT_MAX_LEAF: u32 = 0x8000_0000;
        const EXT_ADDR_SIZES: u32 = 0x8000_0008;
        #[allow(unused_unsafe)]
        let max_ext = unsafe { std::arch::x86_64::__cpuid(EXT_MAX_LEAF) }.eax;
        if max_ext >= EXT_ADDR_SIZES {
            #[allow(unused_unsafe)]
            return unsafe { std::arch::x86_64::__cpuid(EXT_ADDR_SIZES) }.eax & 0xff;
        }
    }
    48
}

/// Why shared memory couldn't be reached. Nothing panics over these, as the address may have come
/// from a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
    /// This address isn't in the window, or isn't aligned for the access.
    Outside(u64),
    /// The window's file can't be opened, which the log says more about.
    Unavailable,
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Outside(address) => write!(f, "{address:#x} is not usable in the shared window"),
            Self::Unavailable => f.write_str("the shared window is not available"),
        }
    }
}

impl std::error::Error for MemoryError {}

impl From<MemoryError> for BackendError {
    fn from(error: MemoryError) -> Self {
        Self::new(error.to_string())
    }
}

/// Guest pages mapped side by side in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagesView {
    pub host_address: u64,
    pub size: u64,
}

/// Some bytes of a file, by where they start in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRange {
    pub offset: u64,
    pub length: u64,
}

/// The file behind host memory, and the parts of it that memory shows, in the order it shows them.
#[derive(Debug, Clone)]
pub struct FilePages<'a> {
    pub file: BorrowedFd<'a>,
    pub ranges: Vec<FileRange>,
}

impl FilePages<'_> {
    /// How many bytes the ranges cover together.
    pub fn size(&self) -> u64 {
        self.ranges.iter().map(|range| range.length).sum()
    }
}

/// Whether all of `length` bytes at `address` are in `window`.
pub fn in_window(window: &Range<u64>, address: u64, length: u64) -> bool {
    address >= window.start && address.checked_add(length).is_some_and(|end| end <= window.end)
}

/// The shared window and the guest's RAM. Addresses are guest physical.
///
/// Fences live in the window, where guest and GPU read them while the host writes, so the 64-bit
/// accesses must each be a single one.
pub trait GuestMemory {
    /// The guest physical addresses the window covers.
    fn window(&self) -> Result<Range<u64>, MemoryError>;

    fn read_u64(&self, address: u64) -> Result<u64, MemoryError>;

    fn write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError>;

    /// A 32-bit field, which the GPU may read while it changes, so this is a single store too.
    fn write_u32(&mut self, address: u64, value: u32) -> Result<(), MemoryError>;

    /// Copies bytes out of the window, as far as `out` goes or the window does. Returns how many,
    /// which is none for an address outside it.
    fn read_bytes(&self, address: u64, out: &mut [u8]) -> usize;

    fn zero(&mut self, address: u64, length: u64) -> Result<(), MemoryError>;

    /// Where `length` bytes at a window address are in this process. All of them must be in the
    /// window.
    fn host_address(&self, address: u64, length: u64) -> Result<u64, MemoryError>;

    /// Maps scattered guest pages, by page number, at consecutive addresses here.
    fn map_pages(&mut self, pages: &[u64]) -> io::Result<PagesView>;

    fn unmap_pages(&mut self, view: PagesView);

    /// Whether any view from [`Self::map_pages`] is still mapped, whoever has it. While one is, this
    /// process or a card can write to guest RAM.
    fn holds_pages(&self) -> bool;

    /// The file behind `size` bytes of host memory this gave out, from [`Self::host_address`] or
    /// [`Self::map_pages`], when it knows one. A GPU driver may take pages from the file more
    /// cheaply than from the mapping.
    fn file_pages(&self, _host_address: u64, _size: u64) -> Option<FilePages<'_>> {
        None
    }

    /// Copies bytes out of a view, as far as `out` goes or the view does. Returns how many.
    fn read_view(&self, view: PagesView, offset: u64, out: &mut [u8]) -> usize;

    /// A 32-bit field in a view, as a single store for the same reason as [`Self::write_u32`].
    /// Does nothing past the end of the view.
    fn write_view_u32(&mut self, view: PagesView, offset: u64, value: u32);

    /// Memory of this process that a viewer can share: a file of `size` bytes, and where it's mapped
    /// here. A viewer whose screen is on another GPU gets its frames in these.
    fn host_buffer(&mut self, _size: u64) -> io::Result<HostBuffer> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Unmaps a buffer from [`Self::host_buffer`]. The file stays for whoever still holds it.
    fn release_host_buffer(&mut self, _address: u64, _size: u64) {}

    /// Lays `length` bytes of `file` over this process's view of the window at `address`, so reads
    /// and writes there reach the file from then on. See the core's `window_lock`.
    fn overlay_window(
        &mut self,
        _address: u64,
        _length: u64,
        _file: std::os::fd::BorrowedFd<'_>,
    ) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Puts the window's own pages back over a range [`Self::overlay_window`] laid a file over.
    fn restore_window(&mut self, _address: u64, _length: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Memory from [`GuestMemory::host_buffer`].
#[derive(Debug)]
pub struct HostBuffer {
    pub file: OwnedFd,
    pub host_address: u64,
    /// How long the file is: the size asked for, rounded up to whole pages of this PC, so a driver
    /// can take the file's pages themselves.
    pub length: u64,
}
