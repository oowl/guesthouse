//! Why a drive of this PC, or a partition of one, can't go to a machine now: the host uses it, another
//! machine that runs has it, it's gone, it is no disk, or this user can't open it. This only looks, and
//! every answer is a sentence for a person.

use super::system_drive::started_by;
use super::{
    HostDrive, HostPartition, can_open, cannot_open, host_drives, is_a_partition, is_partition, missing,
    node, not_a_drive,
};
use crate::context::Context;
use crate::machine::{self, Drive, Machine};
use crate::processes::running_machine;

/// The other machines that have a drive of this PC. One that is off keeps nobody from the drives beside
/// its disk, but the drive a machine starts from is its own, running or not.
#[derive(Debug, Clone, Default)]
pub struct OtherMachines {
    running: Vec<Machine>,
    /// Those that start from a drive.
    starting: Vec<Machine>,
}

impl OtherMachines {
    /// Every saved machine but `current` that runs or starts from a drive.
    pub fn read(context: &Context, current: &Machine) -> Self {
        let (mut running, _) = machine::load_all(context);
        running.retain(|other| other.id != current.id);
        let starting = starters(&running);
        // The drives are looked at first, as looking for a machine's QEMU goes through every process.
        running.retain(|other| !other.drives.is_empty() && running_machine(context, other).is_some());
        Self { running, starting }
    }

    /// The same from a list of other machines that are known to run.
    pub fn from_running(running: &[Machine]) -> Self {
        Self { running: running.to_vec(), starting: starters(running) }
    }

    /// Machines that are off, those of them that start from a drive.
    #[cfg(test)]
    pub(super) fn with_starters(off: &[Machine]) -> Self {
        Self { running: Vec::new(), starting: starters(off) }
    }

    /// The name of the machine that has some of what `wanted` is.
    fn holder_of(&self, wanted: &Drive) -> Option<&str> {
        self.running.iter().find(|other| has(other, wanted)).map(|other| other.name.as_str())
    }
}

fn starters(machines: &[Machine]) -> Vec<Machine> {
    machines.iter().filter(|machine| machine.starts_from_drive()).cloned().collect()
}

/// Whether the machine is set up with any of what `wanted` is.
fn has(machine: &Machine, wanted: &Drive) -> bool {
    machine.drives.iter().any(|drive| drive.overlaps(wanted))
}

/// The end of a sentence about something the machine `name` has.
fn used_by(name: &str) -> String {
    format!("in use by {name}, which is running")
}

/// The end of a sentence as one of its own.
fn sentence(end: &str) -> String {
    let mut letters = end.chars();
    let first = letters.next().map(|letter| letter.to_uppercase().to_string()).unwrap_or_default();
    format!("{first}{}.", letters.as_str())
}

/// Why nobody else can have `wanted` now, where the host uses it for `in_use`.
fn taken(wanted: &Drive, in_use: Option<&str>, others: &OtherMachines) -> Option<String> {
    in_use.map(sentence).or_else(|| others.holder_of(wanted).map(|name| sentence(&used_by(name)))).or_else(
        || {
            let starter = others.starting.iter().find(|other| starts_from(other, wanted));
            starter.map(|other| format!("{} starts from it.", other.name))
        },
    )
}

/// Whether the machine starts from the drive `wanted` is, or is some of.
fn starts_from(machine: &Machine, wanted: &Drive) -> bool {
    machine.system_drive.as_ref().is_some_and(|own| own.id == wanted.id)
}

fn not_offered(
    wanted: &Drive,
    in_use: Option<&str>,
    current: &Machine,
    others: &OtherMachines,
) -> Option<String> {
    if has(current, wanted) {
        return Some("This machine has it already.".to_owned());
    }
    if starts_from(current, wanted) {
        return Some("This machine starts from it.".to_owned());
    }
    taken(wanted, in_use, others)
}

/// The line under a drive the machine has, in its settings. None for one that isn't in `listed`, as the
/// settings show a drive that is gone in their own way.
pub fn drive_note(
    _context: &Context,
    drive: &Drive,
    listed: &[HostDrive],
    others: &OtherMachines,
) -> Option<String> {
    let host = listed.iter().find(|host| host.id == drive.id)?;
    // The whole disk's use, also where the machine has only some of its partitions.
    taken(drive, host.in_use.as_deref(), others)
}

/// Why the whole drive can't be added to `current`, or None if it can.
pub fn why_not_offered(host: &HostDrive, current: &Machine, others: &OtherMachines) -> Option<String> {
    not_offered(&Drive::new(&host.id), host.in_use.as_deref(), current, others)
}

/// Why one partition of a drive can't be added to `current`, or None if it can. What the drive's other
/// partitions are used for doesn't matter.
pub fn why_partition_not_offered(
    host: &HostDrive,
    part: &HostPartition,
    current: &Machine,
    others: &OtherMachines,
) -> Option<String> {
    let wanted = Drive::partitions(&host.id, vec![part.uuid.clone()]);
    not_offered(&wanted, part.in_use.as_deref(), current, others)
}

