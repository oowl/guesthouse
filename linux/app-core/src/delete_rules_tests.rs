//! What this app never deletes: a disk of the user's, whatever it is called and wherever it is, and one that
//! any machine still needs.

use crate::actions::{Task, run_task};
use crate::backend_switch::{SWITCH_TASK, forget_old, put_back, switch};
use crate::context::Context;
use crate::disk_image::backing::BackingFile;
use crate::disk_image::whole::tests::sparse;
use crate::extra_disks::remove_virtual_disk;
use crate::library;
use crate::machine::{ExtraDisk, Machine, load};
use crate::old_disk::old_disk;
use crate::snapshots::raw::tests::{live_on, native, time_of};
use crate::snapshots::{go_back, make_snapshot};
use crate::testing::{Scratch, scratch_context, with_native_backend};
use crate::vm_host::stand_in::RecordingHost;
use crate::vmm_backend::VmmBackend;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const MIB: u64 = 1 << 20;
static HOST: LazyLock<RecordingHost> = LazyLock::new(RecordingHost::default);

fn task<'a>(context: &'a Context, machine: &Machine) -> Task<'a> {
    Task::new(context, &*HOST, "a task", load(context, &machine.id).unwrap())
}

/// A raw disk of the user's own at `path`, attached to the machine.
fn attached(context: &Context, machine: &Machine, path: &Path) -> PathBuf {
    sparse(path, 1, 9);
    let mut now = load(context, &machine.id).unwrap();
    now.extra_disks.push(ExtraDisk::attached(path.display().to_string()));
    now.save(context).unwrap();
    path.to_owned()
}

fn is_whole(disk: &Path) -> bool {
    fs::read(disk).is_ok_and(|bytes| bytes.len() as u64 == MIB && bytes[0] == 9)
}

#[test]
fn a_disk_of_the_users_stays_whatever_it_is_called() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = native(&context);
    let tag = make_snapshot(&mut task(&context, &machine), "One", false).unwrap();
    let beside = |name: &str| machine.folder(&context).join(name);
    let theirs = ["disk.raw.going-back", "disk.raw.part", "disk.raw.new"]
        .map(|name| attached(&context, &machine, &beside(name)));
    // Any task, going back, a new disk, and a switch that writes a disk of a name beside theirs.
    let _ = run_task(&context, &*HOST, "grow", "raw", &["0".into()]);
    live_on(&context, &machine, 2);
    go_back(&mut task(&context, &machine), &tag).unwrap();
    assert_eq!(time_of(&context, &machine), (1, true));
    crate::library::make_disk(&context, &machine, 1).unwrap();
    let qcow2 = beside("disk.qcow2.part");
    sparse(&qcow2, 1, 9);
    crate::snapshots::delete_snapshot(&mut task(&context, &machine), &tag).unwrap();
    let mut switching = task(&context, &machine);
    switching.action = SWITCH_TASK.to_owned();
    switch(&mut switching, VmmBackend::Qemu).unwrap();
    for disk in theirs.iter().chain([&qcow2]) {
        assert!(is_whole(disk), "{}", disk.display());
    }
}

fn gone_back(context: &Context, machine: &Machine) {
    let to = old_disk(context, &load(context, &machine.id).unwrap()).unwrap().kept.disk;
    put_back(&mut task(context, machine), &to).unwrap();
}

/// A native machine that was switched to QEMU, back, and had a disk attached at each of `places` before it
/// went back to QEMU once more: what is kept has the user's disks in it.
fn with_theirs_kept(context: &Context, disk_folder: &Path, places: &[PathBuf]) -> Machine {
    let mut machine = native(context);
    fs::create_dir_all(disk_folder).unwrap();
    let far = disk_folder.join("disk.raw");
    fs::rename(&machine.disk, &far).unwrap();
    machine.disk = far.display().to_string();
    machine.disk_folder = disk_folder.display().to_string();
    machine.save(context).unwrap();
    switch(&mut task(context, &machine), VmmBackend::Qemu).unwrap();
    gone_back(context, &machine);
    for place in places {
        attached(context, &machine, place);
    }
    gone_back(context, &machine);
    let now = load(context, &machine.id).unwrap();
    assert!(now.vmm_backend == VmmBackend::Qemu && now.extra_disks.is_empty());
    now
}

