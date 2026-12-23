//! The Storage area's actions (the disk, extra disks, host drives, snapshots, copies, import): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/storage.rs`; the window's
//! side is `shared/ui/src/areas/storage.rs`. `linux/app/README.md` says how to add to it.
//!
//! What the GTK app does in a task (grow, snapshots, duplicate, export) is launched as it launches it;
//! what it does in process (an ISO, extra disks, drives, throwaway, import) runs on a job's thread, and
//! a change to the machine comes back as `Message::Saved`, as `App::change_machine`'s does.

mod backend;
mod copies;
mod read;
mod start_drive;

pub use backend::{files_text, name_of};
#[cfg(feature = "preview")]
pub use read::taken_text;
pub use read::{Read, is_off, keep_up};
pub use start_drive::NO_ACCESS;

use crate::app::{App, Message};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::disk_image::format::DiskFormat;
use guesthouse_app_core::extra_disks::{
    add_virtual_disk, attach_virtual_disk, grow_virtual_disk, mount_iso, remove_virtual_disk,
};
use guesthouse_app_core::host_drives::{
    OtherMachines, add_drive, host_drives, partitions_access_command, remove_drive, remove_partition,
    why_not_offered, why_partition_not_offered,
};
use guesthouse_app_core::library::eject;
use guesthouse_app_core::machine::{Drive, Machine, load};
use guesthouse_app_core::system_drive::use_image;
use guesthouse_app_core::tasks::launch;
use guesthouse_ui::areas::storage::{
    OfferedDriveVm, OfferedPartitionVm, StartDriveVm, StorageAction, StorageAsk, StorageField,
};
use guesthouse_ui::{FileFilter, PathKind};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// What the area keeps between messages, in `App::areas.storage`.
#[derive(Debug, Default)]
pub struct StorageState {
    /// Each machine's storage as last read, by its id.
    pub reads: HashMap<String, Read>,
    /// The machines whose storage is being read now.
    pub reading: BTreeSet<String>,
    /// Machines to read again whatever their key says, after a change only the disk shows.
    pub stale: BTreeSet<String>,
    /// The open question, and the machine it is about.
    pub asking: Option<(String, StorageAsk)>,
    /// The open explanation, by its id.
    pub explained: Option<String>,
}

/// Its jobs' answers, as `Message::Storage`.
pub enum StorageMsg {
    Read(String, Box<Read>),
    /// Something only the disk shows changed, as an extra disk grew: read it again. Or why not.
    Changed(String, Result<(), String>),
    /// This PC's drives, as Add Drive offers them to this machine.
    Offered(String, Result<Vec<OfferedDriveVm>, String>),
    /// This PC's drives, as Choose Drive offers them to this machine.
    StartOffered(String, Vec<StartDriveVm>),
    /// The machine starts from the drive it was given, and what to do before the first start; or why not.
    StartsFromDrive(String, Result<(Box<Machine>, StorageAsk), String>),
    /// The step that needs root for a drive to start from, or why there is none.
    StartAccess(String, Result<StorageAsk, String>),
    /// What a switch of the machine's backend takes, or why there can't be one.
    SwitchPlanned(String, Result<String, String>),
    /// What a copy costs, or why there can't be one.
    Planned(String, Result<String, String>),
    /// The export fits where it was asked to go, or why not.
    ExportPlanned(String, PathBuf, Result<(), String>),
    /// The imported machine, and what it says about what it couldn't bring.
    Imported(Result<(Box<Machine>, Vec<String>), String>),
}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {
    Iso(String),
    /// The folder a new virtual disk of this machine goes in.
    DiskFolder(String),
    AttachDisk(String),
    Export(String),
    Import,
}

const GROW_OFF_ONLY: &str = "It can only grow while the VM is off.";

