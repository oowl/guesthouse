//! Taking a machine from QEMU to the native backend, or back. Each takes disks the other can't read, so
//! they are written again in the other format, beside the ones there are, and so are firmware settings the
//! native backend can't read. The machine's settings name the new ones only once all of them are whole.
//! The old ones are kept as [`crate::old_disk`] says, which is also the way back from a switch that didn't
//! work out.
//!
//! It is refused where something would be lost or Windows might not find its disk. A disk is not written
//! again with its snapshots, so there can be none, whoever made them. A Windows whose disk was moved to
//! another controller and has not started there yet does that first, so a start that fails has one reason.
//!
//! A Windows that starts from a virtio disk is refused too. Its driver is only set up to load at boot for
//! the device it has met, and QEMU's virtio disk and the native backend's have different PCI IDs. NVMe's
//! and SATA's drivers go by the kind of device, but Windows keeps those of a controller it hasn't seen for
//! a while from loading. So the disk leaves virtio on the backend it is on, where Windows can be readied
//! for it and shows that it starts: `virtio-disk off` has the next start do that.

use crate::actions::{Task, backend_changes, nvme_state_files, virtio_disk_state_files, virtio_scratch_disk};
use crate::context::Context;
use crate::cut;
use crate::disk_image::backing::check_before_use;
use crate::disk_image::convert::{convert, needed_bytes};
use crate::disk_image::disk_info;
use crate::disk_image::format::{DiskFormat, RAW_DISK_FILE};
use crate::disk_image::header::looks_like_qcow2;
use crate::disk_image::hold::{HeldDisk, hold};
use crate::disk_image::whole::{check_room, file_of, folder_of, put_in_new_place};
use crate::duplicate::{DISK_IN_USE, disk_in_use, snapshot_disks};
use crate::failure::{Failure, Result};
use crate::firmware::{settings_as_raw, settings_format};
use crate::host::GIB;
use crate::log::write_log;
use crate::machine::{Kind, Machine, load};
use crate::made_for_native::is_made_for_native;
use crate::native_limits::{check_native, disk_ending};
use crate::native_vmm::{card_problem, share::share_problem};
use crate::old_disk::{self, NONE_KEPT, OldDisk, Setup, sync_machine_files};
use crate::own_files::{self, KnownFile, Unfinished};
use crate::tasks::{State, status};
use crate::vmm_backend::VmmBackend;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// What the app and `guesthouse-vm` ask the task program for: a switch to the backend named after it, going
/// back to the disks from before one, and forgetting those.
pub const SWITCH_TASK: &str = "switch_backend";
pub const PUT_BACK_TASK: &str = "put_old_disk_back";
pub const FORGET_TASK: &str = "forget_old_disk";
/// What a disk's name ends in while a switch writes it.
const PART_SUFFIX: &str = ".part";
const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
const FIRST_START_DUE: &str = "Windows' disk was moved to another controller, and it has not started from \
                               there yet. Start the machine once where it is, and switch it then.";

/// One disk to write again.
pub(crate) struct Rewrite {
    from: PathBuf,
    format: DiskFormat,
    to: PathBuf,
}

pub(crate) fn check_off(context: &Context, machine: &Machine) -> Result<()> {
    if status(context, machine).state != State::Off {
        return Err(Failure::new(SHUT_DOWN_FIRST));
    }
    if machine.installing {
        return Err(Failure::new(if is_made_for_native(context, machine) {
            "It goes to the native backend by itself once it is installed."
        } else {
            "It has not finished installing. Switch it once it has."
        }));
    }
    Ok(())
}

/// How many snapshots the machine's disks have: those of a raw one, and all that a qcow2 has inside, whoever
/// made them. An unreadable disk is no disk without any.
fn snapshots_of(context: &Context, machine: &Machine) -> Result<usize> {
    let mut found = snapshot_disks(context, machine).len();
    for disk in Setup::of(machine).disks() {
        if DiskFormat::of(machine, disk) == DiskFormat::Qcow2 {
            let info = disk_info(disk, DiskFormat::Qcow2)?;
            found += info["snapshots"].as_array().map_or(0, Vec::len);
        }
    }
    Ok(found)
}

pub(crate) fn check_no_snapshots(context: &Context, machine: &Machine) -> Result<()> {
    match snapshots_of(context, machine)? {
        0 => Ok(()),
        count => Err(Failure(format!(
            "Its disk has {count} snapshot{}, which would be lost. Delete {} first, or switch a copy of the \
             machine.",
            if count == 1 { "" } else { "s" },
            if count == 1 { "it" } else { "them" }
        ))),
    }
}

