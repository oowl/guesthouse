// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A machine's snapshots. One is a folder of APFS clones of the files that hold what the machine is,
//! in `Snapshots/<id>/` inside the machine's folder, with an index beside them; the rules that take
//! plain values are the shared crate's `mac_host`. Kept: its disk, its firmware variables (the boot
//! entries and Secure Boot keys, which Windows changes as it updates), its writable extra disks
//! (`extra_disks`) and its vTPM's state folder (`tpm/`, where BitLocker and Windows Hello keep what
//! opens the disk: a disk put back without the TPM state of its time may not open). Snapshots taken
//! before the last two were kept have neither, and going back to one leaves the machine's as they are.
//!
//! An extra disk is left out when the guest cannot write it (read-only: nothing to keep), when it is
//! on another volume than the machine's folder (a snapshot of it would be a full copy, not a clone),
//! and when another machine has it too, writable (going back would change that machine's disk); the
//! last two are named in the snapshot's entry. Going back puts back the extra disks the machine still
//! has exclusively writable. A disk detached or shared since stays as it is.
//!
//! The rest of the folder stays out. `machine.json` holds what the person chose (the name, processors,
//! memory, graphics, sharing), which going back should no more undo than the Linux host's does; the
//! firmware code and an option ROM are never written; the install's files are gone by the time a
//! snapshot can be taken; and the screen's last size is the window's, not the guest's.
//!
//! One thing more goes with a Linux machine's disk: the driver version its guest last reported, since
//! a disk from before a driver went in has the older driver. A snapshot keeps the version beside its
//! clones and going back puts it back; one taken before this kept none, and going back to it leaves
//! the version unknown.
//!
//! A running machine's snapshot (`take_running`) is the same clones, made while the machine is held
//! for a moment (`running`). Going back is for a stopped machine only.
//!
//! Going back clones the snapshot's files beside the machine's, writes in the index that it is going
//! back, renames them over the machine's and clears the mark. A crash before the mark leaves the
//! machine as it was, and the clones beside it are removed; one after it is finished by the next
//! snapshot call or start, as the clones were whole before the mark was written. Like the Linux host,
//! going back takes no snapshot of its own first: the app says what is lost and asks.

mod clone;
mod running;

#[cfg(test)]
use crate::agent::PID_FILE;
use crate::driver_version;
use crate::install::state::{self as install_state, Phase};
#[cfg(test)]
use crate::process;
use crate::store::{self, Machine};
pub use clone::private_bytes;
use guesthouse_basics::json_file::{with_suffix, write_json};
use guesthouse_snapshot_core::mac_host::{
    self, DISK, Entry, FIRMWARE_VARS, FOLDER, GOING_BACK_SUFFIX, INDEX, Index, KeptDisk, LOCK, OLD_SUFFIX,
    TAKING_SUFFIX, TPM,
};
pub use guesthouse_snapshot_core::mac_host::{LeftOut, LeftOutWhy, MAX_SNAPSHOT_NAME, MOST, Running};
pub use running::{Hold, Taken, take_running};
use serde::Serialize;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// How long a start or a snapshot waits for the machine's folder lock. Clearing up after a run takes
/// a few seconds when one of its processes has to be killed.
const LOCK_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// How long the start after a restart waits: it holds up no request, and nobody is there to try again.
const RESTART_LOCK_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });
const LOCK_POLL: Duration = Duration::from_millis(50);

/// Why a machine cannot be started, or copied, just now.
#[derive(Debug)]
pub struct Denied {
    /// Only because another process was at the machine for too long, which says nothing of it.
    pub busy: bool,
    pub why: String,
}

impl From<String> for Denied {
    fn from(why: String) -> Denied {
        Denied { busy: false, why }
    }
}

impl From<&str> for Denied {
    fn from(why: &str) -> Denied {
        why.to_owned().into()
    }
}

impl From<Denied> for String {
    fn from(denied: Denied) -> String {
        denied.why
    }
}

