//! Switching a machine's backend with real disks: what the guest has is the same after, the old disk stays
//! until it is asked for, and being cut short anywhere leaves a machine that starts.

use super::*;
use crate::actions::run_task;
use crate::cut::run_cut_at;
use crate::disk_image::hold::tests::RawDiskUser;
use crate::disk_image::qemu_img;
use crate::disk_image::whole::taken_bytes;
use crate::disk_image::whole::tests::{sparse, with_only};
use crate::duplicate::{DUPLICATE_TASK, duplicate};
use crate::export::tests::exported;
use crate::library;
use crate::machine::{ExtraDisk, Kind, sorted_names};
use crate::old_disk::old_disk;
use crate::snapshots::{snapshots_folder, take_snapshot};
use crate::testing::{Scratch, scratch_context, with_native_backend};
use crate::vm_host::stand_in::RecordingHost;
use std::sync::LazyLock;

const MIB: u64 = 1 << 20;
const MOST_POINTS: usize = 60;
static HOST: LazyLock<RecordingHost> = LazyLock::new(RecordingHost::default);

/// The same bytes a guest wrote, as a disk of this format at `path`.
fn disk(path: &Path, format: DiskFormat, byte: u8) {
    let raw = path.with_extension("scratch");
    sparse(&raw, 64, byte);
    match format {
        DiskFormat::Raw => fs::rename(&raw, path).unwrap(),
        DiskFormat::Qcow2 => {
            convert(&raw, DiskFormat::Raw, path).unwrap();
            fs::remove_file(raw).unwrap();
        }
    }
}

/// What a guest reads from a disk.
fn contents(path: &str, format: DiskFormat) -> Vec<u8> {
    if format == DiskFormat::Raw {
        return fs::read(path).unwrap();
    }
    let out = format!("{path}.read");
    qemu_img(&["convert", "-f", "qcow2", "-O", "raw"], &[path.as_ref(), out.as_ref()]).unwrap();
    let read = fs::read(&out).unwrap();
    fs::remove_file(out).unwrap();
    read
}

fn guest_sees(byte: u8) -> Vec<u8> {
    let mut all = vec![0; 64 * MIB as usize];
    all[..65536].fill(byte);
    let end = all.len() - 65536;
    all[end..].fill(byte);
    all
}

/// Raw firmware settings, which begin as a firmware volume does.
fn settings() -> Vec<u8> {
    let mut all = vec![9; 1 << 16];
    all[40..44].copy_from_slice(b"_FVH");
    all
}

/// A Windows machine on QEMU with firmware settings that are a qcow2, as Fedora's are.
fn on_qemu(scratch: &Scratch, context: &Context) -> Machine {
    with_native_backend(scratch, context);
    let folder = context.paths.machines.join("win");
    fs::create_dir_all(folder.join("tpm")).unwrap();
    disk(&folder.join("disk.qcow2"), DiskFormat::Qcow2, 1);
    let raw = scratch.write("vars.raw", settings());
    let vars = folder.join("vars.fd");
    convert(&raw, DiskFormat::Raw, &vars).unwrap();
    fs::write(folder.join("tpm/state"), "tpm then").unwrap();
    let name = |file: &str| folder.join(file).display().to_string();
    let machine = Machine {
        tpm: true,
        nvme: true,
        virtio_net: true,
        ..Machine::new("win", "Win", &name("disk.qcow2"), &name("vars.fd"))
    };
    machine.save(context).unwrap();
    machine
}

fn task<'a>(context: &'a Context, action: &str) -> Task<'a> {
    Task::new(context, &*HOST, action, load(context, "win").unwrap())
}

fn switched(context: &Context, to: VmmBackend) -> Result<Machine> {
    let mut task = task(context, SWITCH_TASK);
    switch(&mut task, to).map(|()| task.machine)
}

/// Whether the machine's settings name disks its backend takes, which are all there and hold `byte`.
fn starts_with(context: &Context, byte: u8) -> Machine {
    let machine = load(context, "win").unwrap();
    assert_eq!(crate::native_limits::disk_problem(&machine), None);
    let format = DiskFormat::of_main(&machine);
    assert!(contents(&machine.disk, format) == guest_sees(byte), "{}", machine.disk);
    if machine.vmm_backend == VmmBackend::Native {
        assert_eq!(fs::read(&machine.vars).unwrap(), settings(), "raw, as the native backend takes them");
    }
    machine
}

/// Back on the disks from before the last switch.
fn gone_back(context: &Context) -> Result<()> {
    let to = old_disk(context, &load(context, "win").unwrap()).unwrap().kept.disk;
    put_back(&mut task(context, PUT_BACK_TASK), &to)
}