/// Snapshots of a raw disk the machine had before would be the new one's, as they are found by their place.
pub(crate) fn check_no_raw_snapshots(context: &Context, machine: &Machine) -> Result<()> {
    let disk = RAW_DISK_FILE.to_owned();
    let raw = Machine { vmm_backend: VmmBackend::Native, disk, ..machine.clone() };
    match &snapshot_disks(context, &raw)[..] {
        [] => Ok(()),
        found => Err(Failure(format!(
            "These are snapshots of a disk the machine had on the native backend before: {}. Move them away, or \
             delete them, first.",
            found.join(", ")
        ))),
    }
}

/// Whether Windows has a first start on another disk controller ahead of it, or is being readied for one.
pub(crate) fn first_start_is_due(context: &Context, machine: &Machine) -> bool {
    let [nvme, _] = nvme_state_files(context, machine);
    let [virtio, _] = virtio_disk_state_files(context, machine);
    nvme.exists() || virtio.exists() || virtio_scratch_disk(context, machine).is_some()
}

/// The file `disk` becomes, beside it and with its name but for the ending, or the next one free.
fn new_name(disk: &Path, ending: &str, taken: &[Rewrite]) -> PathBuf {
    let stem = disk.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let names = std::iter::once(format!("{stem}{ending}"))
        .chain((2u32..).map(|number| format!("{stem}-{number}{ending}")));
    let free =
        |path: &PathBuf| fs::symlink_metadata(path).is_err() && !taken.iter().any(|other| other.to == *path);
    names.map(|name| disk.with_file_name(name)).find(free).unwrap_or_default()
}

/// Every disk the other backend can't read, with where it goes: beside the file it is, through any link.
pub(crate) fn rewrites(machine: &Machine, next: &Machine) -> Result<Vec<Rewrite>> {
    let mut found: Vec<Rewrite> = Vec::new();
    for disk in Setup::of(machine).disks() {
        let format = DiskFormat::of(machine, disk);
        if format == DiskFormat::on(next.vmm_backend) {
            continue;
        }
        let from = file_of(Path::new(disk))
            .map_err(|error| Failure(format!("Its disk {disk} can't be found: {error}")))?;
        let to = new_name(&from, disk_ending(next), &found);
        found.push(Rewrite { from, format, to });
    }
    Ok(found)
}

/// Refuses unless every drive has room for all that goes on it. Returns how much that is.
pub(crate) fn check_all_room(rewrites: &[Rewrite]) -> Result<u64> {
    let mut drives: Vec<(u64, &Path, u64)> = Vec::new();
    for rewrite in rewrites {
        let (folder, bytes) = (folder_of(&rewrite.to), needed_bytes(&rewrite.from, rewrite.format)?);
        let drive = fs::metadata(folder)?.dev();
        match drives.iter_mut().find(|(other, ..)| *other == drive) {
            Some((.., needed)) => *needed += bytes,
            None => drives.push((drive, folder, bytes)),
        }
    }
    for (_, folder, bytes) in &drives {
        check_room(folder, *bytes, "The switch")?;
    }
    Ok(drives.iter().map(|(.., bytes)| bytes).sum())
}

/// The disks to write again, where no VM can have them meanwhile. qemu-img keeps VMs off a qcow2 itself.
fn hold_for_rewrite(rewrites: &[Rewrite]) -> Result<Vec<HeldDisk>> {
    let mut held = Vec::new();
    for rewrite in rewrites {
        let disk = &rewrite.from;
        if rewrite.format == DiskFormat::Raw {
            held.push(hold(disk).map_err(|why| why.failure(disk, DISK_IN_USE))?);
        } else if let Some(refused) = disk_in_use(&disk.to_string_lossy(), rewrite.format, DISK_IN_USE) {
            return Err(refused);
        }
    }
    Ok(held)
}

/// The machine as it is on the other backend, but for its disks.
pub(crate) fn wanted(machine: &Machine, to: VmmBackend) -> Result<Machine> {
    if to == VmmBackend::Auto {
        return Err(Failure::new("A machine runs on native or qemu."));
    }
    Ok(Machine { vmm_backend: to, ..machine.clone() })
}

/// Whether the native backend can run the machine here with a network. Gives what it goes without there.
pub(crate) fn check_to_native(context: &Context, machine: &Machine) -> Result<Option<String>> {
    check_native(context, machine)?;
    if let Some(problem) = card_problem(machine) {
        return Err(Failure(problem));
    }
    // Windows starts without the folder, and any other guest would not start.
    match share_problem(context, machine) {
        Some(problem) if machine.kind != Kind::Windows => Err(Failure(problem)),
        without => Ok(without),
    }
}

/// Has the machine run on `to` from its next start.
pub fn switch(task: &mut Task, to: VmmBackend) -> Result<()> {
    check_off(task.context, &task.machine)?;
    switch_when_off(task, to)
}

