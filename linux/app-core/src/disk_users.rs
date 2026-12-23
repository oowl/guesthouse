//! Whose a file is, asked before any is deleted. First, whether a machine needs it. A machine needs what its settings name, its
//! disks and the files they are built on among them, the same of what it keeps from before a switch of its
//! backend, and the disks of its snapshots.
//!
//! The files are read as they are, and not as a machine's settings: a machine that can't start on this PC now,
//! or that a newer app wrote, needs its disks as well. One that can't be read at all may need any file.

use crate::context::Context;
use crate::duplicate::snapshot_disks;
use crate::failure::{Failure, Result};
use crate::machine::{DRIVES_FOLDER, MACHINE_FILE, Machine, is_inside, sorted_names};
use crate::old_disk::{FOLDERS, RECORD_FILE, old_disk};
use crate::snapshots::{SNAPSHOTS, raw::DISK_SUFFIX};
use guesthouse_snapshot_core::linux_host::is_snapshot_tag;
use serde_json::Value;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// What isn't asked, as it goes with the file or lets go of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum But<'a> {
    Nobody,
    /// All of this machine.
    Machine(&'a Machine),
    /// This machine's snapshots.
    SnapshotsOf(&'a Machine),
    /// This machine's settings as they are saved, as it is to have these instead.
    After(&'a Machine),
}

/// The file a path leads to, or the path itself if there is none.
fn real(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// Every full path in it, whatever names it.
fn paths_in(value: &Value, found: &mut Vec<PathBuf>) {
    match value {
        Value::String(text) if text.starts_with('/') => found.push(real(Path::new(text))),
        Value::Array(all) => all.iter().for_each(|value| paths_in(value, found)),
        Value::Object(all) => all.values().for_each(|value| paths_in(value, found)),
        _ => {}
    }
}

fn read(file: &Path) -> Result<Value> {
    let text = match fs::read_to_string(file) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Value::Null),
        text => text.map_err(|error| error.to_string()),
    };
    text.and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string())).map_err(|why| {
        Failure(format!(
            "Nothing was changed, as {} can't be read, which says what that machine needs: {why}",
            file.display()
        ))
    })
}

/// What the machine in this folder keeps from before a switch, as its settings were.
fn kept_settings(folder: &Path) -> Result<Vec<Value>> {
    let read = |kept: &&str| Ok(read(&folder.join(kept).join(RECORD_FILE))?["kept"].clone());
    FOLDERS.iter().map(read).collect()
}

/// Refuses if a machine needs a file that `goes` says is about to. It is asked about where each really is.
pub(crate) fn check_unneeded(context: &Context, goes: &dyn Fn(&Path) -> bool, but: But<'_>) -> Result<()> {
    let machines = &context.paths.machines;
    for id in sorted_names(machines) {
        let folder = machines.join(&id);
        let is = |machine: &Machine| machine.id == id;
        // A hidden folder is the app's own work in progress.
        if id.starts_with('.') || !folder.is_dir() || matches!(but, But::Machine(machine) if is(machine)) {
            continue;
        }
        let settings = match but {
            But::After(machine) if is(machine) => {
                serde_json::to_value(machine).map_err(|error| Failure(error.to_string()))?
            }
            _ => read(&folder.join(MACHINE_FILE))?,
        };
        let mut needed = Vec::new();
        paths_in(&settings, &mut needed);
        kept_settings(&folder)?.iter().for_each(|kept| paths_in(kept, &mut needed));
        if !matches!(but, But::SnapshotsOf(machine) if is(machine)) {
            let snapshots = folder.join(SNAPSHOTS);
            let disks = sorted_names(&snapshots).into_iter().filter(|name| name.ends_with(DISK_SUFFIX));
            needed.extend(disks.map(|name| real(&snapshots.join(name))));
        }
        if let Some(file) = needed.iter().find(|file| goes(file)) {
            let name = settings["name"].as_str().unwrap_or(&id);
            return Err(Failure(format!("Nothing was deleted, as {name} needs {}.", file.display())));
        }
    }
    Ok(())
}

/// Whether two names are one file, by a link of either kind too.
pub(crate) fn is_same_file(one: &Path, other: &Path) -> bool {
    let file = |path: &Path| fs::metadata(path).ok().map(|found| (found.dev(), found.ino()));
    file(one).is_some_and(|one| file(other) == Some(one))
}