/// Has the machine forget what it keeps now.
fn forgotten(task: &mut Task) -> Result<()> {
    let old = old_disk(task.context, &task.machine).unwrap().kept.disk;
    forget_old(task, &[task.machine.disk.clone(), old])
}

/// As a user does who needs what is kept no more.
fn forget_and_delete(context: &Context, machine: &Machine) {
    let files = old_disk(context, machine).unwrap().files(context, machine);
    forgotten(&mut task(context, FORGET_TASK)).unwrap();
    for (file, _) in files {
        fs::remove_file(file).unwrap();
    }
}

fn left_unfinished(context: &Context) -> Vec<String> {
    let names = sorted_names(&context.paths.machines.join("win"));
    names
        .into_iter()
        .filter(|name| {
            [".part", ".new"].iter().any(|end| name.ends_with(end)) || name.starts_with("unfinished")
        })
        .collect()
}

#[test]
fn a_machine_goes_there_and_back_with_all_the_guest_has() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    assert_eq!(starts_with(&context, 1), native);
    assert!(native.disk.ends_with("/win/disk.raw") && native.owns_files(&context));
    assert!(taken_bytes(Path::new(&native.disk)).unwrap() < 8 * MIB, "its holes are holes");
    assert_eq!((native.mac.as_str(), native.nvme, native.tpm), (before.mac.as_str(), true, true));
    assert_eq!(fs::read_to_string(native.tpm_folder(&context).join("state")).unwrap(), "tpm then");
    assert!(left_unfinished(&context).is_empty());
    let old = old_disk(&context, &native).unwrap();
    assert_eq!(old.kept.disk, before.disk);
    assert!(contents(&before.disk, DiskFormat::Qcow2) == guest_sees(1));
    let refused = switched(&context, VmmBackend::Qemu).unwrap_err().0;
    assert!(refused.contains("still kept from before the last switch"), "{refused}");
    let files: Vec<String> = old.files(&context, &native).into_iter().map(|(file, _)| file).collect();
    assert_eq!(files, [before.disk.as_str()]);
    let mut forgetting = task(&context, FORGET_TASK);
    forgotten(&mut forgetting).unwrap();
    assert_eq!((forgetting.error.as_str(), old_disk(&context, &native)), ("", None));
    assert!(contents(&before.disk, DiskFormat::Qcow2) == guest_sees(1), "it is the user's to delete");
    let names = sorted_names(&native.folder(&context));
    assert_eq!(names, ["disk.qcow2", "disk.raw", "machine.json", "tpm", "vars.fd"]);
    fs::remove_file(&before.disk).unwrap();
    // And back again.
    let back = switched(&context, VmmBackend::Qemu).unwrap();
    assert_eq!(starts_with(&context, 1), back);
    assert_eq!((back.disk.as_str(), back.vmm_backend), (before.disk.as_str(), VmmBackend::Qemu));
    let code = &context.paths.firmware.code_secure;
    assert_eq!(settings_format(code, Path::new(&back.vars)), "raw", "QEMU is told so");
    assert!(switched(&context, VmmBackend::Qemu).unwrap_err().0.contains("runs on the qemu backend already"));
}

#[test]
fn a_switch_cut_short_anywhere_leaves_a_machine_that_starts_and_can_be_switched() {
    for to in [VmmBackend::Native, VmmBackend::Qemu] {
        let mut whole = false;
        let mut switched_when_cut = 0;
        for points in 0..MOST_POINTS {
            let scratch = Scratch::new();
            let context = scratch_context(&scratch);
            on_qemu(&scratch, &context);
            if to == VmmBackend::Qemu {
                let native = switched(&context, VmmBackend::Native).unwrap();
                forget_and_delete(&context, &native);
            }
            let from = load(&context, "win").unwrap();
            let done = run_cut_at(points, || switched(&context, to));
            whole = done.is_some();
            let now = starts_with(&context, 1);
            assert!(Path::new(&from.disk).exists(), "cut at {points}");
            if now.vmm_backend == to {
                switched_when_cut += usize::from(!whole);
                assert_eq!(old_disk(&context, &now).unwrap().kept.disk, from.disk);
            } else {
                assert_eq!(now.disk, from.disk, "cut at {points}");
                assert_eq!(old_disk(&context, &now), None);
                let mut again = task(&context, SWITCH_TASK);
                switch(&mut again, to).unwrap();
                let made = starts_with(&context, 1);
                // One that had its name already is told, as nobody can say whose it is by now.
                let other = if to == VmmBackend::Native { "disk.raw" } else { "disk.qcow2" };
                let left = from.folder(&context).join(other);
                assert_eq!(again.error.contains(other), Path::new(&made.disk) != left && left.exists());
            }
            assert!(left_unfinished(&context).is_empty(), "cut at {points}: {:?}", left_unfinished(&context));
            if whole {
                break;
            }
        }
        assert!(whole && switched_when_cut == 0, "the settings are the last step");
    }
}

