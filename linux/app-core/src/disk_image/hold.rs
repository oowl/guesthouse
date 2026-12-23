//! Keeps every VM off a raw disk while this app copies or deletes it.
//!
//! Whoever uses an image says so with shared locks on single bytes of the file, QEMU and
//! `guesthouse-vmm` alike (`shared/vmm/src/storage/lock.rs` there has which). qemu-img looks for them on
//! a qcow2, but not on a raw disk, whose `info` it gives whoever has the disk open. An exclusive lock on
//! the whole file goes together with none of those bytes, so it says at once whether a program has the
//! disk, and stops one that comes for it later.
//!
//! The lock belongs to this opening of the disk, so it lasts whatever else here opens and closes the file,
//! and it goes against a second hold of the same disk too.

use crate::failure::Failure;
use guesthouse_jail::file_lock::{is_locked_by_another, lock, lock_shared, unlock};
use rustix::fs::{FileType, Mode, OFlags, fstat, open};
use rustix::io::Errno;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// The last user can take a moment to go, as the kernel ends what a killed process asked of the disk after
/// the process itself. `guesthouse-vmm` waits as long.
const LAST_USER_LEAVES: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// A disk no VM can start with for as long as this lives.
#[derive(Debug)]
pub(crate) struct HeldDisk {
    /// None for a disk that isn't there, for what is no regular file, and for one on a drive with no locks,
    /// where QEMU and `guesthouse-vmm` go on without them too.
    file: Option<File>,
}

impl HeldDisk {
    /// The disk itself, open to read, whatever has its name by now.
    pub(crate) fn open(&self, disk: &Path) -> io::Result<File> {
        match &self.file {
            Some(file) => File::open(format!("/proc/self/fd/{}", file.as_raw_fd())),
            None => File::open(disk),
        }
    }

    /// The same, open to write.
    pub(crate) fn open_to_write(&self, disk: &Path) -> io::Result<File> {
        let mut options = File::options();
        options.read(true).write(true);
        match &self.file {
            Some(file) => options.open(format!("/proc/self/fd/{}", file.as_raw_fd())),
            None => options.open(disk),
        }
    }
}

impl Drop for HeldDisk {
    /// A program that is just being started has a copy of every descriptor until it runs, and the lock
    /// would last as long.
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = unlock(file);
        }
    }
}

/// Why a disk can't be held.
#[derive(Debug)]
pub(crate) enum NotHeld {
    /// Some program has the disk open for a VM.
    InUse,
    /// Nobody can say whether one has, which is no reason to delete it.
    Unknown(io::Error),
}

impl NotHeld {
    /// The same in words, where `in_use` are the ones for a disk that is in use.
    pub(crate) fn failure(self, disk: &Path, in_use: &str) -> Failure {
        match self {
            Self::InUse => Failure::new(in_use),
            Self::Unknown(error) => {
                Failure(format!("Whether a VM is using {} could not be checked: {error}.", disk.display()))
            }
        }
    }
}

/// Holds `disk`, unless it is in use.
pub(crate) fn hold(disk: &Path) -> Result<HeldDisk, NotHeld> {
    hold_within(disk, LAST_USER_LEAVES)
}

fn hold_within(disk: &Path, patience: Duration) -> Result<HeldDisk, NotHeld> {
    let Some((file, writable)) = open_disk(disk).map_err(NotHeld::Unknown)? else {
        return Ok(HeldDisk { file: None });
    };
    let end = Instant::now() + patience;
    loop {
        match try_hold(&file, writable) {
            Ok(true) => return Ok(HeldDisk { file: Some(file) }),
            Ok(false) if Instant::now() >= end => return Err(NotHeld::InUse),
            Ok(false) => sleep(LOOK_AGAIN),
            Err(error) if has_no_locks(&error) => return Ok(HeldDisk { file: None }),
            Err(error) => return Err(NotHeld::Unknown(error)),
        }
    }
}

/// The disk, and whether it is open to write. None if there is none, or it is no regular file. What it is
/// gets looked at before it is opened, as opening a device or a pipe can do something by itself.
fn open_disk(disk: &Path) -> io::Result<Option<(File, bool)>> {
    let found = match open(disk, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()) {
        Err(Errno::NOENT | Errno::NOTDIR) => return Ok(None),
        found => found?,
    };
    if FileType::from_raw_mode(fstat(&found)?.st_mode) != FileType::RegularFile {
        return Ok(None);
    }
    // The one that was looked at, whatever has its name by now.
    let found = format!("/proc/self/fd/{}", found.as_raw_fd());
    let opened = |access| open(&found, access | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty());
    // One this user can't write to any more can still have a VM that opened it before.
    match opened(OFlags::RDWR) {
        Ok(file) => Ok(Some((file.into(), true))),
        Err(_) => Ok(Some((opened(OFlags::RDONLY)?.into(), false))),
    }
}

