//! What the Storage area reads off the disk and the PC, on a job's thread: the disk's size, the extra
//! disks' sizes, the snapshots, whether the disk can hold one, this PC's drives with what keeps a
//! machine's from being used, and whether a throwaway's clean state is behind. The GTK modules read
//! the same when their page is built and again when a task starts or ends; here, the shown machine's
//! is read when it is on Overview or Storage and something it depends on changed (`keep_up`).

use super::StorageMsg;
use crate::app::{App, Entry, Message};
use guesthouse_app_core::auto_snapshot::disk_can_hold;
use guesthouse_app_core::backend_offer::{Offer, offer};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::disk_image::disk_size_gib;
use guesthouse_app_core::disk_image::format::DiskFormat;
use guesthouse_app_core::guest_driver_store::clean_state_behind;
use guesthouse_app_core::host_drives::system_drive::{Standing, standing};
use guesthouse_app_core::host_drives::{HostDrive, OtherMachines, can_open, drive_note, host_drives};
use guesthouse_app_core::machine::{Kind, Machine, SystemDrive};
use guesthouse_app_core::snapshots::{Snapshot, list_snapshots};
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_ui::TabId;
use guesthouse_ui::areas::placement::{CardId, shows_any};
use std::collections::{BTreeMap, BTreeSet};

/// What a read depends on: when any of it changes, the machine is read again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Key {
    pub busy: bool,
    pub off: bool,
    pub disk: String,
    pub extra: Vec<String>,
    pub drives: Vec<String>,
    pub throwaway: bool,
    pub system_drive: Option<SystemDrive>,
    pub backend: VmmBackend,
    /// Whether its disk and its network card are virtio's, which starts change by themselves.
    pub virtio: [bool; 2],
}

impl Key {
    pub fn of(entry: &Entry) -> Self {
        let machine = &entry.machine;
        Self {
            busy: entry.status.busy,
            off: is_off(&entry.status),
            disk: size_file(machine).to_owned(),
            extra: machine.extra_disks.iter().map(|disk| disk.path.clone()).collect(),
            drives: machine.drives.iter().map(|drive| drive.title()).collect(),
            throwaway: machine.throwaway,
            system_drive: machine.system_drive.clone(),
            backend: machine.vmm_backend,
            virtio: [machine.virtio_disk, machine.virtio_net],
        }
    }
}

/// One machine's storage as last read.
#[derive(Debug, Clone, Default)]
pub struct Read {
    pub key: Key,
    /// The disk's size in GiB, or why it couldn't be read.
    pub disk: Option<Result<f64, String>>,
    /// Each extra disk's size, by its path; none where it is missing.
    pub extra: BTreeMap<String, Option<f64>>,
    /// Oldest first, each with when it was taken in words.
    pub snapshots: Vec<(Snapshot, String)>,
    pub can_hold: bool,
    /// This PC's drives.
    pub listed: Vec<HostDrive>,
    /// Why a drive of this machine can't be used now, by its id.
    pub notes: BTreeMap<String, String>,
    /// The drives of this machine this user can't open.
    pub closed: BTreeSet<String>,
    /// How the drive it starts from stands, for a machine that starts from one.
    pub system_drive: Option<Standing>,
    pub clean_behind: bool,
    /// Whether it can go to the other backend, and what it keeps from before it last did; none for a machine
    /// that has no other.
    pub backend: Option<Offer>,
}

/// Whether the VM is off, with nothing going on: the GTK settings' `is_off`.
pub fn is_off(status: &Status) -> bool {
    status.state == State::Off && !status.busy
}

/// The file whose size the Disk row shows: an Android machine's is its data disk, where its apps go.
fn size_file(machine: &Machine) -> &str {
    if machine.android() { &machine.android_data } else { &machine.disk }
}

/// Reads the shown machine's storage if it is on a tab that shows it and what was read is out of
/// date. Called after each look at the machines and after the area's own answers.
pub fn keep_up(app: &mut App) {
    // A machine All Settings made is no longer a draft once it has started.
    let started: Vec<String> = app
        .areas
        .new_machine
        .unstarted
        .iter()
        .filter(|id| app.entry(id).is_none_or(|entry| !is_off(&entry.status)))
        .cloned()
        .collect();
    started.iter().for_each(|id| {
        app.areas.new_machine.unstarted.remove(id);
    });
    // Overview says the disk's size and has the snapshots, beside the machine's screen.
    let cards = [CardId::Disk, CardId::Copies, CardId::VirtualDisks, CardId::HostDrives, CardId::Backend];
    if app.tab != TabId::Overview && !shows_any(app.tab, &cards) {
        return;
    }
    let Some(entry) = app.current() else { return };
    let (id, key) = (entry.machine.id.clone(), Key::of(entry));
    let (machine, status) = (entry.machine.clone(), entry.status.clone());
    let state = &mut app.areas.storage;
    let fresh = state.reads.get(&id).is_some_and(|read| read.key == key) && !state.stale.contains(&id);
    if fresh || state.reading.contains(&id) {
        return;
    }
    state.stale.remove(&id);
    state.reading.insert(id.clone());
    app.jobs.spawn(format!("read storage {id}"), move |context| {
        Message::Storage(StorageMsg::Read(id, Box::new(read(context, &machine, &status, key))))
    });
}

pub fn read(context: &Context, machine: &Machine, status: &Status, key: Key) -> Read {
    let size_of = |path: &str| disk_size_gib(path, DiskFormat::of(machine, path));
    let disk = Some(size_of(size_file(machine)).map_err(|failure| failure.0));
    let extra =
        machine.extra_disks.iter().map(|disk| (disk.path.clone(), size_of(&disk.path).ok())).collect();
    let snapshots = list_snapshots(context, machine)
        .into_iter()
        .map(|snapshot| {
            let when = taken_text(snapshot.taken);
            (snapshot, when)
        })
        .collect();
    // Ubuntu's machine has no controller for drives, and Android has no driver for one.
    let has_drives = machine.kind != Kind::Linux && !machine.android();
    let listed = if has_drives { host_drives(context) } else { Vec::new() };
    let mut notes = BTreeMap::new();
    let mut closed = BTreeSet::new();
    if has_drives && !machine.drives.is_empty() {
        let others = OtherMachines::read(context, machine);
        for drive in &machine.drives {
            if let Some(note) = drive_note(context, drive, &listed, &others) {
                notes.insert(drive.id.clone(), note);
            }
            if !can_open(context, drive) && context.drive_ids.join(&drive.id).exists() {
                closed.insert(drive.id.clone());
            }
        }
    }
    Read {
        key,
        disk,
        extra,
        snapshots,
        can_hold: disk_can_hold(machine),
        listed,
        notes,
        closed,
        system_drive: standing(context, machine),
        // Only read while it is off, as a start or a refresh changes it.
        clean_behind: is_off(status) && clean_state_behind(context, machine),
        backend: offer(context, machine),
    }
}

/// When a snapshot was taken, as GTK's settings say it: "7 December 2026, 16:08", in this PC's zone.
pub fn taken_text(taken: i64) -> String {
    jiff::Timestamp::from_second(taken).map_or_else(
        |_| String::new(),
        |time| time.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%-d %B %Y, %H:%M").to_string(),
    )
}
