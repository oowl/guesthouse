//! Disks written whole: a new image gets a name of its own beside where it goes, and takes its place in
//! one step once every byte of it is on the drive. A crash, a kill or a full drive leaves the disk that was
//! there, and at most an unfinished file whose name says so.
//!
//! A raw disk is as long as the guest sees it, and mostly holes. A copy keeps them, so it takes what the
//! guest has written. Where the drive can share a file's blocks (btrfs, XFS), it takes nothing until either
//! side writes.

use super::format::DiskFormat;
use super::qemu_img;
use crate::cut;
use crate::failure::{Failure, Result};
use crate::host::{GIB, free_gib};
use rustix::fs::{RenameFlags, SeekFrom, ioctl_ficlone, renameat_with, seek};
use rustix::io::Errno;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Left free beside a disk written here, so the drive isn't filled to its last byte. The drive in memory the
/// tests use can be smaller than that.
const SPARE_GIB: f64 = if cfg!(test) { 0.0 } else { 2.0 };
/// `st_blocks` counts in these, whatever the drive's own blocks are.
const BLOCK_BYTES: u64 = 512;
/// A disk made here is this user's alone.
const PRIVATE: u32 = 0o600;

/// Gives `new` the blocks of `from`, if the drive can share them.
fn share_blocks(new: &File, from: &File) -> bool {
    #[cfg(test)]
    if tests::pretend_drive().is_some() {
        return false;
    }
    ioctl_ficlone(new, from).is_ok()
}

fn room_in(folder: &Path) -> Result<f64> {
    #[cfg(test)]
    if let Some(free) = tests::pretend_drive() {
        return Ok(free);
    }
    free_gib(folder)
}

/// How much is written before the room there is gets looked at again, as others write there too.
const LOOK_AGAIN_BYTES: u64 = 64 << 20;

/// The room on a drive for all that one job writes there, counted in the drive's own blocks. What is counted
/// is held against what was free at first: a drive can be late to say what was written.
pub(crate) struct Room {
    folder: std::path::PathBuf,
    block: u64,
    most: u64,
    used: u64,
    since_look: u64,
}

impl Room {
    pub(crate) fn of(folder: &Path) -> Result<Self> {
        let (block, most) = (fs::metadata(folder)?.blksize().max(1), Self::free(folder)?);
        Ok(Self { folder: folder.to_owned(), block, most, used: 0, since_look: 0 })
    }

    /// Beyond what is left free there.
    fn free(folder: &Path) -> Result<u64> {
        Ok(((room_in(folder)? - SPARE_GIB).max(0.0) * GIB as f64) as u64)
    }

    pub(crate) fn block(&self) -> u64 {
        self.block
    }

    /// Takes room for this much more, before it is written, or refuses it.
    pub(crate) fn take(&mut self, bytes: u64) -> io::Result<()> {
        let refused = || io::Error::other("What is in the export takes more room than there is.");
        // A file can say that it has any size.
        let bytes = bytes.checked_next_multiple_of(self.block).ok_or_else(refused)?;
        if bytes > self.most - self.used {
            return Err(refused());
        }
        self.since_look += bytes;
        if self.since_look >= LOOK_AGAIN_BYTES {
            let free = Self::free(&self.folder).map_err(io::Error::other)?;
            self.most = self.most.min(self.used.saturating_add(free));
            self.since_look = 0;
            if bytes > self.most - self.used {
                return Err(refused());
            }
        }
        self.used += bytes;
        Ok(())
    }
}

/// Puts what a folder names on the drive.
pub(crate) fn sync_folder(folder: &Path) -> io::Result<()> {
    File::open(folder)?.sync_all()
}

/// The folder a file is in.
pub(crate) fn folder_of(file: &Path) -> &Path {
    file.parent().unwrap_or(Path::new("/"))
}

/// Puts a file on the drive, or a folder with everything in it. A link is not followed.
pub(crate) fn sync_tree(path: &Path) -> io::Result<()> {
    let kind = fs::symlink_metadata(path)?.file_type();
    if kind.is_dir() {
        for entry in fs::read_dir(path)? {
            sync_tree(&entry?.path())?;
        }
    }
    if kind.is_dir() || kind.is_file() { File::open(path)?.sync_all() } else { Ok(()) }
}

