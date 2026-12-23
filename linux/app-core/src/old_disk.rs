//! What a machine leaves when it goes to its other backend: the disks it had there, where they are, and in
//! a folder of its own the firmware settings, the TPM and the notes about the guest as they were then. The
//! machine can be put back on them, and what it is on now is then what is kept. No disk is ever deleted
//! here: when the user has the machine forget them, they stay for the user to delete, and only the folder
//! goes.
//!
//! The folder is made whole under another name first. It says for which disks it was made, so one whose
//! switch never happened is told from one that did. It also says which files were put in it, and only those
//! are taken out again.

use crate::context::Context;
use crate::cut;
use crate::disk_image::backing::{BackingFile, check_before_use};
use crate::disk_image::format::DiskFormat;
use crate::disk_image::hold::{HeldDisk, hold};
use crate::disk_image::whole::{put_in_place, sync_files_in, sync_tree};
use crate::disk_users::{self, But};
use crate::duplicate::{DISK_IN_USE, disk_in_use, snapshot_disks, taken_gib};
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::{ExtraDisk, Machine, is_inside, sorted_names};
use crate::settings::write_json;
use crate::snapshot_state;
use crate::snapshots::{copy_tree, place_firmware, prepare_firmware};
use crate::vmm_backend::VmmBackend;
use guesthouse_snapshot_core::linux_host::{Place, note_text};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// In the machine's folder.
const FOLDER: &str = "old-disk";
/// The same while it is made.
const NEW_FOLDER: &str = "old-disk.new";
/// Both, which no copy and no export takes along.
pub(crate) const FOLDERS: [&str; 2] = [FOLDER, NEW_FOLDER];
pub(crate) const RECORD_FILE: &str = "record.json";
/// The same while it is written.
const NEW_RECORD_FILE: &str = "record.json.new";
const VARS_FILE: &str = "vars.fd";
const PLACE_FILE: &str = "place.json";
/// In the new folder, once it is whole and the machine is going back.
const GOING_MARK: &str = "going";
const TPM_FOLDER: &str = "tpm";
const STATE_FOLDER: &str = "state";

pub(crate) const NONE_KEPT: &str = "This machine has no disk from before a switch of its backend.";

/// A machine's disks and what runs them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setup {
    pub backend: VmmBackend,
    pub disk: String,
    #[serde(default)]
    pub extra_disks: Vec<ExtraDisk>,
    #[serde(default)]
    pub backing_files: Vec<BackingFile>,
}

impl Setup {
    pub(crate) fn of(machine: &Machine) -> Self {
        Self {
            backend: machine.vmm_backend,
            disk: machine.disk.clone(),
            extra_disks: machine.extra_disks.clone(),
            backing_files: machine.backing_files.clone(),
        }
    }

    pub(crate) fn give_to(&self, machine: &mut Machine) {
        machine.vmm_backend = self.backend;
        machine.disk.clone_from(&self.disk);
        machine.extra_disks.clone_from(&self.extra_disks);
        machine.backing_files.clone_from(&self.backing_files);
    }

    pub fn disks(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.disk.as_str()).chain(self.extra_disks.iter().map(|disk| disk.path.as_str()))
    }

    /// These disks as a machine's own, for what goes by the settings.
    fn on(&self, machine: &Machine) -> Machine {
        let mut machine = machine.clone();
        self.give_to(&mut machine);
        machine
    }

    /// Whether the machine is on it. An extra disk added or taken off since changes nothing about that.
    fn is_of(&self, machine: &Machine) -> bool {
        self.backend == machine.vmm_backend && self.disk == machine.disk
    }
}

/// What is kept, and what the machine is on instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OldDisk {
    pub kept: Setup,
    /// The machine's own at the time, which it still has.
    now: Setup,
    /// What was put in the folder's own folders, each after all that is in it.
    copied: Vec<String>,
}

impl OldDisk {
    /// The machine's extra disks that are not on it after going back, as they were attached since the switch.
    pub fn left_by_going_back<'a>(&self, machine: &'a Machine) -> Vec<&'a str> {
        let known = |path: &str| self.now.extra_disks.iter().any(|disk| disk.path == path);
        machine.extra_disks.iter().map(|disk| disk.path.as_str()).filter(|path| !known(path)).collect()
    }

    /// Every file of a disk that is kept, the snapshots of a raw one too, with what it takes in GiB.
    pub fn files(&self, context: &Context, machine: &Machine) -> Vec<(String, f64)> {
        let snapshots = snapshot_disks(context, &self.kept.on(machine));
        let all = self.kept.disks().map(str::to_owned).chain(snapshots);
        let there = all.filter(|disk| Path::new(disk).exists());
        there.map(|disk| (disk.clone(), taken_gib(&disk))).collect()
    }
}

