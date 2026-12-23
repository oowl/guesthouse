//! Files and folders in a run folder that are this user's alone, whatever was planted at their names.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Removes a stale file, symlink, or directory without following top-level symlinks.
pub(super) fn remove_stale_path(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let _ = fs::remove_file(path);
        } else {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Creates (or tightens) a private `0o700` directory, first unlinking any symlink or non-directory
/// planted at `path` so permissions are never applied through a symlink outside `<run>`.
pub(super) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        fs::remove_file(path)?;
    }
    crate::context::make_private_folder(path)?;
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::other(format!("{} is not a private directory", path.display())));
    }
    Ok(())
}

/// Writes `content` to a newly created owner-only (`0600`) regular file after unlinking any stale
/// file or symlink at `path`, using `O_NOFOLLOW | O_CREAT | O_EXCL`.
pub(super) fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CREATE | rustix::fs::OFlags::EXCL;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    file.write_all(content)?;
    file.flush()
}