/// [`switch`] for a task that has shut the machine down itself, and is what [`check_off`] would find busy.
pub(crate) fn switch_when_off(task: &mut Task, to: VmmBackend) -> Result<()> {
    let (context, machine) = (task.context, task.machine.clone());
    let mut next = wanted(&machine, to)?;
    if to == VmmBackend::Native
        && let Some(without) = check_to_native(context, &machine)?
    {
        task.error = without;
    }
    if let Some(note) = old_disk::undo_cut_short(context, &machine)? {
        task.error = format!("{note} {}", task.error).trim().to_owned();
    }
    // Before the disk is held here.
    own_files::remove_unfinished(context, &machine)?;
    let rewrites = rewrites(&machine, &next)?;
    if rewrites.is_empty() && machine.vmm_backend == to {
        return Err(Failure(format!("{} runs on the {} backend already.", machine.name, to.as_str())));
    }
    if let Some(old) = old_disk::old_disk(context, &machine) {
        return Err(Failure(format!(
            "{} is still kept from before the last switch. Go back to it, or have the machine forget it, first: \
             guesthouse-vm old-disk {}.",
            old.kept.disk, machine.id
        )));
    }
    if let Some(folder) = old_disk::of_another_disk(context, &machine) {
        return Err(Failure(format!(
            "{} is of a disk this machine no longer has. Move it away first.",
            folder.display()
        )));
    }
    // Some are what that backend takes already. Then the machine and what is kept of it would share those.
    if !rewrites.is_empty() && rewrites.len() < Setup::of(&machine).disks().count() {
        return Err(Failure(format!(
            "Some of its disks are qcow2 and some are raw, so its settings were changed by hand. Detach its \
             extra disks first: guesthouse-vm disk {} remove PATH. Attach those the {} backend takes again \
             after the switch.",
            machine.id,
            to.as_str()
        )));
    }
    if first_start_is_due(context, &machine) {
        return Err(Failure::new(FIRST_START_DUE));
    }
    if machine.kind == Kind::Windows && machine.virtio_disk && !rewrites.is_empty() {
        return Err(Failure(format!(
            "Windows starts from a virtio disk here, and the other backend's is a device it doesn't know and \
             would not start from. Move the disk to NVMe first: guesthouse-vm set {} virtio-disk off, then \
             start the machine once, shut it down, and switch it.",
            machine.id
        )));
    }
    if let Some(device) = rewrites.iter().find(|rewrite| !rewrite.from.is_file()) {
        let disk = device.from.display();
        return Err(Failure(format!(
            "{disk} is no file, so it can't be written again for the other backend."
        )));
    }
    // Before qemu-img opens them for anything else.
    for (at, disk) in Setup::of(&machine).disks().enumerate() {
        if DiskFormat::of(&machine, disk) == DiskFormat::Qcow2 {
            let backing = if at == 0 { &machine.backing_files[..] } else { &[] };
            check_before_use(disk, backing, "The machine was not switched")?;
        }
    }
    check_no_snapshots(context, &machine)?;
    if to == VmmBackend::Native {
        check_no_raw_snapshots(context, &machine)?;
    }
    let _held = hold_for_rewrite(&rewrites)?;
    if rewrites.is_empty() {
        // Its disks are what this backend takes, as with a machine whose settings were changed by hand.
        if to == VmmBackend::Native && !machine.vars.is_empty() {
            settings_to_raw(context, &machine)?;
        }
        next.save_disks(context)?;
        task.machine = next;
        return Ok(());
    }
    let bytes = check_all_room(&rewrites)?;
    let mut setup = Setup { backend: to, backing_files: Vec::new(), ..Setup::of(&machine) };
    let mut left = rewrites.iter();
    let mut to_next = |disk: &mut String| {
        if let Some(rewrite) = left.next() {
            *disk = rewrite.to.to_string_lossy().into_owned();
        }
    };
    to_next(&mut setup.disk);
    // Whose an extra one is stays as it was.
    setup.extra_disks.iter_mut().for_each(|disk| to_next(&mut disk.path));
    setup.give_to(&mut next);
    next.check_to_save(context)?;
    let mut made = Vec::new();
    let done = write_all(task, &rewrites, bytes, setup, &mut made).and_then(|()| {
        // The one step that switches it. Anything before this left the machine as it was.
        next.save_disks(context)
    });
    // The settings on the drive say whether it was switched, whatever failed after. If they can't be read,
    // nobody knows, and the new disks stay.
    let as_it_was = || load(context, &machine.id).is_ok_and(|saved| saved.disk == machine.disk);
    if done.is_err() && as_it_was() {
        for (part, rewrite) in made.iter().zip(&rewrites) {
            part.give_up();
            KnownFile { path: rewrite.to.clone(), id: part.file.id.clone() }.remove();
        }
        let _ = old_disk::undo_cut_short(context, &machine);
    }
    done?;
    task.machine = next;
    Ok(write_log(context, &format!("{} runs on the {} backend now", machine.id, to.as_str()))?)
}