#[test]
fn every_disk_a_switch_cut_short_had_written_is_named() {
    let mut most = 0;
    for points in 0..MOST_POINTS {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut machine = on_qemu(&scratch, &context);
        let folder = machine.folder(&context);
        disk(&folder.join("disk-2.qcow2"), DiskFormat::Qcow2, 2);
        machine.extra_disks = vec![ExtraDisk::attached(folder.join("disk-2.qcow2").display().to_string())];
        machine.save(&context).unwrap();
        if run_cut_at(points, || switched(&context, VmmBackend::Native)).is_some() {
            break;
        }
        let left: Vec<PathBuf> = ["disk.raw", "disk-2.raw"]
            .map(|name| folder.join(name))
            .into_iter()
            .filter(|disk| disk.exists())
            .collect();
        let said = old_disk::undo_cut_short(&context, &machine).unwrap().unwrap_or_default();
        assert_eq!(said.is_empty(), left.is_empty(), "cut at {points}: {said}");
        assert!(left.iter().all(|disk| said.contains(&*disk.to_string_lossy())), "cut at {points}: {said}");
        most = most.max(left.len());
    }
    assert_eq!(most, 2, "both were there at some point");
}

/// The start on the new backend failed, or Windows is not right there.
#[test]
fn going_back_to_the_old_disk_is_at_once_and_keeps_the_new_one() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = on_qemu(&scratch, &context);
    let vars = fs::read(&before.vars).unwrap();
    let note = before.folder(&context).join("display.json");
    fs::write(&note, "as on QEMU").unwrap();
    let native = switched(&context, VmmBackend::Native).unwrap();
    // What the failed start left.
    disk(Path::new(&native.disk), DiskFormat::Raw, 2);
    fs::write(native.tpm_folder(&context).join("state"), "tpm later").unwrap();
    fs::write(&note, "as on native").unwrap();
    fs::write(native.folder(&context).join("nvme-refused"), "why").unwrap();
    let mut moved = native.clone();
    (moved.nvme, moved.virtio_disk) = (false, true);
    moved.save_disk_place(&context).unwrap();
    let vm = RawDiskUser::of(Path::new(&native.disk));
    assert!(gone_back(&context).unwrap_err().0.contains("in use"));
    drop(vm);
    gone_back(&context).unwrap();
    let back = starts_with(&context, 1);
    assert_eq!(back, before);
    assert_eq!(fs::read(&back.vars).unwrap(), vars);
    assert_eq!(fs::read_to_string(back.tpm_folder(&context).join("state")).unwrap(), "tpm then");
    assert_eq!(fs::read_to_string(&note).unwrap(), "as on QEMU");
    assert!(!back.folder(&context).join("nvme-refused").exists());
    // The one with what was done since is what is kept now, and it can be gone back to as well.
    let old = old_disk(&context, &back).unwrap();
    assert_eq!(old.kept.disk, native.disk);
    gone_back(&context).unwrap();
    let again = load(&context, "win").unwrap();
    assert!(again.vmm_backend == VmmBackend::Native && again.virtio_disk && !again.nvme);
    assert!(contents(&again.disk, DiskFormat::Raw) == guest_sees(2));
    assert_eq!(fs::read_to_string(again.tpm_folder(&context).join("state")).unwrap(), "tpm later");
}