/// Puts the files right in a folder on the drive, and what the folder names.
pub(crate) fn sync_files_in(folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            File::open(entry.path())?.sync_all()?;
        }
    }
    sync_folder(folder)
}

/// The file `path` names, or the one a link of that name leads to. A path that is no link stays as it is
/// written, as the machine's settings compare such paths.
pub(crate) fn file_of(path: &Path) -> io::Result<std::path::PathBuf> {
    if fs::symlink_metadata(path)?.is_symlink() { fs::canonicalize(path) } else { Ok(path.to_owned()) }
}

/// Whether `path` is a regular file itself, and no link to one.
pub(crate) fn is_plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|found| found.is_file())
}

/// Gives a finished file its name in one step, in place of any file that has it.
pub(crate) fn put_in_place(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)?;
    sync_folder(folder_of(to))
}

/// The same for a name nothing may have yet.
pub(crate) fn put_in_new_place(from: &Path, to: &Path) -> io::Result<()> {
    let cwd = rustix::fs::CWD;
    match renameat_with(cwd, from, cwd, to, RenameFlags::NOREPLACE) {
        // A drive that can't be told so. Nobody else makes files of this name here.
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) if fs::symlink_metadata(to).is_err() => {
            fs::rename(from, to)?;
        }
        renamed => renamed?,
    }
    sync_folder(folder_of(to))
}

#[cfg(test)]
/// What a file takes on its drive, which for a raw disk is far less than its length.
pub(crate) fn taken_bytes(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.blocks() * BLOCK_BYTES)
}

/// Refuses if `folder`'s drive has less room than `bytes` and some to spare. `what` begins the sentence.
pub(crate) fn check_room(folder: &Path, bytes: u64, what: &str) -> Result<()> {
    let needed = bytes as f64 / GIB as f64 + SPARE_GIB;
    let free = room_in(folder)?;
    if free < needed {
        return Err(Failure(format!(
            "{what} needs {:.0} GiB free in {}, and there is {free:.0} GiB.",
            needed.ceil(),
            folder.display()
        )));
    }
    Ok(())
}

/// The parts of a file that hold data, in order, as where each begins and how long it is. What lies
/// between them is holes, which read as zeros and take no room. A guest can make as many as it likes, so
/// they are found one at a time and never kept.
pub(crate) struct DataParts<'a> {
    file: &'a File,
    at: u64,
    length: u64,
}

pub(crate) fn data_of(file: &File) -> io::Result<DataParts<'_>> {
    Ok(DataParts { file, at: 0, length: file.metadata()?.len() })
}

impl DataParts<'_> {
    fn look(&self) -> io::Result<Option<(u64, u64)>> {
        let begins = match seek(self.file, SeekFrom::Data(self.at)) {
            Ok(begins) => begins,
            // Nothing but a hole is left.
            Err(Errno::NXIO) => return Ok(None),
            // A drive that doesn't tell holes from data.
            Err(Errno::INVAL) if self.at == 0 => return Ok(Some((0, self.length))),
            Err(error) => return Err(error.into()),
        };
        let ends = seek(self.file, SeekFrom::Hole(begins))?.min(self.length);
        if ends <= begins {
            return Err(io::Error::other("the drive's list of the file's holes makes no sense"));
        }
        Ok(Some((begins, ends - begins)))
    }
}

impl Iterator for DataParts<'_> {
    type Item = io::Result<(u64, u64)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.length {
            return None;
        }
        let part = self.look();
        self.at = if let Ok(Some((begins, long))) = part { begins + long } else { self.length };
        part.transpose()
    }
}

/// Copies what `from` holds to the new, empty file `to`, and leaves its holes as holes.
fn copy_data(from: &File, to: &File) -> io::Result<()> {
    to.set_len(from.metadata()?.len())?;
    for part in data_of(from)? {
        let (begins, length) = part?;
        seek(from, SeekFrom::Start(begins))?;
        seek(to, SeekFrom::Start(begins))?;
        let copied = io::copy(&mut Read::take(from, length), &mut &*to)?;
        if copied != length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(())
}

/// Opens a file to write whole: a new one, or an empty one the caller made. Never any other, nor what a link
/// leads to.
pub(crate) fn open_empty(path: &Path) -> Result<File> {
    let no_link = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false).mode(PRIVATE).custom_flags(no_link);
    let file = options.open(path)?;
    let found = file.metadata()?;
    if !found.is_file() || found.len() > 0 {
        return Err(Failure(format!("{} is already there.", path.display())));
    }
    Ok(file)
}

