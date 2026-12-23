//! A lock on a whole file that belongs to one opening of it, for a program that has to know whether a VM
//! has a disk. QEMU and `guesthouse-vmm` lock single bytes of a disk the same way.
//!
//! The older kind of lock belongs to the process and is gone once anything in it closes any opening of the
//! file, a copy on another thread included. This kind lasts as long as the opening it was taken through.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;

/// Locks all of `file` against every other opening, without waiting. The file has to be open to write.
/// Another's lock in the way is `ErrorKind::WouldBlock`.
pub fn lock(file: &File) -> io::Result<()> {
    set(file, libc::F_WRLCK)
}

/// Locks all of `file` against whoever wants a byte of it alone, without waiting. This is all that a file
/// open only to read can have, and says nothing of others that share it: ask [`is_locked_by_another`].
pub fn lock_shared(file: &File) -> io::Result<()> {
    set(file, libc::F_RDLCK)
}

pub fn unlock(file: &File) -> io::Result<()> {
    set(file, libc::F_UNLCK)
}

/// Whether another opening of the file, in this process or not, has a lock on any byte of it.
pub fn is_locked_by_another(file: &File) -> io::Result<bool> {
    let mut place = whole_file(libc::F_WRLCK);
    // SAFETY: the descriptor is open and `place` is live and writable for the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &raw mut place) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(i32::from(place.l_type) != libc::F_UNLCK)
}

fn whole_file(kind: libc::c_int) -> libc::flock {
    // SAFETY: a plain C struct of numbers, for which zero is valid. The pid has to be zero, and a start
    // and length of zero are the whole file, however long it gets.
    let mut place: libc::flock = unsafe { std::mem::zeroed() };
    place.l_type = kind as _;
    place.l_whence = libc::SEEK_SET as _;
    place
}

fn set(file: &File, kind: libc::c_int) -> io::Result<()> {
    let place = whole_file(kind);
    loop {
        // SAFETY: the descriptor is open and `place` is live for the call, which only reads it.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &raw const place) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match (error.kind(), error.raw_os_error()) {
            (ErrorKind::Interrupted, _) => {}
            // The kernel may say either of a lock that is taken.
            (_, Some(libc::EACCES)) => return Err(ErrorKind::WouldBlock.into()),
            _ => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("gh-lock-{}-{name}", std::process::id()));
            std::fs::write(&path, "disk").unwrap();
            Self(path)
        }

        fn open(&self, write: bool) -> File {
            File::options().read(true).write(write).open(&self.0).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_lock_lasts_while_other_openings_come_and_go() {
        let disk = Scratch::new("lasts");
        let (held, other) = (disk.open(true), disk.open(true));
        lock(&held).unwrap();
        drop(disk.open(false));
        std::fs::read(&disk.0).unwrap();
        assert_eq!(lock(&other).unwrap_err().kind(), ErrorKind::WouldBlock);
        assert!(is_locked_by_another(&other).unwrap());
        assert!(!is_locked_by_another(&held).unwrap(), "its own is not another's");
        unlock(&held).unwrap();
        lock(&other).unwrap();
    }

    #[test]
    fn a_file_open_only_to_read_can_be_kept_from_writers_and_says_who_else_has_it() {
        let disk = Scratch::new("reads");
        let (held, other) = (disk.open(false), disk.open(true));
        lock_shared(&held).unwrap();
        assert!(!is_locked_by_another(&held).unwrap());
        assert_eq!(lock(&other).unwrap_err().kind(), ErrorKind::WouldBlock);
        lock_shared(&other).unwrap();
        assert!(is_locked_by_another(&held).unwrap());
        assert!(lock(&held).is_err());
    }
}