#[test]
fn going_back_cut_short_anywhere_is_finished_by_the_next_task() {
    let (mut whole, mut finished) = (false, 0);
    for points in 0..MOST_POINTS {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let before = on_qemu(&scratch, &context);
        let native = switched(&context, VmmBackend::Native).unwrap();
        fs::write(native.tpm_folder(&context).join("state"), "tpm later").unwrap();
        let done = run_cut_at(points, || gone_back(&context));
        whole = done.is_some();
        // Refused, and before that it finishes what was begun.
        let _ = run_task(&context, &*HOST, "grow", "win", &["0".into()]);
        let now = starts_with(&context, 1);
        let (disk, tpm) = if now.vmm_backend == VmmBackend::Native {
            (&native.disk, "tpm later")
        } else {
            finished += usize::from(!whole);
            (&before.disk, "tpm then")
        };
        assert_eq!(&now.disk, disk);
        assert_eq!(
            fs::read_to_string(now.tpm_folder(&context).join("state")).unwrap(),
            tpm,
            "cut at {points}"
        );
        assert!(old_disk(&context, &now).is_some(), "cut at {points}");
        assert!(left_unfinished(&context).is_empty(), "cut at {points}: {:?}", left_unfinished(&context));
        assert!(Path::new(&native.disk).exists() && Path::new(&before.disk).exists());
        if whole {
            assert_eq!(now, before);
            break;
        }
    }
    assert!(whole && finished > 3, "{finished}");
}

#[test]
fn what_would_be_lost_or_not_start_is_refused_and_nothing_changes() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    let folder = machine.folder(&context);
    let before = (sorted_names(&folder), fs::read(&machine.disk).unwrap());
    let refused = |why: &str| {
        let said = switched(&context, VmmBackend::Native).unwrap_err().0;
        assert!(said.contains(why), "{why}: {said}");
        assert_eq!(load(&context, "win").unwrap().vmm_backend, VmmBackend::Qemu);
    };
    with_only(0.0, || refused("The switch needs 1 GiB free in"));
    assert_eq!((sorted_names(&folder), fs::read(&machine.disk).unwrap()), before);
    // Snapshots, also ones Guesthouse didn't make.
    let snapshot = |word: &str| {
        qemu_img(&["snapshot", word, "by-hand"], &[machine.disk.as_ref()]).unwrap();
    };
    snapshot("-c");
    refused("has 1 snapshot, which would be lost. Delete it first");
    snapshot("-d");
    for due in ["nvme-trial", "virtio-disk-trial", "virtio-scratch.img"] {
        fs::write(folder.join(due), "").unwrap();
        refused("it has not started from there yet");
        fs::remove_file(folder.join(due)).unwrap();
    }
    // A guest that starts only with its folder, where the backend has no helper to bring it there.
    let share = scratch.path("shared").display().to_string();
    Machine { kind: Kind::Plain, share: share.clone(), ..machine.clone() }.save(&context).unwrap();
    refused("can't give this guest its shared folder");
    // Its first start on QEMU moves its card, and the native backend has none it knows before.
    Machine { virtio_net: false, ..machine.clone() }.save_disk_place(&context).unwrap();
    refused("which moves it to the virtio network card");
    machine.save_disk_place(&context).unwrap();
    let vm = RawDiskUser::of_qcow2(Path::new(&machine.disk));
    refused("in use");
    drop(vm);
    Machine { installing: true, ..machine.clone() }.save(&context).unwrap();
    refused("not finished installing");
    Machine { kind: Kind::Plain, opencore: "/m/oc.qcow2".into(), ..machine.clone() }.save(&context).unwrap();
    refused("runs no macOS");
    machine.save(&context).unwrap();
    // A header that names a file the settings don't, which qemu-img would open.
    let secret = scratch.write("secret.img", vec![1; 1 << 16]);
    let whole = fs::read(&machine.disk).unwrap();
    fs::remove_file(&machine.disk).unwrap();
    let words = ["create", "-q", "-f", "qcow2", "-F", "raw", "-b", secret.to_str().unwrap()];
    qemu_img(&words, &[machine.disk.as_ref()]).unwrap();
    refused("The machine was not switched, as its disk is built on");
    fs::write(&machine.disk, whole).unwrap();
    fs::remove_file(context.paths.binaries.join("guesthouse-vmm")).unwrap();
    refused("guesthouse-vmm was not found");
    assert!(left_unfinished(&context).is_empty());
}

#[test]
fn a_raw_disk_with_snapshots_stays_where_it_is() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    take_snapshot(&mut task(&context, "take_snapshot"), "Mine").unwrap();
    forget_and_delete(&context, &native);
    assert!(switched(&context, VmmBackend::Qemu).unwrap_err().0.contains("has 1 snapshot"));
    starts_with(&context, 1);
}