pub fn act(app: &mut App, action: StorageAction) {
    let Some(entry) = app.current() else {
        if action == StorageAction::Import {
            copies::ask_import(app);
        }
        return;
    };
    let id = entry.machine.id.clone();
    let machine = entry.machine.clone();
    let off = is_off(&entry.status);
    let read = app.areas.storage.reads.get(&id);
    match action {
        StorageAction::Explain(id) => {
            let open = &mut app.areas.storage.explained;
            *open = if open.as_deref() == Some(id.as_str()) { None } else { Some(id) };
        }
        StorageAction::SetDiskController { .. } => {}
        StorageAction::AskGrowDisk => {
            let Some(Ok(size)) = read.and_then(|read| read.disk.clone()) else { return };
            if !off {
                app.problem(GROW_OFF_ONLY);
                return;
            }
            let smallest = size.trunc() as u32 + 1;
            ask(app, &id, StorageAsk::Grow { path: None, smallest, size: smallest.to_string() });
        }
        StorageAction::AskGrowExtra(path) => {
            let Some(Some(size)) = read.and_then(|read| read.extra.get(&path).copied()) else { return };
            let smallest = size.trunc() as u32 + 1;
            ask(app, &id, StorageAsk::Grow { path: Some(path), smallest, size: smallest.to_string() });
        }
        StorageAction::ChooseIso => {
            let filter = Some(FileFilter::new("Disc images", "iso"));
            let asker = crate::actions::PathFor::Storage(PathFor::Iso(id));
            app.choose_paths_as(open_file("Choose"), "Choose an ISO", filter, asker);
        }
        StorageAction::Eject => change(app, &id, "eject", eject),
        StorageAction::AddDisk => {
            let folder = if machine.disk_folder.is_empty() {
                machine.folder(&app.context).display().to_string()
            } else {
                machine.disk_folder.clone()
            };
            ask(app, &id, StorageAsk::AddDisk { size: "50".to_owned(), folder });
        }
        StorageAction::ChooseDiskFolder => {
            let kind = PathKind::Open { folders: true, multiple: false, accept: Some("Choose".to_owned()) };
            let asker = crate::actions::PathFor::Storage(PathFor::DiskFolder(id));
            app.choose_paths_as(kind, "Choose Folder for Virtual Disk", None, asker);
        }
        StorageAction::CreateDisk => create_disk(app, &id),
        StorageAction::AttachDisk => {
            app.areas.storage.asking = None;
            // A raw disk can end in anything.
            let filter = (!takes_raw(app, &id)).then(|| FileFilter::new("qcow2 disks", "qcow2"));
            let asker = crate::actions::PathFor::Storage(PathFor::AttachDisk(id));
            app.choose_paths_as(open_file("Attach"), "Attach Virtual Disk", filter, asker);
        }
        StorageAction::AskRemoveDisk(path) => ask(app, &id, StorageAsk::RemoveDisk { path }),
        StorageAction::RemoveDisk { delete } => {
            if let Some(StorageAsk::RemoveDisk { path }) = take_ask(app, &id) {
                change(app, &id, "remove disk", move |context, machine| {
                    remove_virtual_disk(context, machine, &path, delete)
                });
            }
        }
        StorageAction::AddDrive => {
            ask(app, &id, StorageAsk::AddDrive { offered: None });
            app.jobs.spawn(format!("list drives {id}"), move |context| {
                Message::Storage(StorageMsg::Offered(machine.id.clone(), Ok(offered(context, &machine))))
            });
        }
        StorageAction::PickDrive(drive) => {
            app.areas.storage.asking = None;
            change(app, &id, "add drive", move |context, machine| {
                add_drive(context, machine, Drive::new(drive))
            });
        }
        StorageAction::PickPartition { drive, partition } => {
            app.areas.storage.asking = None;
            change(app, &id, "add partition", move |context, machine| {
                add_drive(context, machine, Drive::partitions(drive, vec![partition]))
            });
        }
        StorageAction::RemoveDrive(drive) => {
            change(app, &id, "remove drive", move |context, machine| remove_drive(context, machine, &drive));
        }
        StorageAction::RemovePartition { drive, partition } => {
            change(app, &id, "remove partition", move |context, machine| {
                remove_partition(context, machine, &drive, &partition)
            });
        }
        StorageAction::GiveAccess(drive) => give_access(app, &machine, &drive),
        StorageAction::ChooseStartDrive => start_drive::offer(app, &machine),
        StorageAction::PickStartDrive(drive) => start_drive::pick(app, &id, drive),
        StorageAction::GiveStartDriveAccess(drive) => start_drive::give_access(app, &id, drive),
        StorageAction::UseDiskImage => {
            app.areas.storage.asking = None;
            change(app, &id, "use disk image", use_image);
        }
        StorageAction::AskSwitchBackend => backend::plan_switch(app, &machine),
        StorageAction::LeaveVirtio => backend::leave_virtio(app, &machine),
        StorageAction::AskPutOldDiskBack => backend::ask_put_back(app, &machine),
        StorageAction::AskForgetOldDisk => backend::ask_forget(app, &machine),
        StorageAction::TakeSnapshot => ask(app, &id, StorageAsk::TakeSnapshot { name: String::new() }),
        StorageAction::AskGoBack(tag) => {
            let Some((snapshot, when)) = find_snapshot(read, &tag) else { return };
            let body = format!(
                "Everything done on {} since {when} is lost: files, programs and changes to the guest. If the \
                 disk grew since then, it shrinks back. Other snapshots stay. This cannot be undone.",
                machine.name
            );
            ask(app, &id, StorageAsk::GoBack { tag, title: format!("Go Back to {}?", snapshot), body });
        }
        StorageAction::AskDeleteSnapshot(tag) => {
            let Some((snapshot, _)) = find_snapshot(read, &tag) else { return };
            let body = "You can no longer go back to it. The machine stays as it is now.".to_owned();
            ask(app, &id, StorageAsk::DeleteSnapshot { tag, title: format!("Delete {snapshot}?"), body });
        }
        StorageAction::ToggleAutoSnapshot => {
            let on = !machine.auto_snapshot_on();
            app.change_machine(&id, "auto snapshot", move |machine| machine.auto_snapshot = Some(on));
        }
        StorageAction::KeepStartSnapshots(kept) => {
            let kept = kept.min(guesthouse_app_core::auto_snapshot::MOST_KEPT);
            app.change_machine(&id, "start snapshots", move |machine| machine.start_snapshots = kept);
        }
        StorageAction::Duplicate => copies::plan_duplicate(app, &machine),
        StorageAction::ToggleCopyThrowaway | StorageAction::ToggleCopyDelete => {
            copies::toggle(app, &id, &action)
        }
        StorageAction::ToggleThrowaway => copies::toggle_throwaway(app, &machine),
        StorageAction::RefreshCleanState => {
            launch_with(
                app,
                &machine,
                guesthouse_app_core::actions::clean_state::REFRESH_CLEAN_TASK,
                Vec::new(),
            );
        }
        StorageAction::Export => copies::ask_export(app, &machine),
        StorageAction::Import => copies::ask_import(app),
        StorageAction::Confirm => confirm(app, &machine),
        StorageAction::Cancel => app.areas.storage.asking = None,
    }
}