/// Everything about the machine's drives that keeps it from starting, in the drives' order.
pub fn drive_problems(context: &Context, machine: &Machine, others: &OtherMachines) -> Vec<String> {
    if machine.drives.is_empty() {
        return Vec::new();
    }
    let listed = host_drives(context);
    machine.drives.iter().flat_map(|drive| problems_of(context, drive, &listed, others)).collect()
}

fn problems_of(
    context: &Context,
    drive: &Drive,
    listed: &[HostDrive],
    others: &OtherMachines,
) -> Vec<String> {
    let id = &drive.id;
    if let Some(name) = others.holder_of(drive) {
        return vec![format!(
            "The drive {} is {}. Shut that machine down first.",
            drive.title(),
            used_by(name)
        )];
    }
    if let Some(other) = started_by(context, id, &others.starting) {
        return vec![format!("{} starts from the drive {id}. Only one machine can have it.", other.name)];
    }
    // Before the name is made into a path, as one in a file edited by hand could lead anywhere.
    if !drive.has_valid_id() {
        return vec![not_a_drive(id)];
    }
    if !node(context, drive).exists() {
        return vec![missing(id)];
    }
    if is_partition(context, drive) {
        return vec![is_a_partition(id)];
    }
    let Some(host) = listed.iter().find(|host| host.id == *id) else {
        return vec![not_a_drive(id)];
    };
    let mut found = host_uses(host, drive);
    if !can_open(context, drive) {
        found.push(cannot_open(id));
    }
    found
}