/// As one Guesthouse took before the start that failed there.
#[test]
fn a_snapshot_goes_along_with_the_disk_that_is_kept_and_stays_with_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    take_snapshot(&mut task(&context, "take_snapshot"), "There").unwrap();
    gone_back(&context).unwrap();
    let back = starts_with(&context, 1);
    let names = |machine: &Machine| -> Vec<String> {
        crate::snapshots::list_snapshots(&context, machine).into_iter().map(|kept| kept.name).collect()
    };
    assert!(names(&back).is_empty(), "it is none of this disk's");
    let files = old_disk(&context, &back).unwrap().files(&context, &back);
    assert!(files.len() == 2 && files[1].0.ends_with(".raw"), "and named with what is kept: {files:?}");
    take_snapshot(&mut task(&context, "take_snapshot"), "Here").unwrap();
    gone_back(&context).unwrap();
    assert_eq!(names(&load(&context, "win").unwrap()), ["There"]);
    gone_back(&context).unwrap();
    forgotten(&mut task(&context, FORGET_TASK)).unwrap();
    let back = load(&context, "win").unwrap();
    assert_eq!(names(&back), ["Here"]);
    assert!(files.iter().all(|(file, _)| Path::new(file).exists()) && Path::new(&native.disk).exists());
    // The next raw disk would have the first one's snapshot.
    crate::snapshots::delete_snapshot(
        &mut task(&context, "delete_snapshot"),
        &crate::snapshots::list_snapshots(&context, &back)[0].tag,
    )
    .unwrap();
    let refused = switched(&context, VmmBackend::Native).unwrap_err().0;
    assert!(refused.contains(&files[1].0), "{refused}");
    fs::remove_file(&files[1].0).unwrap();
    switched(&context, VmmBackend::Native).unwrap();
}

/// Its driver loads at boot only for the virtio disk it has met, which the other backend's is not. The way
/// there is a start from NVMe where it is, which [`crate::actions`]' move to NVMe has tests for.
#[test]
fn a_windows_on_virtio_is_told_to_leave_it_first_and_switched_once_it_has_started_from_nvme() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { virtio_disk: true, ..on_qemu(&scratch, &context) };
    machine.save_disk_place(&context).unwrap();
    let refused = switched(&context, VmmBackend::Native).unwrap_err().0;
    assert!(refused.contains("guesthouse-vm set win virtio-disk off, then start"), "{refused}");
    assert_eq!(load(&context, "win").unwrap(), machine);
    // As its next start leaves it, and then as that start is over.
    crate::actions::leave_virtio(&context, &machine).unwrap();
    let on_nvme = Machine { virtio_disk: false, ..machine };
    on_nvme.save_disk_place(&context).unwrap();
    crate::actions::leave_virtio(&context, &on_nvme).unwrap();
    let [trial, _] = nvme_state_files(&context, &on_nvme);
    fs::write(&trial, "").unwrap();
    assert!(switched(&context, VmmBackend::Native).unwrap_err().0.contains("has not started from there yet"));
    fs::remove_file(trial).unwrap();
    let native = switched(&context, VmmBackend::Native).unwrap();
    assert!(native.nvme && !native.virtio_disk);
    // It knows QEMU's virtio disk, so it is kept off the native backend's and let back on QEMU's.
    let [_, off_virtio] = virtio_disk_state_files(&context, &native);
    assert!(off_virtio.exists());
    forget_and_delete(&context, &native);
    switched(&context, VmmBackend::Qemu).unwrap();
    assert!(!off_virtio.exists());
}

/// The disk is outside the folder behind a link, there are extra disks, and one belongs to another machine
/// too.
#[test]
fn disks_elsewhere_are_written_beside_what_they_are_and_all_stay() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    let real = scratch.path("big drive/system.qcow2");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::rename(&machine.disk, &real).unwrap();
    let link = scratch.path("system-link.qcow2");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let shared = scratch.path("big drive/data.qcow2");
    disk(&shared, DiskFormat::Qcow2, 5);
    let name = |path: &Path| path.display().to_string();
    let extra_disks = vec![ExtraDisk::attached(name(&shared))];
    let machine = Machine { disk: name(&link), extra_disks: extra_disks.clone(), ..machine };
    machine.save(&context).unwrap();
    let other = Machine { id: "other".into(), name: "Other".into(), disk: name(&shared), ..machine.clone() };
    Machine { extra_disks: Vec::new(), ..other }.save(&context).unwrap();
    // Somebody's file has the name the new disk would get.
    let theirs = scratch.write("big drive/system.raw", "somebody's");
    let native = switched(&context, VmmBackend::Native).unwrap();
    assert_eq!(native.disk, name(&scratch.path("big drive/system-2.raw")));
    assert_eq!(native.extra_disks, [ExtraDisk::attached(name(&scratch.path("big drive/data.raw")))]);
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "somebody's");
    starts_with(&context, 1);
    assert!(contents(&native.extra_disks[0].path, DiskFormat::Raw) == guest_sees(5));
    forgotten(&mut task(&context, FORGET_TASK)).unwrap();
    assert!(real.exists() && link.exists() && shared.exists());
}