fn inside(context: &Context, machine: &Machine, name: &str) -> PathBuf {
    machine.folder(context).join(name)
}

/// Whether it is a folder itself. What a link of its name leads to is somebody else's.
fn is_real(folder: &Path) -> bool {
    fs::symlink_metadata(folder).is_ok_and(|found| found.is_dir())
}

fn read_record(folder: &Path) -> Option<OldDisk> {
    if !is_real(folder) {
        return None;
    }
    let mut record: OldDisk =
        serde_json::from_str(&fs::read_to_string(folder.join(RECORD_FILE)).ok()?).ok()?;
    // Nothing outside the folder was put in it.
    let is_inside =
        |name: &String| Path::new(name).components().all(|part| matches!(part, Component::Normal(_)));
    record.copied.retain(is_inside);
    Some(record)
}

/// What a going back that was cut short is on its way to, if there is one.
fn going(context: &Context, machine: &Machine) -> Option<OldDisk> {
    let new = inside(context, machine, NEW_FOLDER);
    new.join(GOING_MARK).exists().then(|| read_record(&new)).flatten()
}

/// The disks such a going back puts the machine on.
pub fn going_to(context: &Context, machine: &Machine) -> Option<Setup> {
    going(context, machine).map(|going| going.now)
}

/// What the machine has from before its last switch, if anything.
pub fn old_disk(context: &Context, machine: &Machine) -> Option<OldDisk> {
    let in_force = read_record(&inside(context, machine, FOLDER));
    // One whose new folder has not got its name yet has it all the same.
    [in_force, going(context, machine)].into_iter().flatten().find(|old| old.now.is_of(machine))
}

/// What is in a folder, by its path from there, and each folder after that.
fn tree(folder: &Path, name: &str, found: &mut Vec<String>) {
    for inner in sorted_names(folder) {
        let path = folder.join(&inner);
        let name = format!("{name}/{inner}");
        if is_real(&path) { tree(&path, &name, found) } else { found.push(name) }
    }
    found.push(name.to_owned());
}

/// Takes what [`keep`] put in a folder out of it, and then the folder. Says whether that is gone: with
/// anything else in it, it stays.
fn take_away(folder: &Path) -> bool {
    let Some(real) = fs::canonicalize(folder).ok().filter(|_| is_real(folder)) else {
        return fs::symlink_metadata(folder).is_err();
    };
    let copied = read_record(folder).map(|record| record.copied).unwrap_or_default();
    // The record goes last, as it says what there is to take.
    let own = [VARS_FILE, PLACE_FILE, GOING_MARK, NEW_RECORD_FILE, RECORD_FILE].map(str::to_owned);
    for name in copied.into_iter().chain(own) {
        let path = folder.join(&name);
        // What a link leads to was not put there.
        if fs::canonicalize(&path).is_ok_and(|found| found == real.join(&name)) {
            let _ = if path.is_dir() { fs::remove_dir(path) } else { fs::remove_file(path) };
        }
    }
    let _ = fs::remove_dir(folder);
    fs::symlink_metadata(folder).is_err()
}

fn in_the_way(folder: &Path) -> String {
    format!("{} is not all Guesthouse's, so it stays. Move away what isn't.", folder.display())
}

/// Makes the folder for the disks `machine` has now, for when it goes to `next`. It counts once
/// [`put_in_force`] has given it its name and the settings say `next`.
pub(crate) fn keep(context: &Context, machine: &Machine, next: Setup) -> Result<()> {
    let folder = inside(context, machine, NEW_FOLDER);
    // One with the mark is all there is of what is kept: only the one before it can be in its way.
    if going(context, machine).is_some() {
        return Err(Failure(in_the_way(&inside(context, machine, FOLDER))));
    }
    if !take_away(&folder) {
        return Err(Failure(in_the_way(&folder)));
    }
    fs::create_dir(&folder)?;
    let mut copied = Vec::new();
    let tpm = machine.tpm_folder(context);
    if tpm.is_dir() {
        tree(&tpm, TPM_FOLDER, &mut copied);
    }
    copied
        .extend(snapshot_state::names(context, machine).iter().map(|name| format!("{STATE_FOLDER}/{name}")));
    copied.push(STATE_FOLDER.to_owned());
    write_json(&folder.join(RECORD_FILE), &OldDisk { kept: Setup::of(machine), now: next, copied })?;
    cut::point();
    if !machine.vars.is_empty() {
        fs::copy(&machine.vars, folder.join(VARS_FILE))?;
    }
    if tpm.is_dir() {
        copy_tree(&tpm, &folder.join(TPM_FOLDER))?;
    }
    snapshot_state::keep(context, machine, &folder.join(STATE_FOLDER))?;
    let place =
        Place { nvme: machine.nvme, virtio_disk: machine.virtio_disk, virtio_net: machine.virtio_net };
    fs::write(folder.join(PLACE_FILE), note_text("", false, place))?;
    Ok(sync_tree(&folder)?)
}