#[test]
fn what_a_machine_forgets_from_before_a_switch_all_stays() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let theirs = [scratch.path("big drive/raw/photos.raw"), scratch.path("elsewhere/films.raw")];
    let machine = with_theirs_kept(&context, &scratch.path("big drive/raw"), &theirs);
    let kept = old_disk(&context, &machine).unwrap().kept.disk;
    forget_old(&mut task(&context, &machine), &[machine.disk.clone(), kept.clone()]).unwrap();
    assert!(Path::new(&kept).exists() && Path::new(&machine.disk).exists());
    assert!(theirs.iter().all(|disk| is_whole(disk)));
    assert_eq!(old_disk(&context, &machine), None);
}

/// One of them by a path that only begins in the machine's folder.
#[test]
fn a_deleted_machine_leaves_what_it_kept_elsewhere_and_says_so_before() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let around = context.paths.machines.join("raw/../../films.raw");
    let theirs = [scratch.path("big drive/raw/photos.raw"), around];
    let machine = with_theirs_kept(&context, &scratch.path("big drive/raw"), &theirs);
    let kept = old_disk(&context, &machine).unwrap().kept.disk;
    let asked = library::will_stay_text(&context, &machine, true);
    library::delete(&context, &machine).unwrap();
    assert!(!machine.folder(&context).exists() && !Path::new(&machine.disk).exists());
    assert!(Path::new(&kept).exists() && is_whole(&theirs[0]));
    assert!(is_whole(&context.paths.machines.join("../films.raw")));
    assert!([&kept, "photos.raw", "films.raw"].iter().all(|name| asked.contains(name)), "{asked}");
}

/// The machine is not deleted, for this file of the user's alone, which then goes.
fn refused_by(context: &Context, made: &str, theirs: &Path) {
    let said = deleted(context, &load(context, "raw").unwrap());
    assert!(said.contains(&format!("in it: {}. Move", theirs.display())), "{said}");
    assert!(is_whole(theirs) && Path::new(made).exists());
    fs::remove_file(theirs).unwrap();
}

/// Attached or taken off again, by any name, and in a folder of theirs in there.
#[test]
fn a_machine_with_a_disk_of_the_users_in_its_folder_is_not_deleted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = native(&context);
    let made = crate::extra_disks::add_virtual_disk(&context, &mut machine, 1, None).unwrap();
    make_snapshot(&mut task(&context, &machine), "One", false).unwrap();
    let folder = machine.folder(&context);
    let refused = |theirs: &Path| refused_by(&context, &made.path, theirs);
    let theirs = attached(&context, &machine, &folder.join("photos.bin"));
    refused(&theirs);
    machine.save(&context).unwrap();
    let theirs = folder.join("films/2026.img");
    sparse(&theirs, 1, 9);
    // Nor does it go with a copy, which has the disks of the machine.
    crate::duplicate::duplicate(&mut task(&context, &machine), "Copy", false, false).unwrap();
    let copy = load(&context, "copy").unwrap();
    assert!(
        !copy.folder(&context).join("films/2026.img").exists()
            && Path::new(&copy.extra_disks[0].path).exists()
    );
    assert_eq!(deleted(&context, &copy), "deleted");
    refused(&theirs);
    // Of any name, and in a folder of Guesthouse's that is not only its own.
    for name in ["photos.bin", "snapshots/mine", "system-drive/mine.fd"] {
        let theirs = folder.join(name);
        sparse(&theirs, 1, 9);
        refused_by(&context, &made.path, &theirs);
    }
    assert_eq!(deleted(&context, &load(&context, "raw").unwrap()), "deleted");
    assert!(!Path::new(&made.path).exists());
}