/// A line for each thing the host uses of what the machine has of the drive.
fn host_uses(host: &HostDrive, drive: &Drive) -> Vec<String> {
    let id = &drive.id;
    if drive.partitions.is_empty() {
        let line =
            |reason| format!("The drive {id} is {reason}. Unmount it first, or stop what else has it.");
        return host.in_use.iter().map(line).collect();
    }
    let given =
        drive.partitions.iter().filter_map(|uuid| host.partitions.iter().find(|part| part.uuid == *uuid));
    given
        .filter_map(|part| {
            let reason = part.in_use.as_ref()?;
            Some(format!(
                "Partition {} ({}) of the drive {id} is {reason}. Unmount it first, or stop what else has it.",
                part.number, part.kernel_name
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_drives::tests::pc_with_a_disk;
    use crate::machine::Kind;
    use crate::monitor::MAIN_SOCKET;
    use crate::processes::stand_in::fake_process;
    use crate::testing::Scratch;

    const DISK: &str = "ata-Samsung_SSD_860_S3Z";
    /// The GUIDs of the disk's two partitions.
    const BOOT: &str = "0f1e-01";
    const DATA: &str = "0f1e-02";
    const BOOT_MOUNTED: &str = "22 1 8:1 / /boot rw - ext4 /dev/sda1 rw\n";

    /// A PC with one disk, whose partitions have GUIDs and nodes this user can open.
    fn pc(scratch: &Scratch) -> Context {
        for (device, uuid) in [("8:1", BOOT), ("8:2", DATA)] {
            scratch.write(&format!("partition-ids/{uuid}"), "");
            scratch.write(
                &format!("udev/b{device}"),
                format!("E:ID_PART_ENTRY_UUID={uuid}\nE:ID_PART_ENTRY_SCHEME=gpt\n"),
            );
        }
        pc_with_a_disk(scratch)
    }

    fn named(name: &str, drives: Vec<Drive>) -> Machine {
        Machine { drives, ..Machine::new(&name.to_lowercase(), name, &format!("/{name}.qcow2"), "/v") }
    }

    fn whole() -> Drive {
        Drive::new(DISK)
    }

    fn only(uuid: &str) -> Drive {
        Drive::partitions(DISK, vec![uuid.to_owned()])
    }

    /// Has a QEMU of this machine's run, as the list of processes shows it.
    fn run(context: &Context, machine: &Machine) {
        let qemu = context.paths.qemu.display().to_string();
        let socket = format!("unix:{},server=on", context.run_folder(None).join(MAIN_SOCKET).display());
        let disk = format!("file={},if=none", machine.disk);
        fake_process(context, 40, &[&qemu, "-qmp", &socket, "-drive", &disk], &[], "");
    }

    /// What Add Drive says of the disk, and of its two partitions.
    fn offered(context: &Context, current: &Machine, others: &OtherMachines) -> [Option<String>; 3] {
        let disk = host_drives(context).remove(0);
        let part = |at: usize| why_partition_not_offered(&disk, &disk.partitions[at], current, others);
        [why_not_offered(&disk, current, others), part(0), part(1)]
    }

    #[test]
    fn a_running_machines_partition_blocks_the_drive_and_itself_alone() {
        let scratch = Scratch::new();
        let context = pc(&scratch);
        let games = OtherMachines::from_running(&[named("Games", vec![only(BOOT)])]);
        let theirs = Some("In use by Games, which is running.".to_owned());
        let nothing_yet = named("Work", vec![]);
        assert_eq!(offered(&context, &nothing_yet, &games), [theirs.clone(), theirs, None]);
        let start = |drive| drive_problems(&context, &named("Work", vec![drive]), &games);
        assert_eq!(start(only(DATA)), Vec::<String>::new());
        for drive in [whole(), only(BOOT)] {
            let found = start(drive.clone());
            assert_eq!(found.len(), 1, "{found:?}");
            let text = format!("The drive {} is in use by Games, which is running", drive.title());
            assert!(found[0].starts_with(&text), "{found:?}");
        }
    }

    #[test]
    fn a_machine_is_offered_what_it_does_not_have_of_a_drive() {
        let scratch = Scratch::new();
        let context = pc(&scratch);
        let nobody = OtherMachines::default();
        let has = Some("This machine has it already.".to_owned());
        assert_eq!(
            offered(&context, &named("Work", vec![only(BOOT)]), &nobody),
            [has.clone(), has.clone(), None]
        );
        assert_eq!(
            offered(&context, &named("Work", vec![whole()]), &nobody),
            [has.clone(), has.clone(), has]
        );
        assert_eq!(offered(&context, &named("Work", vec![]), &nobody), [None, None, None]);
    }

    #[test]
    fn a_mounted_partition_is_not_offered_and_the_one_beside_it_is() {
        let scratch = Scratch::new();
        let context = pc(&scratch);
        scratch.write("mountinfo", BOOT_MOUNTED);
        let [disk, boot, data] = offered(&context, &named("Work", vec![]), &OtherMachines::default());
        assert_eq!(disk.as_deref(), Some("In use, as sda1 is mounted at /boot."));
        assert_eq!(boot.as_deref(), Some("Mounted at /boot."));
        assert_eq!(data, None);
    }

    #[test]
    fn a_start_looks_only_at_the_partitions_the_machine_has() {
        let scratch = Scratch::new();
        let context = pc(&scratch);
        scratch.write("mountinfo", BOOT_MOUNTED);
        let start = |drive| drive_problems(&context, &named("Work", vec![drive]), &OtherMachines::default());
        assert_eq!(start(only(DATA)), Vec::<String>::new());
        let both = Drive::partitions(DISK, vec![DATA.to_owned(), BOOT.to_owned()]);
        for drive in [only(BOOT), both] {
            let found = start(drive);
            assert_eq!(found.len(), 1, "{found:?}");
            let text =
                format!("Partition 1 (sda1) of the drive {DISK} is mounted at /boot. Unmount it first");
            assert!(found[0].starts_with(&text), "{found:?}");
        }
    }

    #[test]
    fn a_name_that_leads_out_of_the_folder_is_not_a_drive() {
        let scratch = Scratch::new();
        let context = pc(&scratch);
        let work = named("Work", vec![Drive::new("../mountinfo"), Drive::new("gone"), whole()]);
        let found = drive_problems(&context, &work, &OtherMachines::default());
        assert_eq!(found, [not_a_drive("../mountinfo"), missing("gone")]);
    }

    #[test]
    fn the_note_under_a_drive_says_who_uses_it() {
        let scratch = Scratch::new();
        let context = pc(&scratch);
        let nobody = OtherMachines::default();
        let games = OtherMachines::from_running(&[named("Games", vec![only(BOOT)])]);
        let note = |drive: &Drive, others: &_| drive_note(&context, drive, &host_drives(&context), others);
        assert_eq!(note(&whole(), &nobody), None);
        assert_eq!(note(&whole(), &games).as_deref(), Some("In use by Games, which is running."));
        assert_eq!(note(&only(DATA), &games), None);
        assert_eq!(note(&Drive::new("gone"), &games), None);
        scratch.write("mountinfo", BOOT_MOUNTED);
        let mounted = Some("In use, as sda1 is mounted at /boot.");
        assert_eq!(note(&whole(), &games).as_deref(), mounted, "the host comes first");
        assert_eq!(note(&only(DATA), &nobody).as_deref(), mounted, "for a partition it's the disk's use too");
    }

    #[test]
    fn a_machine_that_is_off_and_the_machine_itself_block_nothing() {
        let scratch = Scratch::new();
        let context = pc(&scratch);
        let work = named("Work", vec![whole()]);
        let games = named("Games", vec![whole()]);
        for machine in [&work, &games] {
            Machine { kind: Kind::Plain, ..machine.clone() }.save(&context).unwrap();
        }
        assert_eq!(OtherMachines::read(&context, &work).holder_of(&whole()), None, "both are off");
        run(&context, &games);
        assert_eq!(OtherMachines::read(&context, &work).holder_of(&whole()), Some("Games"));
        assert_eq!(OtherMachines::read(&context, &games).holder_of(&whole()), None, "it is Games itself");
    }
}