/// Gives the folder [`keep`] made its name, in place of any that has it: nothing in that is needed any more.
/// It waits if that one has something else in it.
pub(crate) fn put_in_force(context: &Context, machine: &Machine) -> Result<()> {
    let [folder, new] = FOLDERS.map(|name| inside(context, machine, name));
    if !take_away(&folder) {
        return Err(Failure(in_the_way(&folder)));
    }
    cut::point();
    put_in_place(&new, &folder)?;
    cut::point();
    // It means nothing under that name.
    let _ = fs::remove_file(folder.join(GOING_MARK));
    Ok(())
}

/// The setup's disks held, or refused if a VM has one. qemu-img, which works on a qcow2, has locks of its own.
fn hold_all(setup: &Setup, machine: &Machine) -> Result<Vec<HeldDisk>> {
    let theirs = setup.on(machine);
    let mut held = Vec::new();
    for disk in setup.disks().filter(|disk| Path::new(disk).exists()) {
        let format = DiskFormat::of(&theirs, disk);
        if format == DiskFormat::Raw {
            held.push(hold(Path::new(disk)).map_err(|why| why.failure(Path::new(disk), DISK_IN_USE))?);
        } else if let Some(refused) = disk_in_use(disk, format, DISK_IN_USE) {
            return Err(refused);
        }
    }
    Ok(held)
}

/// The machine once it is back on what it had, if its settings of today go with that.
fn gone_back(context: &Context, machine: &Machine, to: &Setup) -> Result<Machine> {
    let place = fs::read_to_string(inside(context, machine, FOLDER).join(PLACE_FILE))?;
    let place: serde_json::Value = serde_json::from_str(&place).unwrap_or_default();
    let mut back = to.on(machine);
    for (key, on) in [
        ("nvme", &mut back.nvme),
        ("virtio_disk", &mut back.virtio_disk),
        ("virtio_net", &mut back.virtio_net),
    ] {
        *on = place[key].as_bool().unwrap_or(*on);
    }
    back.check_to_save(context)?;
    Ok(back)
}

/// Puts the machine back on the disks it had, and keeps the ones it has now in their place. Returns what there
/// is to say of it.
///
/// Everything that can fail comes first. Once the folder for the disks it has now is whole and marked, this
/// is only finished: see [`finish_cut_short`].
pub(crate) fn put_back(context: &Context, machine: &mut Machine) -> Result<Option<String>> {
    let old = old_disk(context, machine).ok_or_else(|| Failure::new(NONE_KEPT))?;
    if let Some(missing) = old.kept.disks().find(|disk| !Path::new(disk).is_file()) {
        return Err(Failure(format!("Its disk from before, {missing}, is missing.")));
    }
    let _held = (hold_all(&old.kept, machine)?, hold_all(&Setup::of(machine), machine)?);
    if DiskFormat::of_main(&old.kept.on(machine)) == DiskFormat::Qcow2 {
        check_before_use(&old.kept.disk, &old.kept.backing_files, "The machine did not go back")?;
    }
    keep(context, machine, old.kept.clone())?;
    // All that is to be put back can be read. A link leads to somebody else's.
    let folder = inside(context, machine, FOLDER);
    let vars = (!machine.vars.is_empty()).then_some(VARS_FILE);
    for name in old.copied.iter().map(String::as_str).chain(vars) {
        let path = folder.join(name);
        if path.is_symlink() || fs::File::open(&path).is_err() {
            return Err(Failure(format!(
                "The machine did not go back, as {} can't be read, which goes with its disk from before.",
                path.display()
            )));
        }
    }
    gone_back(context, machine, &old.kept)?;
    cut::point();
    let new = inside(context, machine, NEW_FOLDER);
    fs::write(new.join(GOING_MARK), "")?;
    sync_files_in(&new)?;
    cut::point();
    finish(context, machine, &old.kept)
}