/// Another machine, which has `change` in its settings.
fn other(context: &Context, change: impl FnOnce(&mut Machine)) -> Machine {
    let folder = context.paths.machines.join("other");
    let file = |name: &str| folder.join(name).display().to_string();
    let mut other = Machine::new("other", "Other", &file("disk.qcow2"), &file("vars.fd"));
    change(&mut other);
    other.save(context).unwrap();
    other
}

fn deleted(context: &Context, machine: &Machine) -> String {
    library::delete(context, machine).map_or_else(|refused| refused.0, |()| "deleted".to_owned())
}

#[test]
fn a_machine_whose_files_another_one_needs_is_not_deleted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = native(&context);
    let tag = make_snapshot(&mut task(&context, &machine), "One", false).unwrap();
    let snapshot = machine.folder(&context).join(format!("snapshots/{tag}.raw")).display().to_string();
    // A disk of another machine is built on this one's.
    let base = BackingFile { path: machine.disk.clone(), format: "raw".into() };
    let built = other(&context, |other| other.backing_files = vec![base]);
    assert!(deleted(&context, &machine).contains("Other needs "));
    // A snapshot's disk is one of another machine's, whose settings this PC can't start it by.
    let extra = ExtraDisk::attached(snapshot.clone());
    let settings = Machine { backing_files: Vec::new(), extra_disks: vec![extra], ..built.clone() };
    let mut settings = serde_json::to_value(settings).unwrap();
    settings["refresh_hz"] = 1.into();
    let file = built.folder(&context).join("machine.json");
    fs::write(&file, settings.to_string()).unwrap();
    assert!(load(&context, "other").is_err());
    assert!(deleted(&context, &machine).contains(&tag));
    assert!(Path::new(&snapshot).exists());
    // Settings nobody can read may need any file.
    fs::write(&file, "{").unwrap();
    assert!(deleted(&context, &machine).contains("other/machine.json can't be read"));
    built.save(&context).unwrap();
    other(&context, |_| {});
    assert_eq!(deleted(&context, &machine), "deleted");
}