#[test]
fn a_copy_and_an_export_leave_the_old_disk_out_and_a_machine_is_not_deleted_with_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    let mut copying = task(&context, DUPLICATE_TASK);
    duplicate(&mut copying, "Copy", false, false).unwrap();
    let copy = load(&context, "copy").unwrap();
    let names = sorted_names(&copy.folder(&context));
    assert!(names.contains(&"disk.raw".to_owned()), "{names:?}");
    assert!(!names.iter().any(|name| name.contains("qcow2") || name.contains("old-disk")), "{names:?}");
    let file = scratch.path("out.guesthouse");
    exported(&context, &native, &file).unwrap();
    assert!(fs::metadata(&file).unwrap().len() < 2 * MIB, "neither the old disk nor any hole");
    let refused = library::delete(&context, &native).unwrap_err().0;
    assert!(refused.contains(&before.disk) && !refused.contains("disk.raw"), "{refused}");
    // As long as it is there, whether the machine knows it or not. A real one is large.
    fs::File::options().write(true).open(&before.disk).unwrap().set_len(2 * MIB).unwrap();
    forgotten(&mut task(&context, FORGET_TASK)).unwrap();
    assert_eq!(library::delete(&context, &native).unwrap_err().0, refused);
    fs::rename(&before.disk, scratch.path("mine.qcow2")).unwrap();
    library::delete(&context, &native).unwrap();
    assert!(!native.folder(&context).exists());
}

/// Its firmware settings are what no firmware has, which comes out once the disks are written.
#[test]
fn a_switch_that_fails_late_takes_only_what_it_made() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    let before = sorted_names(&machine.folder(&context));
    fs::remove_file(&machine.vars).unwrap();
    disk(Path::new(&machine.vars), DiskFormat::Qcow2, 3);
    assert!(switched(&context, VmmBackend::Native).unwrap_err().0.contains("far larger"));
    assert_eq!(sorted_names(&machine.folder(&context)), before);
    assert_eq!(starts_with(&context, 1), machine);
    let on_a_drive = Machine { vmm_backend: VmmBackend::Native, disk: "/dev/null".into(), ..machine.clone() };
    on_a_drive.save(&context).unwrap();
    assert!(switched(&context, VmmBackend::Qemu).unwrap_err().0.contains("/dev/null is no file"));
}

/// Its settings were changed by hand, as they had to be before there was a switch.
#[test]
fn a_machine_moved_by_hand_gets_the_disk_its_backend_takes() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    Machine { vmm_backend: VmmBackend::Native, ..machine.clone() }.save(&context).unwrap();
    let said = crate::native_limits::disk_problem(&load(&context, "win").unwrap()).unwrap();
    assert!(said.contains("set win backend native"), "{said}");
    let native = switched(&context, VmmBackend::Native).unwrap();
    assert_eq!(starts_with(&context, 1), native);
    // A raw disk that was only named: nothing is written again, and nothing is kept.
    fs::remove_dir_all(native.folder(&context).join("old-disk")).unwrap();
    Machine { vmm_backend: VmmBackend::Auto, disk: machine.disk.clone(), ..native.clone() }
        .save(&context)
        .unwrap();
    let on_qemu = switched(&context, VmmBackend::Qemu).unwrap();
    assert_eq!((on_qemu.vmm_backend, on_qemu.disk), (VmmBackend::Qemu, machine.disk));
    assert_eq!(old_disk(&context, &load(&context, "win").unwrap()), None);
}

/// As settings changed by hand can say. What is kept would share a disk with the machine, so deleting it
/// would take the running disk's snapshots, and going back would find that disk held by itself.
#[test]
fn a_machine_with_disks_of_both_formats_is_not_switched_until_the_odd_ones_are_detached() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    let odd = scratch.path("data.qcow2");
    disk(&odd, DiskFormat::Qcow2, 5);
    fs::remove_dir_all(native.folder(&context).join("old-disk")).unwrap();
    let extra_disks = vec![ExtraDisk::attached(odd.display().to_string())];
    Machine { extra_disks, ..native.clone() }.save(&context).unwrap();
    take_snapshot(&mut task(&context, "take_snapshot"), "Mine").unwrap();
    let snapshots = sorted_names(&snapshots_folder(&context, &machine));
    let refused = switched(&context, VmmBackend::Native).unwrap_err().0;
    assert!(refused.contains("Some of its disks are qcow2 and some are raw"), "{refused}");
    assert_eq!(sorted_names(&snapshots_folder(&context, &machine)), snapshots);
    let mut now = load(&context, "win").unwrap();
    crate::extra_disks::remove_virtual_disk(&context, &mut now, odd.to_str().unwrap(), false).unwrap();
    assert!(
        switched(&context, VmmBackend::Native).unwrap_err().0.contains("runs on the native backend already")
    );
    starts_with(&context, 1);
}