/// Takes the lock if nobody has any on the disk. A shared one does for a disk that is open only to read:
/// every VM looks for others' locks once it has its own, so it is refused by this one as well.
fn try_hold(file: &File, writable: bool) -> io::Result<bool> {
    let taken = if writable { lock(file) } else { lock_shared(file) };
    match taken {
        Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
        taken => taken?,
    }
    if writable || !is_locked_by_another(file)? {
        return Ok(true);
    }
    // Nothing is left to stop somebody else meanwhile.
    unlock(file)?;
    Ok(false)
}

/// As `guesthouse-vmm` has it, which goes on without a lock for the same ones.
fn has_no_locks(error: &io::Error) -> bool {
    let known = [Errno::NOLCK, Errno::OPNOTSUPP, Errno::NOSYS, Errno::INVAL];
    Errno::from_io_error(error).is_some_and(|error| known.contains(&error))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::fs;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};

    /// A program that has a disk open to write, as a VM has.
    pub(crate) struct RawDiskUser(Child);

    impl RawDiskUser {
        pub(crate) fn of(disk: &Path) -> Self {
            Self::opened_as("raw", disk)
        }

        pub(crate) fn of_qcow2(disk: &Path) -> Self {
            Self::opened_as("qcow2", disk)
        }

        fn opened_as(format: &str, disk: &Path) -> Self {
            let mut child = Command::new("qemu-io")
                .args(["-f", format])
                .arg(disk)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.as_mut().unwrap().write_all(b"length\n").unwrap();
            let mut said = String::new();
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut said).unwrap();
            assert!(!said.is_empty(), "qemu-io opened the disk");
            Self(child)
        }
    }

    impl Drop for RawDiskUser {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn qemu_writes(disk: &Path) -> bool {
        let done = Command::new("qemu-io").args(["-f", "raw", "-c", "write 0 512"]).arg(disk).output();
        done.unwrap().status.success()
    }

    #[test]
    fn a_disk_a_vm_has_can_not_be_held_and_a_held_one_is_given_to_no_vm() {
        let scratch = Scratch::new();
        let disk = scratch.write("disk.raw", vec![0; 1 << 20]);
        let vm = RawDiskUser::of(&disk);
        assert!(matches!(hold_within(&disk, Duration::ZERO), Err(NotHeld::InUse)));
        drop(vm);
        let held = hold(&disk).unwrap();
        assert!(!qemu_writes(&disk));
        // Reading it leaves it held, through another program and in this one.
        assert!(Command::new("cp").arg(&disk).arg(scratch.path("copy.raw")).status().unwrap().success());
        fs::copy(&disk, scratch.path("another.raw")).unwrap();
        assert!(!qemu_writes(&disk));
        assert!(matches!(hold_within(&disk, Duration::ZERO), Err(NotHeld::InUse)), "nor held twice");
        drop(held);
        assert!(qemu_writes(&disk));
    }

    #[test]
    fn the_last_user_is_given_a_moment_to_go() {
        let scratch = Scratch::new();
        let disk = scratch.write("disk.raw", vec![0; 1 << 20]);
        let vm = RawDiskUser::of(&disk);
        let leaves = std::thread::spawn(move || {
            sleep(LOOK_AGAIN * 2);
            drop(vm);
        });
        hold(&disk).unwrap();
        leaves.join().unwrap();
    }

    fn allow(disk: &Path, mode: u32) {
        fs::set_permissions(disk, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_disk_that_can_not_be_written_to_any_more_is_still_the_vm_s_that_has_it() {
        let scratch = Scratch::new();
        let disk = scratch.write("disk.raw", vec![0; 1 << 20]);
        let vm = RawDiskUser::of(&disk);
        allow(&disk, 0o444);
        assert!(matches!(hold_within(&disk, Duration::ZERO), Err(NotHeld::InUse)));
        drop(vm);
        let held = hold(&disk).unwrap();
        allow(&disk, 0o644);
        assert!(!qemu_writes(&disk), "a disk held through a descriptor that only reads is held too");
        drop(held);
        assert!(qemu_writes(&disk));
    }

    #[test]
    fn a_disk_nobody_can_look_at_is_not_taken_for_a_free_one() {
        let scratch = Scratch::new();
        let disk = scratch.write("disk.raw", vec![0; 4096]);
        allow(&disk, 0o000);
        if File::open(&disk).is_ok() {
            return; // Run as root, which opens anything.
        }
        let refused = hold(&disk).unwrap_err();
        assert!(matches!(refused, NotHeld::Unknown(_)));
        let said = refused.failure(&disk, "in use").0;
        assert!(said.contains("disk.raw could not be checked"), "{said}");
    }

    #[test]
    fn a_disk_that_is_not_there_is_in_nobodys_use() {
        let scratch = Scratch::new();
        hold(&scratch.path("gone.raw")).unwrap();
        hold(scratch.root()).unwrap();
        // Nobody writes to the pipe, and it is not waited for.
        let pipe = scratch.path("pipe");
        assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        hold(&pipe).unwrap();
    }
}