/// Whether to go on waiting for a lock after so long.
type GoOn<'a> = &'a dyn Fn(Duration) -> bool;

/// How a start or a snapshot that somebody asked for waits.
pub(crate) fn asked_for(waited: Duration) -> bool {
    waited < LOCK_WAIT
}

/// How the start after a restart waits, which is given up earlier once not `wanted`.
pub(crate) fn restarting(waited: Duration, wanted: bool) -> bool {
    wanted && waited < RESTART_LOCK_WAIT
}

/// Said of a snapshot the index no longer has, as the Linux host says it.
const GONE: &str = "That snapshot is gone.";

/// A snapshot as the app is told of it.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub id: u64,
    pub name: String,
    /// Seconds since 1970 in UTC.
    pub taken: u64,
    /// What its clones hold that nothing else shares, which deleting it frees; `None` where the
    /// volume doesn't say. Just after it is taken this is next to nothing: a clone shares every
    /// block with the machine's file until the guest writes over it.
    pub own_bytes: Option<u64>,
    /// Set when it was taken while the machine ran: going back starts the machine from that
    /// moment, as after a power cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<Running>,
    /// The extra disks it keeps, as the machine has them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_disks: Vec<String>,
    /// It keeps the vTPM's state.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tpm: bool,
    /// Writable extra disks it does not keep, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
}

/// Where a machine's state and its snapshots are.
struct Place {
    name: String,
    folder: PathBuf,
    disk: PathBuf,
    vars: PathBuf,
    /// Its extra disks the guest can write, as attached now.
    extra: Vec<PathBuf>,
    /// The vTPM's state folder, whether or not there is one.
    tpm: PathBuf,
    snapshots: PathBuf,
    /// A Linux machine's folder, where its guest's reported driver version is kept.
    driver_of: Option<PathBuf>,
}

/// One file a snapshot keeps: the machine's, its clone's name, and what it is in a sentence.
struct Kept {
    file: PathBuf,
    kept_as: String,
    what: String,
}

/// What a snapshot of the machine as it is now keeps.
struct Plan {
    files: Vec<Kept>,
    extra_disks: Vec<KeptDisk>,
    tpm: bool,
    left_out: Vec<LeftOut>,
}

impl Place {
    fn of(machine: &Machine) -> Result<Place, String> {
        let launch = machine.launch.as_ref().ok_or_else(|| {
            format!("{} has no firmware files in machine.json, so it has no snapshots here.", machine.name)
        })?;
        let folder = PathBuf::from(&machine.folder);
        Ok(Place {
            name: machine.name.clone(),
            disk: launch.disk.clone(),
            vars: launch.firmware_vars.clone(),
            extra: writable_extra_disks(machine),
            tpm: folder.join(TPM),
            snapshots: folder.join(FOLDER),
            driver_of: (machine.kind == crate::launch::LINUX).then(|| folder.clone()),
            folder,
        })
    }

    fn snapshot(&self, id: u64) -> PathBuf {
        self.snapshots.join(mac_host::folder_name(id))
    }

    /// Check again at commit and at crash recovery. A disk may have become shared
    /// since the snapshot or even since its replacement was staged.
    fn private_extra(&self) -> Result<Vec<&Path>, String> {
        if self.extra.is_empty() {
            return Ok(Vec::new());
        }
        let machines = self.folder.parent().ok_or("Cannot locate the other machines.")?;
        let others = disks_of_other_machines(machines, &self.folder)?;
        Ok(self
            .extra
            .iter()
            .map(PathBuf::as_path)
            .filter(|disk| !others.contains(&same_file(disk)))
            .collect())
    }

    fn files_put_back(&self) -> Result<impl Iterator<Item = &Path>, String> {
        Ok([self.disk.as_path(), self.vars.as_path()].into_iter().chain(self.private_extra()?))
    }

    /// How an extra disk is named in an entry: inside the machine's folder by its place there, so
    /// the folder may move; elsewhere whole.
    fn key(&self, disk: &Path) -> String {
        disk.strip_prefix(&self.folder).unwrap_or(disk).display().to_string()
    }

