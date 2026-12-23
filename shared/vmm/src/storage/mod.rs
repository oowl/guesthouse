// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Raw sparse disks and throwaway images for the VirtIO-Blk and NVMe controllers.

mod cow;
#[cfg(test)]
pub(crate) mod held_disk;
#[cfg(target_os = "linux")]
mod host_drive;
#[cfg(target_os = "linux")]
pub mod last_saves;
#[cfg(target_os = "linux")]
mod lock;
#[cfg(target_os = "linux")]
mod machine_disk;
#[cfg(target_os = "linux")]
mod nbd;
pub(crate) mod patience;
mod reflink;
#[cfg(target_os = "linux")]
mod sectors;
#[cfg(target_os = "linux")]
mod uring;

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;

pub use crate::virtio::{BlockBackend, BlockFlushMode, FileBlockBackend};
pub use cow::{COW_CLUSTER_SIZE, CowOverlayBackend};
#[cfg(target_os = "linux")]
pub use host_drive::{HostDriveBackend, open_handed_drive};
#[cfg(target_os = "linux")]
pub use machine_disk::open_machine_disk;
#[cfg(target_os = "linux")]
pub use nbd::NbdBackend;
pub use reflink::{ThrowawayImageMode, create_unlinked_delta, open_throwaway_backend};
#[cfg(target_os = "linux")]
pub use uring::IoUringBlockBackend;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RawBackendKind {
    IoUring,
    PreadvFallback,
}

pub(super) fn unsupported_qcow2() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "QCOW2 disk images are unsupported by the raw storage backend",
    )
}

pub(super) fn has_qcow2_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("qcow2"))
}

pub(super) fn check_raw_file(file: &File, size: u64) -> io::Result<()> {
    let mut magic = [0; 4];
    if size >= magic.len() as u64 {
        file.read_exact_at(&mut magic, 0)?;
        if &magic == b"QFI\xfb" {
            return Err(unsupported_qcow2());
        }
    }
    Ok(())
}

/// The raw image at `path`, checked on the descriptor that then serves the guest, so the file can't be
/// another one by then. On Linux it is claimed for as long as it is open, so nobody else writes to it.
fn open_image(path: &Path, read_only: bool) -> io::Result<File> {
    if has_qcow2_extension(path) {
        return Err(unsupported_qcow2());
    }
    let file = File::options()
        .read(true)
        .write(!read_only)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "disk image must be a regular file"));
    }
    check_raw_file(&file, meta.len())?;
    #[cfg(target_os = "linux")]
    lock::claim(&file, read_only)?;
    Ok(file)
}

/// Prefer a pool of Linux rings. Only ring setup errors qualify for fallback, so an
/// invalid image is always reported directly to the caller. `beside` is a file that stays open as long as
/// the backend does.
fn raw_backend(
    file: File,
    beside: Option<File>,
    serial: String,
    flush_mode: BlockFlushMode,
    nocache: bool,
    read_only: bool,
) -> io::Result<(Arc<dyn BlockBackend>, RawBackendKind)> {
    #[cfg(target_os = "linux")]
    if let Some(ring) = uring::try_setup()? {
        let backend = IoUringBlockBackend::with_ring(file, serial, flush_mode, nocache, read_only, ring)?
            .beside(beside);
        return Ok((Arc::new(backend), RawBackendKind::IoUring));
    }

    let backend = FileBlockBackend::from_file(file, serial, flush_mode, nocache, read_only)?.beside(beside);
    Ok((Arc::new(backend), RawBackendKind::PreadvFallback))
}

pub fn open_raw_backend(
    path: &Path,
    serial: String,
    flush_mode: BlockFlushMode,
    nocache: bool,
    read_only: bool,
) -> io::Result<(Arc<dyn BlockBackend>, RawBackendKind)> {
    raw_backend(open_image(path, read_only)?, None, serial, flush_mode, nocache, read_only)
}

/// How far an image is flushed.
#[derive(Default)]
pub(crate) struct Flushed {
    /// The generation of writes the last sync that succeeded has put on the disk.
    pub(crate) until: u64,
    /// One has failed. The kernel tells of a write it could not put on the disk once, and may have dropped it by
    /// then. So what comes later is still synced, and every flush goes on to say that not all is saved, as with
    /// QEMU: the guest and the end of the machine would take it for saved.
    pub(crate) lost: bool,
}

impl Flushed {
    pub(crate) fn said(&self) -> io::Result<()> {
        let lost = || io::Error::other("an earlier flush failed, and what was written before it may be lost");
        if self.lost { Err(lost()) } else { Ok(()) }
    }
}

fn check_range(capacity: u64, offset: u64, len: u64) -> io::Result<()> {
    if offset.checked_add(len).is_none_or(|end| end > capacity) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "I/O beyond disk capacity"));
    }
    Ok(())
}

fn checked_len<P>(capacity: u64, offset: u64, slices: &[(P, usize)]) -> io::Result<u64> {
    let len = slices
        .iter()
        .try_fold(0u64, |sum, (_, len)| sum.checked_add(*len as u64))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "I/O length overflow"))?;
    check_range(capacity, offset, len)?;
    Ok(len)
}

fn write_zeroes_at(file: &File, mut offset: u64, mut len: u64) -> io::Result<()> {
    static ZEROES: [u8; COW_CLUSTER_SIZE] = [0; COW_CLUSTER_SIZE];
    while len > 0 {
        let n = len.min(ZEROES.len() as u64);
        file.write_all_at(&ZEROES[..n as usize], offset)?;
        offset += n;
        len -= n;
    }
    Ok(())
}

const IOV_CAP: usize = 64;

/// Coalesce adjacent guest spans and finish short transfers before reusing the stack
/// array. Both the ring and the overlay's positioned syscalls complete synchronously.
fn transfer<P: Copy>(
    mut offset: u64,
    mut slices: &[(P, usize)],
    to_ptr: impl Fn(P) -> *mut u8,
    write: bool,
    mut issue: impl FnMut(u64, &[libc::iovec]) -> io::Result<usize>,
) -> io::Result<()> {
    let mut batch = [libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 }; IOV_CAP];
    while !slices.is_empty() {
        let mut count = 0;
        while count < batch.len() && !slices.is_empty() {
            let (raw, len) = slices[0];
            slices = &slices[1..];
            if len == 0 {
                continue;
            }
            let ptr = to_ptr(raw);
            if let Some(prev) = batch[..count].last_mut()
                && prev.iov_base.addr().checked_add(prev.iov_len) == Some(ptr.addr())
                && let Some(merged) = prev.iov_len.checked_add(len)
                && merged <= isize::MAX as usize
            {
                prev.iov_len = merged;
                continue;
            }
            batch[count] = libc::iovec { iov_base: ptr.cast(), iov_len: len };
            count += 1;
        }

        let mut remaining = &mut batch[..count];
        while !remaining.is_empty() {
            let mut n = match issue(offset, remaining) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other?,
            };
            if n == 0 {
                return Err(
                    if write { io::ErrorKind::WriteZero } else { io::ErrorKind::UnexpectedEof }.into()
                );
            }
            offset += n as u64;
            while n > 0 {
                let first = &mut remaining[0];
                if n < first.iov_len {
                    first.iov_base = first.iov_base.wrapping_byte_add(n);
                    first.iov_len -= n;
                    break;
                }
                n -= first.iov_len;
                remaining = &mut remaining[1..];
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