/// What another machine's disk is built on, a snapshot of another machine, and one of its own.
#[test]
fn a_disk_something_is_left_to_need_is_not_deleted_as_an_extra_one() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let tag = make_snapshot(&mut task(&context, &machine), "One", false).unwrap();
    let snapshot = machine.folder(&context).join(format!("snapshots/{tag}.raw"));
    let as_extra = |id: &str| {
        let mut with = load(&context, id).unwrap();
        with.extra_disks = vec![ExtraDisk::attached(snapshot.display().to_string())];
        let said = remove_virtual_disk(&context, &mut with, snapshot.to_str().unwrap(), true).unwrap_err().0;
        assert!(said.contains(&format!("{} needs ", machine.name)) && snapshot.exists(), "{said}");
    };
    other(&context, |other| other.vmm_backend = VmmBackend::Native);
    as_extra("other");
    as_extra("raw");
    // Its own disk is built on it, so it can't be one beside it, and if it is one it stays.
    let base = scratch.path("base.qcow2");
    crate::disk_image::whole::make_empty(&base, crate::disk_image::format::DiskFormat::Qcow2, MIB).unwrap();
    let path = base.display().to_string();
    let mut built = other(&context, |other| {
        other.backing_files = vec![BackingFile { path: path.clone(), format: "qcow2".into() }];
    });
    let said = crate::extra_disks::attach_virtual_disk(&context, &mut built, &path).unwrap_err().0;
    assert!(said.contains("is a part of Other"), "{said}");
    // Nor if that is the disk it keeps from before a switch.
    built.extra_disks.clear();
    let kept = serde_json::json!({ "kept": { "backing_files": built.backing_files } });
    built.backing_files.clear();
    built.save(&context).unwrap();
    scratch.write(&format!("{}/old-disk/record.json", built.folder(&context).display()), kept.to_string());
    let said = crate::extra_disks::attach_virtual_disk(&context, &mut built, &path).unwrap_err().0;
    assert!(said.contains("is a part of Other"), "{said}");
    // Nor the firmware settings that go with it, nor anything while nobody can say what is.
    let vars = scratch.write(&format!("{}/old-disk/vars.fd", built.folder(&context).display()), "kept");
    let attach = |path: &Path| {
        let mut built = load(&context, "other").unwrap_or(built.clone());
        crate::extra_disks::attach_virtual_disk(&context, &mut built, path.to_str().unwrap()).unwrap_err().0
    };
    assert!(attach(&vars).contains("is a part of Other"));
    fs::create_dir_all(context.paths.machines.join("broken")).unwrap();
    fs::write(context.paths.machines.join("broken/machine.json"), "{").unwrap();
    assert!(attach(&base).contains("broken/machine.json can't be read"));
    fs::remove_dir_all(context.paths.machines.join("broken")).unwrap();
    fs::remove_dir_all(built.folder(&context).join("old-disk")).unwrap();
    built.backing_files = vec![BackingFile { path: path.clone(), format: "qcow2".into() }];
    // Nor any other part of a machine, by whatever name.
    let link = scratch.path("snapshot.raw");
    fs::hard_link(&snapshot, &link).unwrap();
    for part in [&machine.vars, link.to_str().unwrap()] {
        let mut raw = load(&context, "raw").unwrap();
        let said = crate::extra_disks::attach_virtual_disk(&context, &mut raw, part).unwrap_err().0;
        assert!(said.contains(&format!("is a part of {}", machine.name)), "{said}");
    }
    built.extra_disks = vec![ExtraDisk::attached(path.clone())];
    built.save(&context).unwrap();
    let said = remove_virtual_disk(&context, &mut built, &path, true).unwrap_err().0;
    assert!(said.contains("Other needs ") && base.exists() && built.extra_disks.len() == 1, "{said}");
}

/// What a machine keeps from before a switch is all there is to go back to.
#[test]
fn a_disk_a_machine_keeps_from_before_a_switch_is_not_deleted_from_another() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let shared = scratch.path("shared/films.raw");
    let machine = with_theirs_kept(&context, &scratch.path("big drive/raw"), std::slice::from_ref(&shared));
    let path = shared.display().to_string();
    let mut second = other(&context, |other| {
        other.vmm_backend = VmmBackend::Native;
        other.disk = other.disk.replace("qcow2", "raw");
        other.extra_disks = vec![ExtraDisk::attached(path.clone())];
    });
    let refused = remove_virtual_disk(&context, &mut second, &path, true).unwrap_err().0;
    assert!(refused.contains(&format!("{} needs ", machine.name)) && is_whole(&shared), "{refused}");
    remove_virtual_disk(&context, &mut second, &path, false).unwrap();
    assert!(is_whole(&shared));
}

#[test]
fn an_entry_with_an_automatic_snapshot_of_a_raw_disk_can_go() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    make_snapshot(&mut task(&context, &machine), "Automatic: before a start", true).unwrap();
    // Its disk had a folder of its own on a drive that is gone.
    let gone = scratch.path("not plugged in/raw");
    let disk = gone.join("disk.raw").display().to_string();
    fs::remove_file(&machine.disk).unwrap();
    let machine = Machine { disk, disk_folder: gone.display().to_string(), ..machine };
    machine.save(&context).unwrap();
    library::remove_entry(&context, &machine).unwrap();
    assert!(!machine.folder(&context).exists());
}