    fn resolve(&self, key: &str) -> PathBuf {
        self.folder.join(key)
    }

    /// What a snapshot of the machine as it is now keeps; `machines` holds the other machines, which
    /// say which disks they share with this one.
    fn plan(&self, machines: &Path) -> Result<Plan, String> {
        let mut plan = Plan {
            files: vec![
                Kept { file: self.disk.clone(), kept_as: DISK.into(), what: format!("{}'s disk", self.name) },
                Kept {
                    file: self.vars.clone(),
                    kept_as: FIRMWARE_VARS.into(),
                    what: format!("{}'s firmware settings", self.name),
                },
            ],
            extra_disks: Vec::new(),
            tpm: self.tpm.is_dir(),
            left_out: Vec::new(),
        };
        let others = disks_of_other_machines(machines, &self.folder)?;
        let volume = fs::metadata(&self.snapshots).map(|found| found.dev()).ok();
        for disk in &self.extra {
            let path = self.key(disk);
            let why = if others.contains(&same_file(disk)) {
                Some(LeftOutWhy::Shared)
            } else if fs::metadata(disk).is_ok_and(|found| Some(found.dev()) != volume) {
                Some(LeftOutWhy::OtherVolume)
            } else {
                None
            };
            if let Some(why) = why {
                plan.left_out.push(LeftOut { path, why });
                continue;
            }
            let kept_as = mac_host::extra_disk_name(plan.extra_disks.len() + 1);
            let what = format!("{}'s extra disk {}", self.name, disk.display());
            plan.files.push(Kept { file: disk.clone(), kept_as: kept_as.clone(), what });
            plan.extra_disks.push(KeptDisk { path, kept_as });
        }
        Ok(plan)
    }
}

impl Plan {
    /// Refuses a snapshot one of whose files is missing, before anything is held or made.
    fn check_there(&self) -> Result<(), String> {
        match self.files.iter().find(|kept| !kept.file.is_file()) {
            Some(kept) => Err(format!("{} is not there: {}", kept.what, kept.file.display())),
            None => Ok(()),
        }
    }

    /// Makes the clones in `into`.
    fn clone_into(&self, place: &Place, into: &Path) -> Result<(), String> {
        for kept in &self.files {
            if !kept.file.is_file() {
                return Err(format!("{} is not there: {}", kept.what, kept.file.display()));
            }
            clone::clone_file(&kept.file, &into.join(&kept.kept_as), &kept.what)?;
        }
        if self.tpm {
            clone::clone_folder(&place.tpm, &into.join(TPM), &format!("{}'s vTPM state", place.name))?;
        }
        Ok(())
    }

    /// Writes into the snapshot's entry what it keeps.
    fn describe(&self, entry: &mut Entry) {
        entry.extra_disks = self.extra_disks.clone();
        entry.tpm = self.tpm;
        entry.left_out = self.left_out.clone();
    }
}

/// The machine's extra disks the guest can write: a read-only one never changes, so there is
/// nothing of it to keep.
fn writable_extra_disks(machine: &Machine) -> Vec<PathBuf> {
    machine.extra_disks.iter().filter(|disk| !disk.read_only).map(|disk| PathBuf::from(&disk.path)).collect()
}

/// Another machine may use our extra disk as its main disk, too.
fn disks_of_other_machines(machines: &Path, folder: &Path) -> Result<Vec<PathBuf>, String> {
    let listing = store::list(machines).map_err(|e| format!("Cannot check for shared disks: {e}"))?;
    let folder = same_file(folder);
    Ok(listing
        .machines
        .iter()
        .filter(|other| same_file(Path::new(&other.folder)) != folder)
        .flat_map(|other| std::iter::once(PathBuf::from(&other.disk)).chain(writable_extra_disks(other)))
        .map(|disk| same_file(&disk))
        .collect())
}

