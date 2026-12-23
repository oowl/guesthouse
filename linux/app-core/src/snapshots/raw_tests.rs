//! Snapshots of a raw disk: what is kept, on a drive that can share blocks and on one that can't, and that
//! no way of being cut short loses the disk or lists half a snapshot.

use crate::actions::Task;
use crate::context::Context;
use crate::cut::run_cut_at;
use crate::disk_image::hold::tests::RawDiskUser;
use crate::disk_image::whole::taken_bytes;
use crate::disk_image::whole::tests::{both_kinds_of_drive, sparse, with_only};
use crate::machine::{ExtraDisk, Kind, Machine, sorted_names};
use crate::snapshots::{
    delete_snapshot, go_back, list_snapshots, make_snapshot, snapshot_file, snapshots_folder, take_snapshot,
};
use crate::testing::{Scratch, scratch_context};
use crate::vm_host::stand_in::RecordingHost;
use crate::vmm_backend::VmmBackend;
use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::Path;

const MIB: u64 = 1 << 20;
const MOST_POINTS: usize = 40;

/// A Windows machine on the native backend, whose disk of 64 MiB begins and ends with 1.
pub(crate) fn native(context: &Context) -> Machine {
    let folder = context.paths.machines.join("raw");
    let disk = folder.join("disk.raw");
    sparse(&disk, 64, 1);
    let vars = folder.join("vars.fd");
    fs::write(&vars, "firmware 1").unwrap();
    let machine = Machine {
        kind: Kind::Windows,
        vmm_backend: VmmBackend::Native,
        ..Machine::new("raw", "Raw", disk.to_str().unwrap(), vars.to_str().unwrap())
    };
    machine.save(context).unwrap();
    fs::create_dir_all(machine.tpm_folder(context)).unwrap();
    fs::write(machine.tpm_folder(context).join("state"), "tpm 1").unwrap();
    machine
}

/// Has the guest write `byte` to its disk, its firmware settings and its TPM.
pub(crate) fn live_on(context: &Context, machine: &Machine, byte: u8) {
    File::options().write(true).open(&machine.disk).unwrap().write_all_at(&[byte; 65536], 0).unwrap();
    fs::write(&machine.vars, format!("firmware {byte}")).unwrap();
    fs::write(machine.tpm_folder(context).join("state"), format!("tpm {byte}")).unwrap();
}

/// The byte the disk begins with, and that the firmware settings and the TPM are of the same time.
pub(crate) fn time_of(context: &Context, machine: &Machine) -> (u8, bool) {
    let mut first = [0; 65536];
    File::open(&machine.disk).unwrap().read_exact_at(&mut first, 0).unwrap();
    assert!(first.iter().all(|byte| *byte == first[0]), "half a disk");
    let vars = fs::read_to_string(&machine.vars).unwrap();
    let tpm = fs::read_to_string(machine.tpm_folder(context).join("state")).unwrap_or_default();
    let same = vars == format!("firmware {}", first[0]) && tpm == format!("tpm {}", first[0]);
    (first[0], same)
}

fn names(context: &Context, machine: &Machine) -> Vec<String> {
    list_snapshots(context, machine).into_iter().map(|snapshot| snapshot.name).collect()
}

#[test]
fn a_raw_disk_goes_back_whole_on_either_kind_of_drive() {
    for (scratch, shares) in both_kinds_of_drive() {
        let context = scratch_context(&scratch);
        let machine = native(&context);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
        take_snapshot(&mut task, "One").unwrap();
        live_on(&context, &machine, 2);
        take_snapshot(&mut task, "Two").unwrap();
        live_on(&context, &machine, 3);
        assert_eq!(
            take_snapshot(&mut task, "One").unwrap_err().0,
            "There is already a snapshot with that name."
        );
        assert_eq!(names(&context, &machine), ["One", "Two"], "and a refused one leaves nothing");
        let said = task.said.lock().unwrap().iter().any(|step| step.starts_with("Copying the 0.0 GiB"));
        assert_eq!(said, !shares, "a copy in full says how much it is");
        let tags: Vec<String> = list_snapshots(&context, &machine).into_iter().map(|one| one.tag).collect();
        for tag in &tags {
            let kept = snapshot_file(&context, &machine, tag, ".raw");
            assert_eq!(fs::metadata(&kept).unwrap().len(), 64 * MIB);
            assert!(taken_bytes(&kept).unwrap() < MIB, "its holes are holes");
        }
        go_back(&mut task, &tags[0]).unwrap();
        assert_eq!(time_of(&context, &machine), (1, true));
        assert!(taken_bytes(Path::new(&machine.disk)).unwrap() < MIB);
        go_back(&mut task, &tags[1]).unwrap();
        assert_eq!(time_of(&context, &machine), (2, true), "the other snapshot stayed");
        // What the guest writes after is the disk's alone.
        live_on(&context, &machine, 4);
        crate::actions::grow(&mut task, 1).unwrap();
        assert_eq!(fs::metadata(&machine.disk).unwrap().len(), 1 << 30);
        go_back(&mut task, &tags[1]).unwrap();
        assert_eq!(time_of(&context, &machine), (2, true));
        assert_eq!(fs::metadata(&machine.disk).unwrap().len(), 64 * MIB, "its size goes back too");
        delete_snapshot(&mut task, &tags[1]).unwrap();
        assert_eq!(names(&context, &machine), ["One"]);
        let left = sorted_names(&snapshots_folder(&context, &machine));
        assert!(!left.iter().any(|name| name.contains(&tags[1])), "{left:?}");
        assert!(go_back(&mut task, &tags[1]).unwrap_err().0.contains("gone"));
        assert_eq!(time_of(&context, &machine), (2, true));
    }
}