/// Opens a question about machine `id`, in place of any other.
fn ask(app: &mut App, id: &str, question: StorageAsk) {
    app.areas.storage.asking = Some((id.to_owned(), question));
}

/// Takes the open question if it is about machine `id`.
fn take_ask(app: &mut App, id: &str) -> Option<StorageAsk> {
    match app.areas.storage.asking.take() {
        Some((about, question)) if about == id => Some(question),
        other => {
            app.areas.storage.asking = other;
            None
        }
    }
}

fn open_file(accept: &str) -> PathKind {
    PathKind::Open { folders: false, multiple: false, accept: Some(accept.to_owned()) }
}

fn find_snapshot(read: Option<&Read>, tag: &str) -> Option<(String, String)> {
    let (snapshot, when) = read?.snapshots.iter().find(|(snapshot, _)| snapshot.tag == tag)?;
    Some((snapshot.name.clone(), when.clone()))
}

/// The open question's yes.
fn confirm(app: &mut App, machine: &Machine) {
    let id = machine.id.clone();
    match app.areas.storage.asking.clone() {
        Some((about, StorageAsk::Grow { path, smallest, size })) if about == id => {
            let Some(gib) = size.trim().parse::<u32>().ok().filter(|gib| *gib >= smallest) else {
                app.problem(format!("The new size is a whole number of GiB, at least {smallest}."));
                return;
            };
            app.areas.storage.asking = None;
            match path {
                None => launch_with(app, machine, "grow", vec![gib.to_string()]),
                Some(path) => {
                    let machine = machine.clone();
                    app.jobs.spawn(format!("grow disk {id}"), move |context| {
                        let grown =
                            grow_virtual_disk(context, &machine, &path, gib).map_err(|failure| failure.0);
                        Message::Storage(StorageMsg::Changed(machine.id.clone(), grown))
                    });
                }
            }
        }
        Some((about, StorageAsk::AddDisk { .. })) if about == id => create_disk(app, &id),
        Some((about, StorageAsk::TakeSnapshot { name })) if about == id => {
            if name.trim().is_empty() {
                return;
            }
            app.areas.storage.asking = None;
            launch_with(app, machine, "take_snapshot", vec![name]);
        }
        Some((about, StorageAsk::GoBack { tag, .. })) if about == id => {
            app.areas.storage.asking = None;
            launch_with(app, machine, "go_back", vec![tag]);
        }
        Some((about, StorageAsk::DeleteSnapshot { tag, .. })) if about == id => {
            app.areas.storage.asking = None;
            launch_with(app, machine, "delete_snapshot", vec![tag]);
        }
        Some((about, StorageAsk::Duplicate { .. })) if about == id => copies::duplicate(app, machine),
        Some((about, question)) if about == id => backend::confirm(app, machine, question),
        _ => {}
    }
}