/// A path as compared with another for being the same file.
fn same_file(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The machine's snapshots, oldest first.
pub fn list(machines: &Path, id: &str) -> Result<Vec<Shown>, String> {
    let place = Place::of(&store::find(machines, id)?)?;
    let index = read_index(&place.snapshots)?;
    Ok(mac_host::shown(&index)
        .into_iter()
        .map(|entry| Shown {
            own_bytes: clone::private_bytes_within(&place.snapshot(entry.id)),
            id: entry.id,
            name: entry.name,
            taken: entry.taken,
            running: entry.running,
            extra_disks: entry.extra_disks.into_iter().map(|kept| kept.path).collect(),
            tpm: entry.tpm,
            left_out: entry.left_out,
        })
        .collect())
}

/// Starting and copying a stopped machine must exclude one another even when
/// guesthouse-vm works without the agent. Lock the stable machine directory:
/// machine.json is replaced on edits and there may be no snapshots folder yet.
/// Keep this through the clones or until the new PID is visible to other clients.
///
/// An agent that clears up after the last run has it too (`lock_ended`), so it is waited for.
pub(crate) fn lock_stopped(machines: &Path, machine: &Machine, go_on: GoOn) -> Result<File, Denied> {
    let dir = File::open(&machine.folder).map_err(|e| format!("Cannot open {}: {e}", machine.folder))?;
    if !lock_in_time(&dir, go_on).map_err(|e| format!("Cannot lock {}: {e}", machine.folder))? {
        let why = format!("{} is starting, stopping or taking a snapshot.", machine.name);
        return Err(Denied { busy: true, why });
    }
    refuse_running(machines, machine)?;
    // The lock outlives the folder: a copy that is deleted when it stops went while this waited.
    if !Path::new(&machine.folder).exists() {
        return Err(format!("{} was deleted when it stopped.", machine.name).into());
    }
    Ok(dir)
}

/// Locks `file` for as long as it is open. False when another still has it and `go_on` says no.
fn lock_in_time(file: &File, go_on: GoOn) -> std::io::Result<bool> {
    let began = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(fs::TryLockError::WouldBlock) if go_on(began.elapsed()) => thread::sleep(LOCK_POLL),
            Err(fs::TryLockError::WouldBlock) => return Ok(false),
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// The same lock, to clear up after a run whose VMM is gone. `None` when the run folder is not that
/// run's any more: a start has the lock, or the VMM it started runs.
pub(crate) fn lock_ended(machines: &Path, id: &str) -> Option<File> {
    let run_dir = store::run_folder(machines, id);
    // A machine whose folder is gone can't start, so then the run folder will do.
    let dir = File::open(machines.join(id)).or_else(|_| File::open(&run_dir)).ok()?;
    dir.try_lock().ok()?;
    crate::vmm::live_pid(&run_dir).is_none().then_some(dir)
}

/// `lock_ended`, waiting for a snapshot or another that clears up. A start is not waited for once
/// its VMM runs.
pub(crate) fn wait_ended(machines: &Path, id: &str) -> Option<File> {
    let run_dir = store::run_folder(machines, id);
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        if let Some(held) = lock_ended(machines, id) {
            return Some(held);
        }
        let over = crate::vmm::live_pid(&run_dir).is_some() || !machines.join(id).exists();
        if over || Instant::now() >= deadline {
            return None;
        }
        thread::sleep(LOCK_POLL);
    }
}

/// Takes a snapshot of the stopped machine `id` called `name`, at `now` in seconds since 1970, and
/// says its ID. The clones are made in a folder of their own that becomes the snapshot's only once
/// all of them are there, and the snapshot counts once the index names it.
pub fn take(machines: &Path, id: &str, name: &str, now: u64) -> Result<u64, String> {
    take_with(machines, id, name, now, None).map(|taken| taken.id)
}

/// A snapshot of the stopped machine, or of the running one `hold` holds while its clones are made.
fn take_with(
    machines: &Path,
    id: &str,
    name: &str,
    now: u64,
    hold: Option<&mut dyn Hold>,
) -> Result<Taken, String> {
    let machine = store::find(machines, id)?;
    let place = Place::of(&machine)?;
    let _stopped = hold.is_none().then(|| lock_stopped(machines, &machine, &asked_for)).transpose()?;
    let _held = lock(&place.snapshots)?;
    if hold.is_some() {
        refuse_installing(&machine)?;
        // A start finishes a going back before QEMU opens the disk, so a running machine has none
        // under way, and nothing is ever renamed under a running guest.
        if read_index(&place.snapshots)?.going_back.is_some() {
            return Err(format!("{} is still being put back to a snapshot.", place.name));
        }
        remove_going_back_clones(&place);
    } else {
        refuse_installing(&machine)?;
        finish_going_back_in(&place)?;
    }
    let mut index = read_index(&place.snapshots)?;
    remove_leftovers(&place.snapshots, &index);
    let plan = place.plan(machines)?;
    plan.check_there()?;
    let snapshot = mac_host::add(&mut index, &place.name, name, now)?;
    let taking = with_suffix(&place.snapshot(snapshot), TAKING_SUFFIX);
    fs::create_dir_all(&taking).map_err(|e| format!("Cannot make {}: {e}", taking.display()))?;
    let clone = || plan.clone_into(&place, &taking);
    let made = match hold {
        None => clone().map(|()| None),
        Some(hold) => running::held(hold, clone).map(Some),
    };
    let made = made
        .inspect(|_| {
            place.driver_of.iter().for_each(|machine| driver_version::carry_reported(machine, &taking))
        })
        .and_then(|running| rename(&taking, &place.snapshot(snapshot)).map(|()| running))
        .and_then(|running| {
            if let Some(entry) = index.snapshots.iter_mut().find(|entry| entry.id == snapshot) {
                entry.running = running;
                plan.describe(entry);
            }
            write_index(&place.snapshots, &index).map(|()| Taken { id: snapshot, running })
        });
    if made.is_err() {
        let _ = fs::remove_dir_all(&taking);
        let _ = fs::remove_dir_all(place.snapshot(snapshot));
    }
    made
}

/// Puts the stopped machine `id` back as the snapshot `snapshot` has it: disk and firmware settings,
/// and, where the snapshot keeps them, the extra disks the machine still has and the vTPM's state.
/// The snapshot stays, as do the others. What the machine holds now is gone: the app asks first.
pub fn go_back(machines: &Path, id: &str, snapshot: u64) -> Result<(), String> {
    let machine = store::find(machines, id)?;
    let place = Place::of(&machine)?;
    let _held = lock(&place.snapshots)?;
    refuse_unless_stopped(machines, &machine)?;
    finish_going_back_in(&place)?;
    let mut index = read_index(&place.snapshots)?;
    let entry = index.snapshots.iter().find(|entry| entry.id == snapshot).cloned().ok_or(GONE)?;
    let from = place.snapshot(snapshot);
    let mut put_back =
        vec![(from.join(DISK), place.disk.clone()), (from.join(FIRMWARE_VARS), place.vars.clone())];
    let private = place.private_extra()?;
    for kept in &entry.extra_disks {
        let disk = place.resolve(&kept.path);
        // One detached, shared or made read-only since is no longer this machine's to change.
        if private.iter().any(|attached| same_file(attached) == same_file(&disk)) {
            put_back.push((from.join(&kept.kept_as), disk));
        }
    }
    for (kept, file) in &put_back {
        let back = with_suffix(file, GOING_BACK_SUFFIX);
        let _ = fs::remove_file(&back);
        let what = format!("{}'s {}", place.name, file.display());
        if let Err(problem) = clone_back(kept, &back, &what, clone::clone_file, Path::is_file) {
            remove_going_back_clones(&place);
            return Err(problem);
        }
    }
    if entry.tpm {
        let back = with_suffix(&place.tpm, GOING_BACK_SUFFIX);
        let what = format!("{}'s vTPM state", place.name);
        if let Err(problem) = clone_back(&from.join(TPM), &back, &what, clone::clone_folder, Path::is_dir) {
            remove_going_back_clones(&place);
            return Err(problem);
        }
    }
    // Unknown while the disk changes, which is the safe side, then the snapshot's.
    if let Some(machine) = &place.driver_of {
        driver_version::forget_reported(machine)?;
    }
    index.going_back = Some(snapshot);
    if let Err(problem) = write_index(&place.snapshots, &index) {
        remove_going_back_clones(&place);
        return Err(problem);
    }
    finish_going_back_in(&place)?;
    place.driver_of.iter().for_each(|machine| driver_version::carry_reported(&from, machine));
    Ok(())
}

/// Clones what a snapshot kept at `kept` to `back` with `clone`, or says the snapshot's files are
/// gone when `there` does not find it.
fn clone_back(
    kept: &Path,
    back: &Path,
    what: &str,
    clone: fn(&Path, &Path, &str) -> Result<(), String>,
    there: fn(&Path) -> bool,
) -> Result<(), String> {
    if !there(kept) {
        return Err("The snapshot's files are gone, so the machine stays as it is.".to_owned());
    }
    clone(kept, back, what)
}

/// Deletes the snapshot `snapshot` of machine `id`. Its clones are files of their own, so this is
/// safe while the machine runs, unlike the Linux host's, whose snapshots are inside the disk in use.
/// Out of the index first: a crash before its folder is gone leaves a leftover the next snapshot
/// clears, never a snapshot without its files.
pub fn delete(machines: &Path, id: &str, snapshot: u64) -> Result<(), String> {
    let place = Place::of(&store::find(machines, id)?)?;
    let _held = lock(&place.snapshots)?;
    let mut index = read_index(&place.snapshots)?;
    mac_host::remove(&mut index, snapshot).ok_or(GONE)?;
    write_index(&place.snapshots, &index)?;
    let folder = place.snapshot(snapshot);
    fs::remove_dir_all(&folder).map_err(|e| format!("Cannot remove {}: {e}", folder.display()))
}

/// Finishes a going back that a crash cut short, before machine `machine` starts: a start on its
/// disk from one time and its firmware settings from another could leave Windows unable to boot.
/// Nothing for a machine with no snapshots, as one with no firmware files never has any. Whoever is at
/// its snapshots is waited for only as long as `go_on` says: a start's request is held up meanwhile.
pub(crate) fn finish_going_back(machine: &Machine, go_on: GoOn) -> Result<(), Denied> {
    let Ok(place) = Place::of(machine) else { return Ok(()) };
    if !place.snapshots.is_dir() {
        return Ok(());
    }
    let file = lock_file(&place.snapshots)?;
    if !lock_in_time(&file, go_on).map_err(|e| format!("Cannot lock {}: {e}", place.snapshots.display()))? {
        let why = format!("A snapshot of {} is still being taken or put back.", place.name);
        return Err(Denied { busy: true, why });
    }
    Ok(finish_going_back_in(&place)?)
}

/// With the lock held: a going back the index marks has its clones renamed over the machine's files,
/// those not yet renamed, and the mark cleared; with no mark, clones a cut-short going back left are
/// removed, as the machine's files are still whole. A folder cannot be renamed over another, so the
/// machine's vTPM folder goes aside first (`.old`) and is removed once the snapshot's is in place.
fn finish_going_back_in(place: &Place) -> Result<(), String> {
    let mut index = read_index(&place.snapshots)?;
    if index.going_back.is_none() {
        remove_going_back_clones(place);
        return Ok(());
    }
    for file in place.files_put_back()? {
        let back = with_suffix(file, GOING_BACK_SUFFIX);
        if back.exists() {
            rename(&back, file)?;
        }
    }
    let (back, old) = (with_suffix(&place.tpm, GOING_BACK_SUFFIX), with_suffix(&place.tpm, OLD_SUFFIX));
    if back.is_dir() {
        // An `.old` here was set aside by a going back cut short; the mark says the snapshot's
        // state is the one wanted.
        let _ = fs::remove_dir_all(&old);
        if place.tpm.exists() {
            rename(&place.tpm, &old)?;
        }
        rename(&back, &place.tpm)?;
    }
    let _ = fs::remove_dir_all(&old);
    index.going_back = None;
    write_index(&place.snapshots, &index)
}

fn remove_going_back_clones(place: &Place) {
    for file in place.files_put_back().into_iter().flatten() {
        let _ = fs::remove_file(with_suffix(file, GOING_BACK_SUFFIX));
    }
    let _ = fs::remove_dir_all(with_suffix(&place.tpm, GOING_BACK_SUFFIX));
}

/// Refuses a machine that runs, by the agent's pid file for its QEMU (the store always says off), or
/// whose install hasn't finished: a disk being written can't be cloned whole, and one put back from
/// under a running guest would be wrecked.
pub(crate) fn refuse_unless_stopped(machines: &Path, machine: &Machine) -> Result<(), String> {
    refuse_running(machines, machine)?;
    refuse_installing(machine)
}

fn refuse_running(machines: &Path, machine: &Machine) -> Result<(), String> {
    let run_dir = store::run_folder(machines, &machine.id);
    if crate::vmm::live_pid(&run_dir).is_some() {
        return Err(format!("Shut {} down first.", machine.name));
    }
    Ok(())
}

/// Refuses a machine whose install hasn't finished: its disk is the installer's to write, and the
/// install's steps start and stop the machine themselves.
fn refuse_installing(machine: &Machine) -> Result<(), String> {
    let installer = machine.launch.as_ref().is_some_and(|launch| launch.installer.is_some());
    let install = install_state::load(Path::new(&machine.folder)).map(|info| info.state);
    if installer || matches!(install, Some(Phase::Running | Phase::Failed)) {
        return Err(format!("{} has not finished installing.", machine.name));
    }
    Ok(())
}

/// Holds the machine's snapshot lock until what is returned is dropped.
fn lock(snapshots: &Path) -> Result<File, String> {
    let file = lock_file(snapshots)?;
    // SAFETY: flock has no memory effects; the descriptor is open for the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let path = snapshots.join(LOCK);
        return Err(format!("Cannot lock {}: {}", path.display(), std::io::Error::last_os_error()));
    }
    Ok(file)
}