#[test]
fn a_snapshot_cut_short_anywhere_is_whole_or_not_there_and_the_disk_is_as_it_was() {
    for (scratch, _) in both_kinds_of_drive() {
        let context = scratch_context(&scratch);
        let machine = native(&context);
        let host = RecordingHost::default();
        let mut whole = false;
        for points in 0..MOST_POINTS {
            let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
            let taken = run_cut_at(points, || take_snapshot(&mut task, "Cut"));
            assert_eq!(time_of(&context, &machine), (1, true));
            whole = taken.is_some();
            if whole {
                taken.unwrap().unwrap();
                break;
            }
            assert!(names(&context, &machine).is_empty(), "cut at {points}");
        }
        assert!(whole);
        assert_eq!(names(&context, &machine), ["Cut"]);
        let left = sorted_names(&snapshots_folder(&context, &machine));
        assert!(!left.iter().any(|name| name.ends_with(".part")), "the next one takes them away: {left:?}");
    }
}

#[test]
fn a_drive_with_too_little_room_is_said_by_what_the_disk_takes_and_changes_nothing() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let refused = with_only(0.0, || take_snapshot(&mut task, "Full")).unwrap_err().0;
    assert!(refused.starts_with("The snapshot needs 1 GiB free in "), "{refused}");
    assert!(sorted_names(&snapshots_folder(&context, &machine)).is_empty());
    let tag = with_only(1.0, || make_snapshot(&mut task, "Fits", false)).unwrap();
    live_on(&context, &machine, 2);
    let refused = with_only(0.0, || go_back(&mut task, &tag)).unwrap_err().0;
    assert!(refused.starts_with("Going back needs 1 GiB free in "), "{refused}");
    assert_eq!(time_of(&context, &machine), (2, true));
    let folder = sorted_names(&machine.folder(&context));
    assert!(!folder.iter().any(|name| name.ends_with(".new") || name.ends_with(".going-back")), "{folder:?}");
    with_only(1.0, || go_back(&mut task, &tag)).unwrap();
    assert_eq!(time_of(&context, &machine), (1, true));
}

#[test]
fn nothing_is_done_to_a_disk_a_vm_has() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let tag = make_snapshot(&mut task, "Before", false).unwrap();
    live_on(&context, &machine, 2);
    let before = sorted_names(&snapshots_folder(&context, &machine));
    let vm = RawDiskUser::of(Path::new(&machine.disk));
    assert!(take_snapshot(&mut task, "Open").unwrap_err().0.contains("in use"));
    assert!(go_back(&mut task, &tag).unwrap_err().0.contains("in use"));
    assert!(crate::actions::grow(&mut task, 1).unwrap_err().0.contains("in use"));
    drop(vm);
    let vm = RawDiskUser::of(&snapshot_file(&context, &machine, &tag, ".raw"));
    assert!(go_back(&mut task, &tag).unwrap_err().0.contains("in use"));
    assert!(delete_snapshot(&mut task, &tag).unwrap_err().0.contains("in use"));
    drop(vm);
    assert_eq!(time_of(&context, &machine), (2, true));
    assert_eq!(sorted_names(&snapshots_folder(&context, &machine)), before);
    go_back(&mut task, &tag).unwrap();
}