fn create_disk(app: &mut App, id: &str) {
    let Some(StorageAsk::AddDisk { size, folder }) = take_ask(app, id) else { return };
    let Some(gib) = size.trim().parse::<u32>().ok().filter(|gib| *gib >= 1) else {
        app.problem("The size is a whole number of GiB.");
        ask(app, id, StorageAsk::AddDisk { size, folder });
        return;
    };
    change(app, id, "add disk", move |context, machine| {
        add_virtual_disk(context, machine, gib, Some(Path::new(&folder))).map(|_| ())
    });
}

/// What Add Drive offers: every drive of this PC, with why one can't be given.
fn offered(context: &Context, machine: &Machine) -> Vec<OfferedDriveVm> {
    let others = OtherMachines::read(context, machine);
    host_drives(context)
        .iter()
        .map(|drive| {
            let reason = why_not_offered(drive, machine, &others);
            let mut lines = vec![drive.id.clone()];
            if drive.removable {
                lines.push("Removable".to_owned());
            }
            lines.extend(reason.clone());
            let partitions = drive
                .partitions
                .iter()
                .map(|part| {
                    let reason = why_partition_not_offered(drive, part, machine, &others);
                    let mut lines = vec![part.kernel_name.clone()];
                    lines.extend(reason.clone());
                    OfferedPartitionVm {
                        uuid: part.uuid.clone(),
                        title: part.title(),
                        subtitle: lines.join("\n"),
                        can_pick: reason.is_none(),
                    }
                })
                .collect();
            OfferedDriveVm {
                id: drive.id.clone(),
                title: drive.title(),
                subtitle: lines.join("\n"),
                can_pick: reason.is_none(),
                partitions,
            }
        })
        .collect()
}

fn give_access(app: &mut App, machine: &Machine, drive: &str) {
    let id = &machine.id;
    let Some(host) =
        app.areas.storage.reads.get(id).and_then(|read| read.listed.iter().find(|host| host.id == drive))
    else {
        return;
    };
    let given = machine.drives.iter().find(|given| given.id == drive && !given.partitions.is_empty());
    let (what, command) = match given {
        Some(given) => {
            (format!("the chosen partitions of {}", host.title()), partitions_access_command(given))
        }
        None => (host.title(), host.access_command()),
    };
    match command {
        Ok(command) => {
            let body = format!(
                "This user cannot open {what}. Run this once in a terminal, then start the machine again. It \
                 gives them to your user alone, until the rule is taken out, which uninstall.sh offers. After \
                 this, every program of yours can read and write them, not only the VM."
            );
            ask(app, id, StorageAsk::DriveAccess { body, command });
        }
        Err(failure) => app.problem(failure.0),
    }
}

/// Changes machine `id` with an `app-core` call that saves it, on a job's thread; the machine comes
/// back as `Message::Saved`, and what refused it as a problem.
fn change(
    app: &mut App,
    id: &str,
    what: &str,
    change: impl FnOnce(&Context, &mut Machine) -> guesthouse_app_core::Result<()> + Send + 'static,
) {
    app.writes += 1;
    let id = id.to_owned();
    app.jobs.spawn(format!("{what} {id}"), move |context| {
        let saved =
            load(context, &id).and_then(|mut machine| change(context, &mut machine).map(|()| machine));
        Message::Saved(id, saved.map(Box::new).map_err(|failure| failure.0))
    });
}