/// Writes the disks and the firmware settings, and the folder that keeps what there was. `made` gets the file
/// each disk is written to, in the order of `rewrites`.
fn write_all(
    task: &Task,
    rewrites: &[Rewrite],
    bytes: u64,
    setup: Setup,
    made: &mut Vec<Unfinished>,
) -> Result<()> {
    let (context, machine) = (task.context, &task.machine);
    let to = setup.backend;
    for rewrite in rewrites {
        made.push(own_files::begin(context, machine, &rewrite.to, PART_SUFFIX)?);
    }
    old_disk::keep(context, machine, setup)?;
    let format = DiskFormat::on(to).word();
    task.step(&format!("Writing the disk again as {format}, {:.1} GiB", bytes as f64 / GIB as f64));
    for (rewrite, part) in rewrites.iter().zip(&*made) {
        cut::point();
        convert(&rewrite.from, rewrite.format, &part.file.path)?;
    }
    cut::point();
    for (rewrite, part) in rewrites.iter().zip(&*made) {
        put_in_new_place(&part.file.path, &rewrite.to)?;
        part.end();
        cut::point();
    }
    if to == VmmBackend::Native && !machine.vars.is_empty() {
        settings_to_raw(context, machine)?;
        cut::point();
    }
    old_disk::put_in_force(context, machine)?;
    cut::point();
    backend_changes(context, machine, to)?;
    cut::point();
    sync_machine_files(context, machine)
}

/// Writes the firmware settings again as raw, which QEMU reads too: a switch cut short right after this
/// leaves a machine that starts there as before.
fn settings_to_raw(context: &Context, machine: &Machine) -> Result<()> {
    let firmware = &context.paths.firmware;
    let code = if machine.tpm { &firmware.code_secure } else { &firmware.code };
    let vars = fs::canonicalize(&machine.vars)?;
    // QEMU's guest can't change the start of a qcow2, so one without it is raw already.
    if settings_format(code, &vars) != DiskFormat::Qcow2.word() || !looks_like_qcow2(&vars) {
        return Ok(());
    }
    own_files::replace(context, machine, &vars, |new| settings_as_raw(&vars, new))
}

/// Back to `to`, the machine's disk from before the last switch, and what goes with it. The ones the machine has
/// now are kept in their place. One that was cut short is finished by the time this looks, and is not to be
/// undone by asking for it again.
pub fn put_back(task: &mut Task, to: &str) -> Result<()> {
    let (context, machine) = (task.context, task.machine.clone());
    if machine.disk == to {
        return Ok(());
    }
    let old = old_disk::old_disk(context, &machine).filter(|old| old.kept.disk == to);
    let old = old.ok_or_else(|| Failure::new(NONE_KEPT))?;
    check_off(context, &machine)?;
    go_back(task, &old)
}

/// [`put_back`] to `old`, for a machine that is off.
pub(crate) fn go_back(task: &mut Task, old: &OldDisk) -> Result<()> {
    let (context, machine, to) = (task.context, task.machine.clone(), &old.kept.disk);
    if old.kept.backend == VmmBackend::Native {
        check_native(context, &machine)?;
    }
    task.step(&format!("Going back to {to}"));
    let left = old.left_by_going_back(&machine);
    let said = old_disk::put_back(context, &mut task.machine)?;
    let without = (!left.is_empty())
        .then(|| format!("No longer attached, as the other backend can't read it: {}.", left.join(", ")));
    task.error = without.into_iter().chain(said).collect::<Vec<_>>().join(" ");
    Ok(write_log(context, &format!("{} is back on {to}", machine.id))?)
}

/// Has the machine forget its disks from before the last switch, which stay where they are. `asked` are the
/// disk it has and the one it kept as they were when the user was shown them, as either can be another by now.
pub fn forget_old(task: &mut Task, asked: &[String]) -> Result<()> {
    let old = old_disk::old_disk(task.context, &task.machine).ok_or_else(|| Failure::new(NONE_KEPT))?;
    if asked != [task.machine.disk.clone(), old.kept.disk] {
        return Err(Failure::new("What the machine keeps has changed since. Look at it again."));
    }
    task.error = old_disk::forget(task.context, &task.machine)?.unwrap_or_default();
    Ok(())
}

#[cfg(test)]
#[path = "backend_switch_tests.rs"]
mod tests;
