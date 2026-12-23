//! Going back to a snapshot of a raw disk, in an order that a crash can cut anywhere.
//!
//! A copy of the snapshot's disk is made beside the machine's own, under a name nobody has, and everything
//! that can fail comes first. Then a mark is written that says which snapshot it is, which file the copy is
//! and which one the disk. From there on it is only finished, never undone: the copy takes the disk's place in
//! one step, and the firmware settings, the TPM and the notes follow from the snapshot. A machine whose mark is
//! still there was cut short, and [`finish_cut_short`] goes on from it before anything else is done to the
//! machine. The snapshot itself is only read, so all of it can be done again.

use super::raw::{DISK_SUFFIX, hold_disk};
use super::{Snapshot, find_snapshot, place_firmware, put_notes_back, snapshot_file, snapshots_folder};
use super::{drop_firmware, prepare_snapshot_firmware, snapshot_problem};
use crate::actions::Task;
use crate::context::Context;
use crate::cut;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::hold::hold;
use crate::disk_image::whole::{copy_raw, file_of, folder_of, put_in_place, sync_folder};
use crate::duplicate::DISK_IN_USE;
use crate::failure::{Failure, Result};
use crate::host::GIB;
use crate::log::write_log;
use crate::machine::Machine;
use crate::old_disk::sync_machine_files;
use crate::own_files::{self, FileId, KnownFile};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// What the snapshot's disk ends in on its way to being the machine's, beside it.
const COPY_SUFFIX: &str = ".going-back";
/// The task that goes back to a snapshot.
const GO_BACK_TASK: &str = "go_back";
const MARK_FILE: &str = "going-back.json";

/// What is under way: the snapshot, and the file that becomes the disk.
#[derive(Debug, Serialize, Deserialize)]
struct Mark {
    tag: String,
    copy: KnownFile,
    /// The disk it takes the place of.
    old: FileId,
}

impl Mark {
    /// Puts the copy in the disk's place, unless that is another file by now: somebody may have put one of
    /// their own there meanwhile.
    fn put_in_place(&self, disk: &Path) -> Result<()> {
        if !self.old.is_unchanged_at(disk) {
            return Err(Failure(format!(
                "{} is not the disk it was when this began, so it was left alone.",
                disk.display()
            )));
        }
        Ok(put_in_place(&self.copy.path, disk)?)
    }
}

/// The mark in a file, if it is one of this app's.
fn read_mark(file: &Path) -> Option<Mark> {
    serde_json::from_str(&fs::read_to_string(file).ok()?).ok()
}

fn mark_file(context: &Context, machine: &Machine) -> PathBuf {
    snapshots_folder(context, machine).join(MARK_FILE)
}

/// The disk's own file. A machine can name it through a link, which stays one.
fn real_disk(machine: &Machine) -> Result<PathBuf> {
    file_of(Path::new(&machine.disk))
        .map_err(|error| Failure(format!("The disk {} can't be found: {error}", machine.disk)))
}

pub(super) fn go_back(task: &mut Task, snapshot: &Snapshot) -> Result<()> {
    let (context, machine) = (task.context, task.machine.clone());
    if let Some(problem) = snapshot_problem(context, &machine) {
        return Err(problem);
    }
    let file = mark_file(context, &machine);
    if file.exists() && read_mark(&file).is_none() {
        return Err(Failure(format!("{} is not Guesthouse's. Move it away first.", file.display())));
    }
    own_files::remove_unfinished(context, &machine)?;
    let held = hold_disk(&machine)?;
    let disk = real_disk(&machine)?;
    let before = FileId::of(&disk)?;
    let kept = snapshot_file(context, &machine, &snapshot.tag, DISK_SUFFIX);
    let kept_held = hold(&kept)
        .map_err(|why| why.failure(&kept, "The snapshot's disk is in use by a VM. Stop it first."))?;
    let copy = own_files::begin(context, &machine, &disk, COPY_SUFFIX)?;
    let copied = prepare_snapshot_firmware(context, &machine, &snapshot.tag).and_then(|()| {
        copy_raw(&kept_held.open(&kept)?, &copy.file.path, "Going back", &|bytes| {
            task.step(&format!(
                "Copying the snapshot's {:.1} GiB, as its drive can't share them",
                bytes as f64 / GIB as f64
            ));
        })
    });
    let marked = copied.and_then(|()| {
        cut::point();
        let mark = Mark { tag: snapshot.tag.clone(), copy: copy.file.clone(), old: before };
        let text = serde_json::to_vec(&mark).map_err(|error| Failure(error.to_string()))?;
        own_files::replace(context, &machine, &file, |new| Ok(fs::write(new, text)?))?;
        Ok(mark)
    });
    if marked.is_err() {
        drop_firmware(context, &machine);
        copy.give_up();
    }
    let mark = marked?;
    // Held under its new name too, until its firmware settings have followed it.
    let _new = hold(&mark.copy.path).map_err(|why| why.failure(&mark.copy.path, DISK_IN_USE))?;
    cut::point();
    mark.put_in_place(&disk)?;
    drop(held);
    copy.end();
    cut::point();
    finish(task, snapshot)
}