/// The firmware settings, the TPM and the notes from the old folder, then the settings, then the new folder
/// in its place. Each can be done again, and the old folder is there until the settings are.
fn finish(context: &Context, machine: &mut Machine, to: &Setup) -> Result<Option<String>> {
    if !to.is_of(machine) {
        let folder = inside(context, machine, FOLDER);
        let back = gone_back(context, machine, to)?;
        prepare_firmware(context, machine, &folder.join(VARS_FILE), &folder.join(TPM_FOLDER))?;
        place_firmware(context, machine)?;
        cut::point();
        snapshot_state::restore(context, machine, &folder.join(STATE_FOLDER))?;
        crate::auto_snapshot::record::forget(context, machine);
        cut::point();
        sync_machine_files(context, machine)?;
        back.save_disks(context)?;
        *machine = back;
    }
    cut::point();
    // The machine is back. If the new folder has to wait for its name, the next task tries again.
    Ok(put_in_force(context, machine).err().map(|waits| waits.0))
}

/// The firmware settings, the TPM and the files right in the machine's folder, all on the drive.
pub(crate) fn sync_machine_files(context: &Context, machine: &Machine) -> Result<()> {
    if !machine.vars.is_empty() {
        sync_files_in(Path::new(&machine.vars).parent().unwrap_or(Path::new("/")))?;
    }
    let tpm = machine.tpm_folder(context);
    if tpm.is_dir() {
        sync_tree(&tpm)?;
    }
    Ok(sync_files_in(&machine.folder(context))?)
}

/// Goes on with a [`put_back`] that was cut short, or undoes a switch that was, before a task does anything
/// else to the machine. Returns what there is to say of it.
pub(crate) fn finish_cut_short(context: &Context, machine: &mut Machine) -> Result<Option<String>> {
    let Some(to) = going_to(context, machine) else { return undo_cut_short(context, machine) };
    let _held = hold_all(&Setup::of(machine), machine)?;
    finish(context, machine, &to)
}

/// Has the machine forget the disks it had, which all stay. Returns what there is to say of it.
pub(crate) fn forget(context: &Context, machine: &Machine) -> Result<Option<String>> {
    let folder = inside(context, machine, FOLDER);
    // Until a going back is done, its folder is all there is of what the machine had.
    if going(context, machine).is_some() {
        return Err(Failure(format!("Going back is not finished yet. {}", in_the_way(&folder))));
    }
    Ok((!take_away(&folder)).then(|| in_the_way(&folder)))
}

/// The kept disks that are not in the machine's folder, which stay when that goes.
pub(crate) fn elsewhere(context: &Context, machine: &Machine) -> Vec<String> {
    let own = machine.folder(context);
    let old = old_disk(context, machine);
    let disks = old.iter().flat_map(|old| old.kept.disks());
    disks.filter(|disk| Path::new(disk).exists() && !is_inside(disk, &own)).map(str::to_owned).collect()
}

/// The folder, if it is of neither the disk the machine has nor one it is going to. Its settings were
/// changed by hand, and what is in there is still the user's.
pub(crate) fn of_another_disk(context: &Context, machine: &Machine) -> Option<PathBuf> {
    let folder = inside(context, machine, FOLDER);
    (fs::symlink_metadata(&folder).is_ok() && old_disk(context, machine).is_none()).then_some(folder)
}

/// Undoes what a switch that never came to its end did to the machine beside its settings, and says which
/// disks it may have written already. Nobody can tell whose those are by now, so they stay. The firmware
/// settings can be raw since, which either backend reads.
pub(crate) fn undo_cut_short(context: &Context, machine: &Machine) -> Result<Option<String>> {
    let [folder, new] = FOLDERS.map(|name| inside(context, machine, name));
    let mut said = Vec::new();
    if old_disk(context, machine).is_none() {
        let ours = |folder: &Path| read_record(folder).filter(|record| record.kept.is_of(machine));
        let in_force = ours(&folder);
        if in_force.is_some() {
            snapshot_state::restore(context, machine, &folder.join(STATE_FOLDER))?;
        }
        let begun = ours(&new).or_else(|| in_force.clone());
        let unused = |disk: &&str| {
            Path::new(disk).is_file() && disk_users::check_file(context, Path::new(disk), But::Nobody).is_ok()
        };
        let left: Vec<&str> = begun.iter().flat_map(|record| record.now.disks()).filter(unused).collect();
        if !left.is_empty() {
            said.push(format!(
                "A switch was cut short, and nothing uses {} now. Look at what that is, and delete it if you \
                 don't need it.",
                left.join(" or ")
            ));
        }
        if in_force.is_some() && !take_away(&folder) {
            said.push(in_the_way(&folder));
        }
    }
    if going(context, machine).is_none() && !take_away(&new) {
        said.push(in_the_way(&new));
    }
    let said = said.join(" ");
    if said.is_empty() {
        return Ok(None);
    }
    write_log(context, &format!("{}: {said}", machine.id))?;
    Ok(Some(said))
}