/// Refuses a file that is no disk by itself: a machine's firmware settings or image, what a disk of one is
/// built on, or part of a snapshot.
pub(crate) fn check_stands_by_itself(context: &Context, file: &Path) -> Result<()> {
    let machines = &context.paths.machines;
    for id in sorted_names(machines).into_iter().filter(|id| !id.starts_with('.')) {
        let folder = machines.join(&id);
        let settings = read(&folder.join(MACHINE_FILE))?;
        let mut inner = Vec::new();
        for part in ["vars", "opencore", "android_data", "backing_files"] {
            paths_in(&settings[part], &mut inner);
        }
        kept_settings(&folder)?.iter().for_each(|kept| paths_in(&kept["backing_files"], &mut inner));
        inner.extend(FOLDERS.map(|kept| folder.join(kept).join("vars.fd")));
        let snapshots = folder.join(SNAPSHOTS);
        inner.extend(sorted_names(&snapshots).iter().map(|name| snapshots.join(name)));
        if inner.iter().any(|inner| is_same_file(inner, file)) {
            let name = settings["name"].as_str().unwrap_or(&id);
            return Err(Failure(format!("{} is a part of {name}, and no disk by itself.", file.display())));
        }
    }
    Ok(())
}

/// [`check_unneeded`] for one file.
pub(crate) fn check_file(context: &Context, file: &Path, but: But<'_>) -> Result<()> {
    let file = real(file);
    check_unneeded(context, &|needed| needed == file, but)
}

/// [`check_unneeded`] for all that is in a folder, wherever a link of its name leads.
pub(crate) fn check_folder(context: &Context, folder: &Path, but: But<'_>) -> Result<()> {
    let folder = real(folder);
    check_unneeded(context, &|needed| needed.starts_with(&folder), but)
}

/// From this size on a file in a machine's folder that nothing here knows may be somebody's disk.
const LARGE_BYTES: u64 = 1 << 20;
/// What Guesthouse itself puts right in a machine's folder that can be as large as that.
const OWN_FILES: [&str; 6] = [
    "OVMF_CODE.fd",
    "answer.iso",
    "installer.part",
    "intel-hardware-desktop-daemon.out",
    "thumbnail.png",
    "virtio-scratch.img",
];
/// The folders that are all its own: what installs, reports and runs leave, and caches of guests.
const OWN_FOLDERS: [&str; 7] =
    ["answer-disc.new", "boot", "boot.part", "gpu-cache", "seed", "test-report", "throwaway"];

/// Whether a file, by its path from the machine's folder, is one that Guesthouse makes. The disks and firmware
/// settings that a machine's own settings name are not among them.
fn is_known(path: &Path) -> bool {
    let parts: Vec<&str> = path.iter().filter_map(|part| part.to_str()).collect();
    match parts[..] {
        [name] => OWN_FILES.contains(&name),
        [folder, name] if folder == SNAPSHOTS => name.strip_suffix(".fd").is_some_and(is_snapshot_tag),
        [folder, "vars.fd"] if FOLDERS.contains(&folder) => true,
        [DRIVES_FOLDER, _, "vars.fd"] => true,
        [folder, ..] => OWN_FOLDERS.contains(&folder),
        [] => false,
    }
}

fn large_files_in(folder: &Path, found: &mut Vec<PathBuf>) {
    for path in sorted_names(folder).into_iter().map(|name| folder.join(name)) {
        match fs::symlink_metadata(&path) {
            Ok(inner) if inner.is_dir() => large_files_in(&path, found),
            Ok(file) if file.is_file() && file.len() >= LARGE_BYTES => found.push(path),
            _ => {}
        }
    }
}

/// What in the machine's folder may be somebody's disk: every large file that Guesthouse didn't make for the
/// machine as it is. The user put it there, or took it off the machine, or it is kept from before a switch of
/// its backend.
pub(crate) fn others_in_folder(context: &Context, machine: &Machine) -> Vec<PathBuf> {
    let folder = machine.folder(context);
    let (made, attached): (Vec<_>, Vec<_>) = machine.extra_disks.iter().partition(|disk| disk.made);
    let mut own = vec![&machine.disk, &machine.vars, &machine.opencore, &machine.android_data];
    own.extend(made.iter().map(|disk| &disk.path));
    if machine.macos() {
        // A Mac's installer is a disk of its own.
        own.push(&machine.iso);
    }
    let snapshots = snapshot_disks(context, machine);
    let own: Vec<PathBuf> = own.into_iter().chain(&snapshots).map(|path| real(Path::new(path))).collect();
    let mut found = Vec::new();
    large_files_in(&folder, &mut found);
    found.retain(|path| !path.strip_prefix(&folder).is_ok_and(is_known));
    // These whatever their size.
    let kept = old_disk(context, machine).map(|old| old.kept);
    let kept = kept.iter().flat_map(|kept| kept.disks());
    let named = attached.iter().map(|disk| disk.path.as_str()).chain(kept);
    found.extend(named.filter(|path| is_inside(path, &folder)).map(PathBuf::from));
    found.retain(|path| !own.contains(&real(path)));
    found.sort();
    found.dedup();
    found
}