/// Makes `to`, a new file or an empty one the caller made, a copy of the open disk `from`: at once where the
/// drive can share its blocks, and otherwise in full, once there is room for what it takes. `full` is told how
/// many bytes that is before the first is written. `what` begins the sentence that says there is no room. One
/// that fails is taken away.
pub(crate) fn copy_raw(from: &File, to: &Path, what: &str, full: &dyn Fn(u64)) -> Result<()> {
    let new = open_empty(to)?;
    let copied = fill_raw(from, &new, to, what, full);
    if copied.is_err() {
        let _ = fs::remove_file(to);
    }
    copied
}

fn fill_raw(from: &File, new: &File, to: &Path, what: &str, full: &dyn Fn(u64)) -> Result<()> {
    let found = from.metadata()?;
    new.set_permissions(fs::Permissions::from_mode(found.mode() & 0o777))?;
    if !share_blocks(new, from) {
        new.set_len(0)?;
        let bytes = found.blocks() * BLOCK_BYTES;
        check_room(folder_of(to), bytes, what)?;
        full(bytes);
        cut::point();
        copy_data(from, new)
            .map_err(|error| Failure(format!("{} could not be written: {error}", to.display())))?;
    }
    Ok(new.sync_all()?)
}

/// Makes an empty disk of `bytes` at `path`, a new file or an empty one the caller made. One that fails is
/// taken away.
pub(crate) fn make_empty(path: &Path, format: DiskFormat, bytes: u64) -> Result<()> {
    let file = open_empty(path)?;
    let made = match format {
        DiskFormat::Raw => file.set_len(bytes).map_err(Failure::from),
        DiskFormat::Qcow2 => {
            let size = bytes.to_string();
            qemu_img(&["create", "-q", "-f", format.word()], &[path.as_os_str(), size.as_ref()]).map(drop)
        }
    };
    let made = made.and_then(|()| Ok(file.sync_all()?));
    if made.is_err() {
        let _ = fs::remove_file(path);
    }
    made?;
    Ok(sync_folder(folder_of(path))?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::os::unix::fs::FileExt;
    use std::path::PathBuf;

    const MIB: u64 = 1 << 20;

    thread_local! {
        static PRETEND: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
    }

    /// What is free, in GiB, on the drive a test pretends to have, which shares no blocks.
    pub(super) fn pretend_drive() -> Option<f64> {
        PRETEND.get()
    }

    /// Runs `what` as if every drive had this much free and could share no blocks.
    pub(crate) fn with_only<T>(free_gib: f64, what: impl FnOnce() -> T) -> T {
        PRETEND.set(Some(free_gib));
        let done = what();
        PRETEND.set(None);
        done
    }

    /// A raw disk of `mib` that holds `byte` in its first and its last 64 KiB, and a hole between.
    pub(crate) fn sparse(path: &Path, mib: u64, byte: u8) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = File::options().write(true).create(true).truncate(true).open(path).unwrap();
        file.set_len(mib * MIB).unwrap();
        file.write_all_at(&[byte; 65536], 0).unwrap();
        file.write_all_at(&[byte; 65536], mib * MIB - 65536).unwrap();
        file.sync_all().unwrap();
    }

    /// Folders to try each thing in: one on the drive the tests are on, which may share blocks, and one in
    /// memory, which has holes but shares no blocks. Says whether each can.
    pub(crate) fn both_kinds_of_drive() -> Vec<(Scratch, bool)> {
        let mut found = vec![Scratch::new()];
        if Path::new("/dev/shm").is_dir() {
            found.push(Scratch::in_folder(Path::new("/dev/shm")));
        }
        found.into_iter().map(|scratch| (shares_blocks(&scratch), scratch)).map(|(is, at)| (at, is)).collect()
    }

    fn shares_blocks(scratch: &Scratch) -> bool {
        let from = File::open(scratch.write("probe", vec![1; 4096])).unwrap();
        let to = File::create(scratch.path("probe-2")).unwrap();
        ioctl_ficlone(&to, &from).is_ok()
    }

    fn copied(from: &Path, to: &Path) -> (Result<()>, Option<u64>) {
        let said = std::cell::Cell::new(None);
        let done = copy_raw(&File::open(from).unwrap(), to, "The copy", &|bytes| said.set(Some(bytes)));
        (done, said.get())
    }

    #[test]
    fn a_copy_is_the_same_disk_with_its_holes_whatever_the_drive_can_do() {
        for (scratch, shares) in both_kinds_of_drive() {
            let (disk, copy) = (scratch.path("disk.raw"), scratch.path("copy.raw"));
            sparse(&disk, 256, 7);
            fs::set_permissions(&disk, fs::Permissions::from_mode(0o640)).unwrap();
            let (done, said) = copied(&disk, &copy);
            done.unwrap();
            assert_eq!(said.is_none(), shares, "a full copy says how much it is");
            assert!(said.unwrap_or(0) <= MIB, "what the disk takes, not how long it is: {said:?}");
            assert_eq!(fs::read(&copy).unwrap(), fs::read(&disk).unwrap());
            assert!(taken_bytes(&copy).unwrap() <= MIB, "its hole is still one");
            assert_eq!(fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o640);
            // The copy is its own.
            File::options().write(true).open(&disk).unwrap().write_all_at(&[9; 512], 0).unwrap();
            assert_eq!(fs::read(&copy).unwrap()[0], 7);
            assert!(copied(&disk, &copy).0.is_err(), "nothing that is there is written over");
            assert_eq!(fs::read(&copy).unwrap()[0], 7);
        }
    }

    #[test]
    fn data_is_told_from_holes() {
        for (scratch, _) in both_kinds_of_drive() {
            let disk = scratch.path("disk.raw");
            sparse(&disk, 8, 1);
            let parts = |disk: &Path| -> Vec<(u64, u64)> {
                data_of(&File::open(disk).unwrap()).unwrap().map(io::Result::unwrap).collect()
            };
            assert_eq!(parts(&disk), [(0, 65536), (8 * MIB - 65536, 65536)]);
            let hole = scratch.path("hole.raw");
            File::create(&hole).unwrap().set_len(MIB).unwrap();
            assert!(parts(&hole).is_empty());
        }
    }

    #[test]
    fn a_disk_with_no_room_for_it_is_refused_by_the_room_it_needs() {
        let scratch = Scratch::new();
        let said = check_room(scratch.root(), 1 << 60, "The snapshot").unwrap_err().0;
        assert!(said.starts_with("The snapshot needs 1073741824 GiB free in "), "{said}");
        check_room(scratch.root(), 0, "The snapshot").unwrap();
        let (disk, copy) = (scratch.path("disk.raw"), scratch.path("copy.raw"));
        sparse(&disk, 64, 7);
        let (done, said) = with_only(0.0, || copied(&disk, &copy));
        assert!(done.unwrap_err().0.starts_with("The copy needs 1 GiB free in "));
        assert!(said.is_none() && !copy.exists(), "nothing was written");
    }

    #[test]
    fn a_new_name_is_never_somebody_elses() {
        for (scratch, _) in both_kinds_of_drive() {
            let (new, theirs) = (scratch.write("new", "new"), scratch.write("theirs", "theirs"));
            assert!(put_in_new_place(&new, &theirs).is_err());
            assert_eq!(fs::read_to_string(&theirs).unwrap(), "theirs");
            let free: PathBuf = scratch.path("free");
            put_in_new_place(&new, &free).unwrap();
            assert_eq!(fs::read_to_string(&free).unwrap(), "new");
        }
    }

    #[test]
    fn all_that_one_job_writes_is_held_against_the_room_there_was_at_first() {
        let scratch = Scratch::new();
        // As a drive that is late to count what was written: it always says that 1 GiB is free.
        with_only(1.0, || {
            let mut room = Room::of(scratch.root()).unwrap();
            for _ in 0..16 {
                room.take(64 * MIB).unwrap();
            }
            for more in [1, u64::MAX, u64::MAX - 4095] {
                room.take(more).unwrap_err();
            }
        });
        // And one that somebody else fills meanwhile.
        let mut room = with_only(1.0, || Room::of(scratch.root())).unwrap();
        with_only(0.01, || {
            room.take(MIB).unwrap();
            room.take(70 * MIB).unwrap_err();
            // What it holds everything against is less from then on.
            room.take(20 * MIB).unwrap_err();
            room.take(5 * MIB).unwrap();
        });
    }
}