#[test]
fn a_snapshot_another_machine_has_as_a_disk_is_not_deleted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let tag = make_snapshot(&mut task, "Shared", false).unwrap();
    let kept = snapshot_file(&context, &machine, &tag, ".raw");
    let link = scratch.path("link.raw");
    std::os::unix::fs::symlink(&kept, &link).unwrap();
    let extra_disks = vec![ExtraDisk::attached(link.display().to_string())];
    let other = Machine { id: "other".into(), name: "Other".into(), extra_disks, ..machine.clone() };
    other.save(&context).unwrap();
    let refused = delete_snapshot(&mut task, &tag).unwrap_err().0;
    assert!(refused.contains("Other needs "), "{refused}");
    assert!(kept.is_file() && names(&context, &machine) == ["Shared"]);
}

/// The guest can have made its disk begin as a qcow2 on a file of the user's.
#[test]
fn a_disk_its_guest_forged_is_copied_byte_for_byte_and_never_read() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let mut header = b"QFI\xfb\0\0\0\x03".to_vec();
    header.resize(512, 0xff);
    File::options().write(true).open(&machine.disk).unwrap().write_all_at(&header, 0).unwrap();
    let before = fs::read(&machine.disk).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let tag = make_snapshot(&mut task, "Forged", false).unwrap();
    live_on(&context, &machine, 2);
    go_back(&mut task, &tag).unwrap();
    assert!(fs::read(&machine.disk).unwrap() == before);
}

#[test]
fn links_and_foreign_names_are_no_snapshots() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let folder = snapshots_folder(&context, &machine);
    fs::create_dir_all(&folder).unwrap();
    let secret = scratch.write("secret.img", "the user's");
    for tag in ["guesthouse-0a1b2c3d", "by-hand"] {
        fs::write(folder.join(format!("{tag}.fd")), "firmware").unwrap();
        fs::write(folder.join(format!("{tag}.json")), r#"{"name": "Odd"}"#).unwrap();
        std::os::unix::fs::symlink(&secret, folder.join(format!("{tag}.raw"))).unwrap();
    }
    fs::write(folder.join("by-hand.raw"), "x").unwrap_or_default();
    assert!(list_snapshots(&context, &machine).is_empty());
    assert!(secret.exists());
}

/// A disk outside the machine's folder, on another drive, named through a link.
#[test]
fn a_disk_elsewhere_behind_a_link_goes_back_where_it_is() {
    for (elsewhere, _) in both_kinds_of_drive() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut machine = native(&context);
        let real = elsewhere.path("disks/real.raw");
        sparse(&real, 64, 1);
        let link = scratch.path("disk-link.raw");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        machine.disk = link.display().to_string();
        machine.save(&context).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
        let tag = make_snapshot(&mut task, "There", false).unwrap();
        live_on(&context, &machine, 2);
        go_back(&mut task, &tag).unwrap();
        assert_eq!(time_of(&context, &machine), (1, true));
        assert_eq!(fs::read_link(&link).unwrap(), real, "the link is still one");
        assert_eq!(sorted_names(real.parent().unwrap()), ["real.raw"]);
    }
}

/// Its firmware is QEMU's or the backend's own, as Ubuntu's is.
#[test]
fn a_machine_with_no_firmware_file_has_snapshots_too() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let raw = native(&context);
    fs::remove_file(&raw.vars).unwrap();
    let raw = Machine { kind: Kind::Linux, vars: String::new(), ..raw };
    raw.save(&context).unwrap();
    let host = RecordingHost::default();
    let begins = || fs::read(&raw.disk).unwrap()[0];
    let write = |byte: u8| {
        File::options().write(true).open(&raw.disk).unwrap().write_all_at(&[byte; 65536], 0).unwrap();
    };
    let mut task = Task::new(&context, &host, "take_snapshot", raw.clone());
    let tag = make_snapshot(&mut task, "One", false).unwrap();
    assert_eq!(names(&context, &raw), ["One"]);
    write(2);
    go_back(&mut task, &tag).unwrap();
    assert_eq!(begins(), 1);
    write(2);
    // Nothing is left that would hold up the next task.
    crate::actions::run_task(&context, &host, "go_back", "raw", std::slice::from_ref(&tag)).unwrap();
    crate::actions::run_task(&context, &host, "delete_snapshot", "raw", &[tag]).unwrap();
    assert!(begins() == 1 && sorted_names(&snapshots_folder(&context, &raw)).is_empty());
}
