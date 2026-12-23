//! How this app knows a file it made. A name is not enough to delete one by: a user can have given a disk of
//! their own the same. So a large file gets a name nobody has and is noted, with which file it is, before
//! anything is written to it. What a crash leaves is found by that note, and deleted only if it is still that
//! file and no machine needs it.

use crate::context::Context;
use crate::cut;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::hold::hold;
use crate::disk_image::whole::{is_plain_file, put_in_place, sync_folder};
use crate::disk_users::{self, But};
use crate::duplicate::disk_is_free;
use crate::failure::Result;
use crate::machine::{Machine, sorted_names};
use crate::random::random_hex;
use crate::settings::with_suffix;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Each file has a note of its own in the machine's folder, whose name has the same random word in it.
const NOTE_START: &str = "unfinished-";
const NOTE_END: &str = ".json";
const RANDOM_BYTES: usize = 4;
const PRIVATE: u32 = 0o600;

/// Which file it is, whatever its name, and how large it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileId {
    inode: u64,
    /// When it was made, in nanoseconds since 1970, where the drive knows that.
    born: Option<u64>,
    /// Its drive's number, which only counts where `born` is not known: btrfs has another after each boot.
    device: u64,
    size: u64,
}

impl FileId {
    /// The file `path` leads to.
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let found = fs::metadata(path)?;
        let born = found.created().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        let born = born.and_then(|since| u64::try_from(since.as_nanos()).ok());
        Ok(Self { inode: found.ino(), born, device: found.dev(), size: found.len() })
    }

    /// Whether `path` leads to this file, whatever was written to it since.
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        Self::of(path).is_ok_and(|found| self.is_same(&found))
    }

    /// The same for one nothing was to be written to: its size is what it was too.
    pub(crate) fn is_unchanged_at(&self, path: &Path) -> bool {
        Self::of(path).is_ok_and(|found| self.is_same(&found) && self.size == found.size)
    }

    fn is_same(&self, other: &Self) -> bool {
        let drive = if self.born.is_some() { self.born == other.born } else { self.device == other.device };
        self.inode == other.inode && drive
    }
}

/// A file of this app's by the name it was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownFile {
    pub(crate) path: PathBuf,
    pub(crate) id: FileId,
}