/// Starts the task `action` on `machine` with `words`, as the GTK app's `window.launch` does. Its
/// steps show on the machine, and the next look sees it. Its job waits for it to end, and the machine
/// is read again then, as GTK reads its page again when a task ends: a task as short as a snapshot of
/// a small disk can start and end between two looks, which would never see it busy.
fn launch_with(app: &mut App, machine: &Machine, action: &str, words: Vec<String>) {
    let (machine, action) = (machine.clone(), action.to_owned());
    app.jobs.spawn(format!("{action} {}", machine.id), move |context| {
        match launch(context, &action, &machine, &words, None) {
            Ok(mut child) => {
                let _ = child.wait();
                Message::Storage(StorageMsg::Changed(machine.id, Ok(())))
            }
            Err(failure) => Message::Done(Err(failure.0)),
        }
    });
    if !app.watch.reading {
        app.look();
    }
}

pub fn typed(app: &mut App, field: StorageField, value: String) {
    let Some((_, question)) = app.areas.storage.asking.as_mut() else { return };
    match (question, field) {
        (StorageAsk::Grow { size, .. }, StorageField::GrowSize)
        | (StorageAsk::AddDisk { size, .. }, StorageField::DiskSize) => *size = value,
        (StorageAsk::TakeSnapshot { name }, StorageField::SnapshotName) => *name = value,
        (StorageAsk::Duplicate { name, .. }, StorageField::CopyName) => *name = value,
        _ => {}
    }
}

pub fn chosen(app: &mut App, what: PathFor, paths: Vec<PathBuf>) {
    let Some(path) = paths.into_iter().next() else { return };
    let text = path.to_string_lossy().into_owned();
    match what {
        PathFor::Iso(id) => {
            if !has_extension(&path, "iso") {
                app.problem(format!("{text} is not an ISO. Choose a disc image, a file that ends in .iso."));
                return;
            }
            change(app, &id, "mount iso", move |context, machine| mount_iso(context, machine, &text));
        }
        PathFor::DiskFolder(id) => {
            if let Some((about, StorageAsk::AddDisk { folder, .. })) = app.areas.storage.asking.as_mut()
                && *about == id
            {
                *folder = text;
            }
        }
        PathFor::AttachDisk(id) => {
            if !takes_raw(app, &id) && !has_extension(&path, "qcow2") {
                app.problem(format!("{text} is not a qcow2 disk. Choose a file that ends in .qcow2."));
                return;
            }
            change(app, &id, "attach disk", move |context, machine| {
                attach_virtual_disk(context, machine, &text).map(|_| ())
            });
        }
        PathFor::Export(id) => copies::export_to(app, &id, path),
        PathFor::Import => copies::import(app, path),
    }
}

/// Whether the machine's extra disks are raw ones, as on the native backend.
fn takes_raw(app: &App, id: &str) -> bool {
    app.entry(id).is_some_and(|entry| DiskFormat::on(entry.machine.vmm_backend) == DiskFormat::Raw)
}

/// Whether the file's name ends in `.extension`, in any case.
pub fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

pub fn took(app: &mut App, msg: StorageMsg) {
    match msg {
        StorageMsg::Read(id, read) => {
            let state = &mut app.areas.storage;
            state.reading.remove(&id);
            let mut read = *read;
            // While it runs, the clean state row stays as it was, as the GTK app keeps it.
            if !read.key.off && read.key.throwaway {
                read.clean_behind = state.reads.get(&id).is_some_and(|before| before.clean_behind);
            }
            state.reads.insert(id, read);
        }
        StorageMsg::Changed(id, done) => {
            app.areas.storage.stale.insert(id);
            if let Err(problem) = done {
                app.problem(problem);
            }
        }
        StorageMsg::Offered(id, offered) => match offered {
            Ok(list) => {
                if let Some((about, StorageAsk::AddDrive { offered })) = app.areas.storage.asking.as_mut()
                    && *about == id
                {
                    *offered = Some(list);
                }
            }
            Err(problem) => app.problem(problem),
        },
        StorageMsg::StartOffered(id, list) => start_drive::offered(app, &id, list),
        StorageMsg::StartsFromDrive(id, set) => start_drive::set(app, &id, set),
        StorageMsg::StartAccess(id, step) => start_drive::step(app, &id, step),
        StorageMsg::SwitchPlanned(id, planned) => backend::planned(app, &id, planned),
        StorageMsg::Planned(id, planned) => copies::planned(app, &id, planned),
        StorageMsg::ExportPlanned(id, path, planned) => copies::export_planned(app, &id, path, planned),
        StorageMsg::Imported(made) => copies::imported(app, made),
    }
    keep_up(app);
}