#[test]
fn a_windows_that_goes_without_its_shared_folder_is_told_so_at_the_switch() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    Machine { share: scratch.path("shared").display().to_string(), ..machine }.save(&context).unwrap();
    let mut task = task(&context, SWITCH_TASK);
    switch(&mut task, VmmBackend::Native).unwrap();
    assert!(task.error.contains("can't give this guest its shared folder"), "{}", task.error);
    starts_with(&context, 1);
}

/// Somebody put a disk of theirs in a folder of this app's. Whatever was cut short goes on, and it stays.
#[test]
fn a_file_of_somebodys_in_the_folders_of_a_switch_stays_and_holds_no_start_up() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    let folder = native.folder(&context);
    let mine = folder.join("old-disk/tpm/mine.raw");
    fs::write(&mine, "mine").unwrap();
    let mut going = task(&context, PUT_BACK_TASK);
    let to = old_disk(&context, &native).unwrap().kept.disk;
    put_back(&mut going, &to).unwrap();
    assert!(going.error.contains("old-disk is not all Guesthouse's"), "{}", going.error);
    // It is back, and what is kept is known. Every task says so, and none is held up.
    let back = starts_with(&context, 1);
    assert_eq!((&back.disk, &old_disk(&context, &back).unwrap().kept.disk), (&to, &native.disk));
    let growing = run_task(&context, &*HOST, "grow", "win", &["1".into()]);
    assert_eq!(growing, Ok(()));
    // Nor is what is kept given up for another going back, or forgotten: the new folder is all there is of it.
    assert!(gone_back(&context).unwrap_err().0.contains("not all Guesthouse's"));
    assert!(forgotten(&mut task(&context, FORGET_TASK)).unwrap_err().0.contains("not finished yet"));
    assert!(folder.join("old-disk.new/vars.fd").exists());
    assert_eq!(fs::read_to_string(&mine).unwrap(), "mine");
    fs::rename(&mine, scratch.path("mine.raw")).unwrap();
    fs::remove_dir_all(folder.join("old-disk")).unwrap();
    gone_back(&context).unwrap_err();
    let _ = run_task(&context, &*HOST, "grow", "win", &["0".into()]);
    assert!(!folder.join("old-disk.new").exists());
    gone_back(&context).unwrap();
    assert_eq!(load(&context, "win").unwrap().disk, native.disk);
    // One left by a switch or a going back that ended early.
    let new = folder.join("old-disk.new");
    fs::create_dir(&new).unwrap();
    fs::write(new.join("mine.raw"), "mine").unwrap();
    fs::write(new.join("vars.fd"), "a copy").unwrap();
    let said = old_disk::undo_cut_short(&context, &load(&context, "win").unwrap()).unwrap().unwrap();
    assert!(said.contains("old-disk.new is not all Guesthouse's") && !new.join("vars.fd").exists(), "{said}");
    assert_eq!(fs::read_to_string(new.join("mine.raw")).unwrap(), "mine");
}

/// A link in one of those folders leads to what somebody else has.
#[test]
fn nothing_is_taken_out_of_a_folder_through_a_link() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    let tpm = native.folder(&context).join("old-disk/tpm");
    let elsewhere = scratch.path("elsewhere");
    fs::rename(&tpm, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &tpm).unwrap();
    // The folder itself as one, under either name.
    let (folder, away) = (native.folder(&context), scratch.path("away"));
    for name in ["old-disk", "old-disk.new"] {
        fs::rename(folder.join("old-disk"), &away).unwrap();
        std::os::unix::fs::symlink(&away, folder.join(name)).unwrap();
        assert_eq!(old_disk(&context, &native), None);
        old_disk::undo_cut_short(&context, &native).unwrap();
        assert!(switched(&context, VmmBackend::Qemu).unwrap_err().0.contains(name));
        assert!(away.join("record.json").exists() && away.join("vars.fd").exists(), "{name}");
        fs::remove_file(folder.join(name)).unwrap();
        fs::rename(&away, folder.join("old-disk")).unwrap();
    }
    let record = fs::read_to_string(native.folder(&context).join("old-disk/record.json")).unwrap();
    let mut forgetting = task(&context, FORGET_TASK);
    forgotten(&mut forgetting).unwrap();
    assert!(forgetting.error.contains("not all Guesthouse's") && elsewhere.join("state").exists());
    // Nor anything a record names outside of it.
    let (file, theirs) = (native.folder(&context).join("old-disk/record.json"), scratch.write("theirs", "x"));
    let mut forged: serde_json::Value = serde_json::from_str(&record).unwrap();
    forged["copied"] = serde_json::json!([theirs, "../machine.json"]);
    fs::write(&file, forged.to_string()).unwrap();
    forgotten(&mut task(&context, FORGET_TASK)).unwrap();
    assert!(theirs.exists() && native.folder(&context).join("machine.json").exists());
}