/// All that follows the disk. Each step can be done again.
fn finish(task: &mut Task, snapshot: &Snapshot) -> Result<()> {
    let (context, machine) = (task.context, task.machine.clone());
    place_firmware(context, &machine)?;
    cut::point();
    put_notes_back(task, snapshot)?;
    cut::point();
    // Before the mark goes, as without it nothing would write these again.
    sync_machine_files(context, &machine)?;
    cut::point();
    remove_mark(context, &machine)
}

fn remove_mark(context: &Context, machine: &Machine) -> Result<()> {
    let mark = mark_file(context, machine);
    fs::remove_file(&mark)?;
    Ok(sync_folder(folder_of(&mark))?)
}

/// Goes on with a going back that was cut short, before a task does anything else to the machine. One cut
/// before the disk was replaced changed nothing, and is said once. Where nobody can say how far it came, the
/// mark stays and every task is refused, as the firmware settings and the TPM can be another time's than the
/// disk: only going back again gets past it, which replaces all of them.
pub(crate) fn finish_cut_short(task: &mut Task) -> Result<()> {
    let (context, machine) = (task.context, task.machine.clone());
    let file = mark_file(context, &machine);
    if DiskFormat::of_main(&machine) != DiskFormat::Raw || !file.exists() || task.action == GO_BACK_TASK {
        return Ok(());
    }
    let mark = read_mark(&file);
    let snapshot = mark.as_ref().and_then(|mark| find_snapshot(context, &machine, &mark.tag).ok());
    let disk = real_disk(&machine)?;
    let replaced = mark.as_ref().is_some_and(|mark| mark.copy.id.is_at(&disk));
    let as_it_was = mark.as_ref().is_some_and(|mark| mark.old.is_unchanged_at(&disk));
    let ready = as_it_was && mark.as_ref().is_some_and(|mark| mark.copy.id.is_at(&mark.copy.path));
    let (Some(mark), Some(snapshot), true) = (mark, snapshot, replaced || ready) else {
        if !as_it_was {
            return Err(Failure(format!(
                "Going back to a snapshot was cut short, and whether the disk is the snapshot's by now can't \
                 be told. Go back to a snapshot again, which puts all of it right. If the machine is to go on \
                 as it is, move {} away.",
                file.display()
            )));
        }
        remove_mark(context, &machine)?;
        return Err(Failure::new(
            "Going back to a snapshot was cut short before it changed the disk, so the machine is as it was. \
             Go back again if you still want to.",
        ));
    };
    task.step(&format!("Finishing going back to {}, which was cut short", snapshot.name));
    let now = if replaced { &disk } else { &mark.copy.path };
    let _new = hold(now).map_err(|why| why.failure(now, DISK_IN_USE))?;
    if !replaced {
        let _old = hold_disk(&machine)?;
        mark.put_in_place(&disk)?;
    }
    prepare_snapshot_firmware(context, &machine, &snapshot.tag)?;
    finish(task, &snapshot)?;
    Ok(write_log(context, &format!("{} went back to {} at last", machine.id, snapshot.name))?)
}

#[cfg(test)]
#[path = "going_back_tests.rs"]
mod tests;