/// The file that is locked, made if it is not there yet.
fn lock_file(snapshots: &Path) -> Result<File, String> {
    fs::create_dir_all(snapshots).map_err(|e| format!("Cannot make {}: {e}", snapshots.display()))?;
    let path = snapshots.join(LOCK);
    File::options()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("Cannot open {}: {e}", path.display()))
}

/// The index, or an empty one when there is none yet.
fn read_index(snapshots: &Path) -> Result<Index, String> {
    match fs::read_to_string(snapshots.join(INDEX)) {
        Ok(text) => mac_host::read_index(&text).map_err(|e| format!("The snapshot index can't be read: {e}")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Index::default()),
        Err(error) => Err(format!("Cannot read the snapshot index: {error}")),
    }
}

/// Writes the index through a file beside it renamed over it, so a crash leaves the old or the new.
fn write_index(snapshots: &Path, index: &Index) -> Result<(), String> {
    write_json(&snapshots.join(INDEX), index).map_err(|e| format!("Cannot write the snapshot index: {e}"))
}

/// Removes what a crash left in the snapshots folder; with the lock held.
fn remove_leftovers(snapshots: &Path, index: &Index) {
    let Ok(entries) = fs::read_dir(snapshots) else { return };
    let names: Vec<String> =
        entries.flatten().map(|entry| entry.file_name().to_string_lossy().into()).collect();
    for name in mac_host::leftovers(index, names.iter().map(String::as_str)) {
        let _ = fs::remove_dir_all(snapshots.join(name));
    }
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to).map_err(|e| format!("Cannot move {} to {}: {e}", from.display(), to.display()))
}

#[cfg(test)]
mod tests;