#[test]
fn going_back_to_what_the_settings_of_today_do_not_go_with_is_refused_before_anything_changes() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    let extra = scratch.path("data.qcow2");
    disk(&extra, DiskFormat::Qcow2, 5);
    let extra_disks = vec![ExtraDisk::attached(extra.display().to_string())];
    Machine { extra_disks, ..machine }.save(&context).unwrap();
    let native = switched(&context, VmmBackend::Native).unwrap();
    // Taken off, and as many drives added as a machine can have.
    let drives = (0..crate::machine::MAX_DRIVES).map(|at| crate::machine::Drive::new(format!("usb-{at}")));
    let full = Machine { extra_disks: Vec::new(), drives: drives.collect(), ..native };
    full.save(&context).unwrap();
    assert!(gone_back(&context).unwrap_err().0.contains("drives at most"));
    assert_eq!(run_task(&context, &*HOST, "grow", "win", &["1".into()]), Ok(()), "nothing holds a task up");
    assert_eq!(load(&context, "win").unwrap(), full);
    assert!(old_disk(&context, &full).is_some());
}

/// Whoever asked for it can't tell how far it came, and asks again.
#[test]
fn going_back_asked_for_again_after_a_cut_goes_there_and_not_forth_again() {
    let mut finished = 0;
    for points in 0..MOST_POINTS {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let before = on_qemu(&scratch, &context);
        switched(&context, VmmBackend::Native).unwrap();
        let cut = run_cut_at(points, || gone_back(&context)).is_none();
        let now = load(&context, "win").unwrap();
        // As the command line has it: where one is on its way to, or else what is kept.
        let kept = || old_disk(&context, &now).unwrap().kept;
        let to = old_disk::going_to(&context, &now).map_or_else(|| kept().disk, |to| to.disk);
        if !cut {
            break;
        }
        // Once all of it is done it is another going back, as nothing says that this one was cut short.
        if to == before.disk {
            run_task(&context, &*HOST, PUT_BACK_TASK, "win", &[to]).unwrap();
            assert_eq!(starts_with(&context, 1).disk, before.disk, "cut at {points}");
            finished += 1;
        } else {
            assert_eq!(now.disk, before.disk);
        }
    }
    assert!(finished > 5, "{finished}");
}

/// Somebody else went back between the look at what is kept and the task.
#[test]
fn only_what_the_user_was_shown_is_forgotten() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    gone_back(&context).unwrap();
    let shown = [native.disk.clone(), before.disk.clone()];
    let said = forget_old(&mut task(&context, FORGET_TASK), &shown).unwrap_err().0;
    assert!(said.contains("has changed since"), "{said}");
    assert_eq!(old_disk(&context, &before).unwrap().kept.disk, native.disk);
}

#[test]
fn going_back_without_all_that_goes_with_the_disk_is_refused_before_anything_changes() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    fs::write(machine.folder(&context).join("display.json"), "as on QEMU").unwrap();
    let native = switched(&context, VmmBackend::Native).unwrap();
    let folder = native.folder(&context);
    for name in ["vars.fd", "tpm/state", "state/display.json", "place.json"] {
        let (file, away) = (folder.join("old-disk").join(name), scratch.path("away"));
        fs::rename(&file, &away).unwrap();
        gone_back(&context).unwrap_err();
        // Nothing holds the next task up, and the machine is as it was.
        assert_eq!(run_task(&context, &*HOST, "grow", "win", &["1".into()]), Ok(()), "{name}");
        assert_eq!(load(&context, "win").unwrap(), native, "{name}");
        fs::rename(&away, &file).unwrap();
        fs::File::options().write(true).open(&native.disk).unwrap().set_len(64 * MIB).unwrap();
    }
    gone_back(&context).unwrap();
}
