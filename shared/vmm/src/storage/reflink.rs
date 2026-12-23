// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Prefer native extent cloning and fall back to a sparse userspace overlay.

use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

use super::{BlockBackend, BlockFlushMode, CowOverlayBackend, open_image, raw_backend};
use crate::machine::DiskCowMode;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThrowawayImageMode {
    Reflink,
    CowOverlay,
}

/// Create an empty, private scratch file in `dir` which disappears on the last close. Where the filesystem
/// can, it never has a name, so a crash has nothing to leave behind.
pub fn create_unlinked_delta(dir: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    match OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_TMPFILE | libc::O_EXCL | libc::O_CLOEXEC)
        .open(dir)
    {
        // NFS and a few others have no such files.
        Err(err) if matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL)) => {}
        made => return made,
    }
    let nonce = RandomState::new().hash_one(std::process::id());
    let path = dir.join(format!(".guesthouse-{nonce:016x}"));
    let delta = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)?;
    fs::remove_file(path)?;
    Ok(delta)
}

/// Open a writable throwaway disk on `base_path`, which is only read. What is written goes to the file
/// `scratch` makes, asked for once the image is known to be one. It is empty and has no name, so
/// shutdown (including abrupt process exit) needs no cleanup.
pub fn open_throwaway_backend(
    base_path: &Path,
    scratch: impl FnOnce() -> io::Result<File>,
    mode: DiskCowMode,
    serial: String,
    flush_mode: BlockFlushMode,
    nocache: bool,
) -> io::Result<(Arc<dyn BlockBackend>, ThrowawayImageMode)> {
    throwaway_on(base_path, scratch, false, mode, serial, flush_mode, nocache)
}

/// The same for a run that more than one VMM serves, one after the other, all with the same `scratch`. The
/// first gets it empty, and each other one as the last left it, killed or not.
#[cfg(target_os = "linux")]
pub(super) fn open_kept_throwaway(
    base_path: &Path,
    scratch: impl FnOnce() -> io::Result<File>,
    mode: DiskCowMode,
    serial: String,
    flush_mode: BlockFlushMode,
    nocache: bool,
) -> io::Result<Arc<dyn BlockBackend>> {
    throwaway_on(base_path, scratch, true, mode, serial, flush_mode, nocache).map(|(backend, _)| backend)
}

fn throwaway_on(
    base_path: &Path,
    scratch: impl FnOnce() -> io::Result<File>,
    keep: bool,
    mode: DiskCowMode,
    serial: String,
    flush_mode: BlockFlushMode,
    nocache: bool,
) -> io::Result<(Arc<dyn BlockBackend>, ThrowawayImageMode)> {
    let base = open_image(base_path, true)?;
    let scratch = scratch()?;
    let copied = match scratch.metadata()?.len() {
        0 => mode != DiskCowMode::Overlay && crate::os::reflink_file(base.as_raw_fd(), scratch.as_raw_fd())?,
        // An overlay is longer, by its map.
        begun => keep && begun == base.metadata()?.len(),
    };
    if copied {
        // The image stays claimed for the run, as it is under an overlay.
        let (backend, _) = raw_backend(scratch, Some(base), serial, flush_mode, nocache, false)?;
        return Ok((backend, ThrowawayImageMode::Reflink));
    }
    if mode == DiskCowMode::Reflink {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the filesystem can't share an image's blocks with a copy",
        ));
    }

    let (base, _) = raw_backend(base, None, serial, flush_mode, nocache, true)?;
    crate::os::configure_disk_nocache(scratch.as_raw_fd(), nocache);
    let overlay = if keep { CowOverlayBackend::kept } else { CowOverlayBackend::new };
    let backend = overlay(base, scratch, flush_mode)?;
    Ok((Arc::new(backend), ThrowawayImageMode::CowOverlay))
}
