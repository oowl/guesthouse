//! The disk's part of a snapshot for a raw disk, which holds none itself: a copy of it, `TAG.raw`, beside
//! the snapshot's other files. Where the drive can share a file's blocks, the copy is there at once and
//! takes room only for what either side writes after. Anywhere else it takes what the guest has written,
//! and is made only if there is room.
//!
//! The copy has another name until it is whole, and gets its own last, once everything else of the
//! snapshot is on the drive. So a snapshot is listed only if all of it is there.

use super::snapshot_file;
use crate::actions::Task;
use crate::context::Context;
use crate::cut;
use crate::disk_image::hold::{HeldDisk, hold};
use crate::disk_image::whole::{
    copy_raw, folder_of, is_plain_file, put_in_new_place, sync_folder, sync_tree,
};
use crate::disk_users::{self, But};
use crate::duplicate::DISK_IN_USE;
use crate::failure::Result;
use crate::host::GIB;
use crate::machine::{Machine, sorted_names};
use crate::own_files;
use guesthouse_snapshot_core::linux_host::is_snapshot_tag;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// A snapshot's disk, after its tag.
pub(crate) const DISK_SUFFIX: &str = ".raw";
/// The same while it is written.
const PART_SUFFIX: &str = ".part";
/// When the snapshot was taken, in the note beside it, in microseconds since 1970. A qcow2 has the date and
/// the order itself, and a file's own date is lost when the machine is copied.
pub(crate) const TAKEN: &str = "taken_us";

const MICROSECONDS: i64 = 1_000_000;

/// Holds the machine's disk, so no VM starts with it meanwhile and no other snapshot is taken.
pub(super) fn hold_disk(machine: &Machine) -> Result<HeldDisk> {
    let disk = Path::new(&machine.disk);
    hold(disk).map_err(|why| why.failure(disk, DISK_IN_USE))
}

/// The tags of the snapshots whose disk is there, oldest first, each with the second it was taken. A link by such a name is no
/// snapshot: nothing here makes one.
pub(super) fn tags(folder: &Path, note_of: impl Fn(&str) -> PathBuf) -> Vec<(String, i64)> {
    let mut found: Vec<(String, i64)> = sorted_names(folder)
        .iter()
        .filter_map(|name| name.strip_suffix(DISK_SUFFIX))
        .filter(|tag| is_snapshot_tag(tag) && is_plain_file(&folder.join(format!("{tag}{DISK_SUFFIX}"))))
        .map(|tag| {
            let note = fs::read_to_string(note_of(tag)).unwrap_or_default();
            let note: Value = serde_json::from_str(&note).unwrap_or_default();
            let taken = note[TAKEN].as_i64().unwrap_or_else(|| changed(&note_of(tag)));
            (tag.to_owned(), taken)
        })
        .collect();
    found.sort_by_key(|(_, taken)| *taken);
    found.into_iter().map(|(tag, taken)| (tag, taken / MICROSECONDS)).collect()
}

/// Whether the snapshot is there, asked without reading any of it.
pub(crate) fn is_there(context: &Context, machine: &Machine, tag: &str) -> bool {
    is_snapshot_tag(tag) && is_plain_file(&snapshot_file(context, machine, tag, DISK_SUFFIX))
}

fn changed(file: &Path) -> i64 {
    let since = fs::metadata(file).and_then(|found| found.modified()).ok();
    since.and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0, |since| since.as_micros() as i64)
}

/// The note beside a snapshot, with when it was taken.
pub(super) fn dated(note: &str) -> String {
    let mut note: Value = serde_json::from_str(note).unwrap_or_default();
    note[TAKEN] = jiff::Timestamp::now().as_microsecond().into();
    guesthouse_basics::json_text::compact(&note)
}

/// Keeps a copy of the held disk as the snapshot's, whose other files are all there. The snapshot counts
/// from the moment this gives the copy its name.
pub(super) fn keep(task: &Task, machine: &Machine, held: &HeldDisk, tag: &str) -> Result<()> {
    let context = task.context;
    let whole = snapshot_file(context, machine, tag, DISK_SUFFIX);
    let folder = folder_of(&whole);
    let disk = held.open(Path::new(&machine.disk))?;
    let part = own_files::begin(context, machine, &whole, PART_SUFFIX)?;
    let copied = copy_raw(&disk, &part.file.path, "The snapshot", &|bytes| {
        task.step(&format!(
            "Copying the {:.1} GiB on the disk, as its drive can't share them",
            bytes as f64 / GIB as f64
        ));
    });
    let kept = copied.and_then(|()| {
        cut::point();
        for name in sorted_names(folder).iter().filter(|name| name.starts_with(tag)) {
            sync_tree(&folder.join(name))?;
        }
        cut::point();
        Ok(put_in_new_place(&part.file.path, &whole)?)
    });
    match kept {
        Ok(()) => part.end(),
        Err(_) => part.give_up(),
    }
    kept
}

/// Deletes the snapshot's disk, with which it is gone. It stays if a VM has it, if nobody can say whether
/// one has, or if a machine needs it.
pub(super) fn delete(context: &Context, machine: &Machine, tag: &str) -> Result<()> {
    let disk = snapshot_file(context, machine, tag, DISK_SUFFIX);
    disk_users::check_file(context, &disk, But::SnapshotsOf(machine))?;
    let _held = hold(&disk)
        .map_err(|why| why.failure(&disk, "The snapshot stays, as its disk is in use by a VM."))?;
    fs::remove_file(&disk)?;
    Ok(sync_folder(folder_of(&disk))?)
}

#[cfg(test)]
#[path = "raw_tests.rs"]
pub(crate) mod tests;