impl KnownFile {
    /// Deletes it, if that name still has it.
    pub(crate) fn remove(&self) {
        if is_plain_file(&self.path) && self.id.is_at(&self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A file that is being written, and the note of it: a line with its path, before it is made, and one with
/// which file it is, before anything is written to it. The note is only ever added to, so no other file is
/// needed for that, and none that has its name is written over.
#[derive(Debug)]
pub(crate) struct Unfinished {
    pub(crate) file: KnownFile,
    note: PathBuf,
}

impl Unfinished {
    /// The file has its own name now. Told late or never, it costs a look: nothing has the noted name.
    pub(crate) fn end(&self) {
        let _ = fs::remove_file(&self.note);
    }

    /// Deletes a file that will not be finished.
    pub(crate) fn give_up(&self) {
        self.file.remove();
        self.end();
    }
}

/// Makes a new, empty file beside `file` for what is to become it, with a name nobody has that ends in
/// `suffix`, and notes it for [`remove_unfinished`].
pub(crate) fn begin(context: &Context, machine: &Machine, file: &Path, suffix: &str) -> Result<Unfinished> {
    let word = random_hex::<RANDOM_BYTES>();
    let path = with_suffix(file, &format!(".{word}{suffix}"));
    let folder = machine.folder(context);
    let note = folder.join(format!("{NOTE_START}{word}{NOTE_END}"));
    let new = |path: &Path| OpenOptions::new().write(true).create_new(true).mode(PRIVATE).open(path);
    let mut noting = new(&note)?;
    let mut make = || -> io::Result<FileId> {
        writeln!(noting, "{}", serde_json::to_string(&path)?)?;
        noting.sync_all()?;
        sync_folder(&folder)?;
        cut::point();
        new(&path)?;
        cut::point();
        let id = FileId::of(&path)?;
        writeln!(noting, "{}", serde_json::to_string(&id)?)?;
        noting.sync_all()?;
        Ok(id)
    };
    // If that fails, nothing but an empty file is there, which the next look takes away.
    let id = make()?;
    Ok(Unfinished { file: KnownFile { path, id }, note })
}

/// Has `fill` write a new file whole, which then takes the name `to` in one step, in place of any there is. A
/// crash leaves the old one or the new one.
pub(crate) fn replace(
    context: &Context,
    machine: &Machine,
    to: &Path,
    fill: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let new = begin(context, machine, to, ".new")?;
    let done = fill(&new.file.path).and_then(|()| {
        File::open(&new.file.path)?.sync_all()?;
        cut::point();
        Ok(put_in_place(&new.file.path, to)?)
    });
    if done.is_ok() {
        new.end()
    } else {
        new.give_up()
    }
    done
}

/// The notes in the machine's folder, each with the file it is of and which one that is, as far as it says.
fn noted(context: &Context, machine: &Machine) -> Vec<(PathBuf, PathBuf, Option<FileId>)> {
    let folder = machine.folder(context);
    let read = |name: String| {
        let word = name.strip_prefix(NOTE_START)?.strip_suffix(NOTE_END)?;
        let text = fs::read_to_string(folder.join(&name)).ok()?;
        let (path, id) = text.split_once('\n')?;
        let path: PathBuf = serde_json::from_str(path).ok()?;
        // Not one of ours otherwise.
        let of_it = path.file_name()?.to_str()?.contains(&format!(".{word}."));
        of_it.then(|| (folder.join(&name), path, serde_json::from_str(id).ok()))
    };
    sorted_names(&folder).into_iter().filter_map(read).collect()
}

/// The notes themselves, which no copy of the machine and no export has a use for.
pub(crate) fn notes(context: &Context, machine: &Machine) -> Vec<PathBuf> {
    noted(context, machine).into_iter().map(|(note, ..)| note).collect()
}

/// Deletes the files a crash left, each of which can be as large as the disk. Whoever is at work on one has
/// the machine's disk or the file itself, and then they stay noted.
pub(crate) fn remove_unfinished(context: &Context, machine: &Machine) -> Result<()> {
    for (note, path, id) in noted(context, machine) {
        if is_plain_file(&path) {
            let free = disk_is_free(&machine.disk, DiskFormat::of_main(machine));
            let held = hold(&path);
            if !free || held.is_err() || disk_users::check_file(context, &path, But::Nobody).is_err() {
                continue;
            }
            // Asked once it is held. One that was made and not noted is empty.
            let is_empty = || fs::metadata(&path).is_ok_and(|found| found.len() == 0);
            if id.map_or_else(is_empty, |id| id.is_at(&path)) {
                fs::remove_file(&path)?;
            }
        }
        fs::remove_file(note)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::Failure;
    use crate::snapshots::raw::tests::native;
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn a_file_takes_the_old_ones_place_only_once_it_is_whole_and_a_cut_leaves_nothing_for_long() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = native(&context);
        let (folder, file) = (machine.folder(&context), machine.folder(&context).join("notes.txt"));
        fs::write(&file, "old").unwrap();
        // Somebody's, by names this app once used.
        let theirs = ["notes.txt.new", "unfinished.json", "unfinished-0badcafe.json"];
        for name in theirs {
            fs::write(folder.join(name), "somebody's").unwrap();
        }
        let before = sorted_names(&folder);
        let write = |path: &Path| Ok(fs::write(path, "new")?);
        let mut cuts = 0;
        while cut::run_cut_at(cuts, || replace(&context, &machine, &file, write).unwrap()).is_none() {
            assert_eq!(fs::read_to_string(&file).unwrap(), "old", "cut at {cuts}");
            remove_unfinished(&context, &machine).unwrap();
            assert_eq!(sorted_names(&folder), before, "cut at {cuts}");
            cuts += 1;
        }
        assert!(cuts == 3 && fs::read_to_string(&file).unwrap() == "new");
        replace(&context, &machine, &file, |_| Err(Failure::new("no"))).unwrap_err();
        assert_eq!(sorted_names(&folder), before);
        for name in theirs {
            assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), "somebody's");
        }
    }
}