/// The one it has now goes along, and the one of the disk it keeps does not, whichever is which.
#[test]
fn a_copy_and_an_export_have_only_the_snapshots_of_the_disk_the_machine_has() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.cpus = crate::host::stand_in::fake_cpus(&scratch, "cpus", &[32768; 8]);
    with_native_backend(&scratch, &context);
    let mut machine = native(&context);
    machine.vmm_backend = VmmBackend::Native;
    switch(&mut task(&context, &machine), VmmBackend::Qemu).unwrap();
    let here = make_snapshot(&mut task(&context, &machine), "Here", false).unwrap();
    gone_back(&context, &machine);
    let there = make_snapshot(&mut task(&context, &machine), "There", false).unwrap();
    for (own, kept) in [(&there, &here), (&here, &there)] {
        let now = load(&context, "raw").unwrap();
        crate::duplicate::duplicate(&mut task(&context, &now), own, false, false).unwrap();
        let copy = load(&context, own).unwrap();
        let file = scratch.path(&format!("{own}.guesthouse"));
        crate::export::tests::exported(&context, &now, &file).unwrap();
        let made = crate::import::import(&context, &file, Some("From a file"), &mut |_| {}).unwrap().machine;
        for machine in [&copy, &made] {
            let names = crate::machine::sorted_names(&machine.folder(&context).join("snapshots"));
            assert!(names.iter().any(|name| name.starts_with(own.as_str())), "{names:?}");
            assert!(!names.iter().any(|name| name.starts_with(kept.as_str())), "{names:?}");
        }
        library::delete(&context, &made).unwrap();
        gone_back(&context, &machine);
    }
}

/// All that an install, a report, a run, a crash and a drive of this PC can have left, each large.
#[test]
fn a_machine_with_only_what_guesthouse_put_in_its_folder_can_be_deleted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let tag = make_snapshot(&mut task(&context, &machine), "One", false).unwrap();
    let folder = machine.folder(&context);
    let file = |name: &str| folder.join(name).display().to_string();
    for name in [
        "vars.fd",
        "tpm/tpm2-00.permall",
        "thumbnail.png",
        "answer.iso",
        "answer-disc.new/nvidia/driver.exe",
        "boot/initrd",
        "seed/nvfwd-guest.tar",
        "test-report/dxdiag.txt",
        "throwaway/vars.fd",
        "gpu-cache/shaders",
        "intel-hardware-desktop-daemon.out",
        "virtio-scratch.img",
        "system-drive/c4a1d5f2-0b7e-4c36-9b52-6a0f8d1e2c33/vars.fd",
        "OVMF_CODE.fd",
        "boot.part/opencore.qcow2",
        "installer.part",
        "opencore.qcow2",
        "installer.img",
    ] {
        // A TPM's state is never large.
        let bytes = if name.starts_with("tpm") { 4096 } else { 2 * MIB };
        fs::create_dir_all(folder.join(name).parent().unwrap()).unwrap();
        fs::File::create(folder.join(name)).unwrap().set_len(bytes).unwrap();
    }
    let kept = folder.join(format!("snapshots/{tag}.fd"));
    fs::File::options().write(true).open(kept).unwrap().set_len(2 * MIB).unwrap();
    let left = crate::own_files::begin(&context, &machine, Path::new(&machine.disk), ".part").unwrap();
    fs::File::options().write(true).open(&left.file.path).unwrap().set_len(2 * MIB).unwrap();
    let mac = Machine {
        kind: crate::machine::Kind::Plain,
        vmm_backend: VmmBackend::Qemu,
        opencore: file("opencore.qcow2"),
        iso: file("installer.img"),
        ..machine.clone()
    };
    assert!(mac.macos());
    assert_eq!(
        crate::disk_users::others_in_folder(&context, &mac),
        [left.file.path.clone(), folder.join(format!("snapshots/{tag}.raw"))]
    );
    let android = Machine { opencore: String::new(), android_data: file("opencore.qcow2"), ..mac.clone() };
    assert!(
        !crate::disk_users::others_in_folder(&context, &android).contains(&folder.join("opencore.qcow2"))
    );
    for name in ["opencore.qcow2", "installer.img"] {
        fs::remove_file(folder.join(name)).unwrap();
    }
    assert_eq!(deleted(&context, &machine), "deleted");
    assert!(!folder.exists());
}
