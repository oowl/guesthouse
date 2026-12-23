use super::*;
use crate::disk_image::backing::{BackingFile, found_chain};
use crate::disk_image::disk_info;
use crate::disk_image::hold::tests::RawDiskUser;
use crate::library::{NewMachine, create};
use crate::machine::{Drive, ExtraDisk, Kind, load, load_all};
use crate::processes::stand_in::fake_process;
use crate::remote_access::Access;
use crate::remote_view;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::token_change::next_token_file;
use crate::vm_host::stand_in::RecordingHost;
use guesthouse_remote_view_core::switch::SWITCH_FILE;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, Stdio};

fn qemu_io(disk: &str, command: &str) -> bool {
    let done = Command::new("qemu-io").args(["-f", "qcow2", "-c", command, disk]).output().unwrap();
    done.status.success() && !String::from_utf8_lossy(&done.stdout).contains("Pattern verification failed")
}

fn fill(disk: &str, byte: u8) {
    assert!(qemu_io(disk, &format!("write -P {byte} 0 64k")));
}

fn holds(disk: &str, byte: u8) -> bool {
    qemu_io(disk, &format!("read -P {byte} 0 64k"))
}

fn new_plain(scratch: &Scratch, name: &str, disk_place: &str) -> NewMachine {
    NewMachine {
        name: name.into(),
        iso: scratch.write("linux.iso", "disc").display().to_string(),
        kind: Kind::Plain,
        windows_disc: true,
        cores: 1,
        ram_gib: 1,
        disk_gib: 1,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: disk_place.into(),
        gpu_maker: None,
        access: Access::NEW,
    }
}

fn copy_called(context: &Context, source: &Machine, name: &str) -> Result<Machine> {
    let host = RecordingHost::default();
    let mut task = Task::new(context, &host, DUPLICATE_TASK, source.clone());
    let before = sorted_names(&context.paths.machines);
    duplicate(&mut task, name, false, false)?;
    let made = sorted_names(&context.paths.machines).into_iter().find(|id| !before.contains(id));
    load(context, &made.expect("a new machine"))
}

#[test]
fn a_copy_keeps_what_the_guest_relies_on_and_gets_its_own_identity() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut source = create(&context, &new_plain(&scratch, "Lab", "")).unwrap();
    source.drives = vec![Drive::new("usb-Some_Stick")];
    source.start_with_pc = true;
    source.save(&context).unwrap();
    fill(&source.disk, 0x11);
    let snapshot =
        Command::new("qemu-img").args(["snapshot", "-c", "guesthouse-1", &source.disk]).status().unwrap();
    assert!(snapshot.success());
    let folder = source.folder(&context);
    scratch.write(&format!("{}/tpm/tpm2-00.permall", folder.display()), "sealed");
    scratch.write(&format!("{}/snapshots/guesthouse-1.fd", folder.display()), "firmware then");
    scratch.write(&format!("{}/snapshots/guesthouse-1.json", folder.display()), r#"{"name": "Then"}"#);
    scratch.write(&format!("{}/answer.iso", folder.display()), "the install's");
    for secret in ["guest.token", "windows-password"] {
        let path = scratch.write(&format!("{}/{secret}", folder.display()), "secret\n");
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let copy = copy_called(&context, &source, "Lab Copy").unwrap();
    assert_eq!((copy.id.as_str(), copy.name.as_str()), ("lab-copy", "Lab Copy"));
    assert_ne!(copy.mac, source.mac);
    assert!(copy.drives.is_empty() && !copy.start_with_pc, "{copy:?}");
    assert!(copy.owns_files(&context));
    assert_eq!((copy.cores, copy.tpm, copy.iso.as_str()), (source.cores, source.tpm, source.iso.as_str()));
    let new = copy.folder(&context);
    assert_eq!(fs::read_to_string(new.join("tpm/tpm2-00.permall")).unwrap(), "sealed");
    assert_eq!(fs::read_to_string(new.join("snapshots/guesthouse-1.fd")).unwrap(), "firmware then");
    assert_eq!(fs::read(&copy.vars).unwrap(), fs::read(&source.vars).unwrap());
    assert!(!new.join("answer.iso").exists());
    assert_eq!(fs::metadata(new.join("windows-password")).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(copy.token_file(&context)).unwrap(), "secret\n", "its disk knows this one");
    let (copy_next, source_next) = (next_token_file(&context, &copy), next_token_file(&context, &source));
    assert!(copy_next.exists() && source_next.exists());
    assert_ne!(fs::read(&copy_next).unwrap(), fs::read(&source_next).unwrap(), "each has one of its own");
    for next in [&copy_next, &source_next] {
        assert!(!crate::settings::with_suffix(next, ".again").exists(), "one change each is enough");
    }
    assert!(disk_info(&copy.disk, DiskFormat::Qcow2).unwrap()["snapshots"][0]["name"] == "guesthouse-1");
    assert!(holds(&copy.disk, 0x11));
    fill(&copy.disk, 0x22);
    assert!(holds(&source.disk, 0x11), "the copy's disk is its own");
    assert!(!staging_root(&context).exists());
    assert_eq!(load_all(&context).0.len(), 2);
}

#[test]
fn a_disk_on_another_drive_is_copied_beside_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let other = scratch.path("other-drive");
    fs::create_dir_all(&other).unwrap();
    let source = create(&context, &new_plain(&scratch, "Far", &other.display().to_string())).unwrap();
    let copy = copy_called(&context, &source, "Far Copy").unwrap();
    assert_eq!(Path::new(&copy.disk), other.join("far-copy/disk.qcow2"));
    assert_eq!(Path::new(&copy.disk_folder), other.join("far-copy"));
    assert!(Path::new(&copy.vars).starts_with(copy.folder(&context)) && copy.owns_files(&context));
    assert_eq!(sorted_names(&other), ["far", "far-copy"]);
}

/// A machine with its disk on another drive, a second disk in its own folder, one beside the first, where
/// a new one goes, and one the user has elsewhere.
fn with_disks_all_over(scratch: &Scratch, context: &Context) -> Machine {
    let other = scratch.path("other-drive");
    fs::create_dir_all(&other).unwrap();
    let mut source = create(context, &new_plain(scratch, "Far", &other.display().to_string())).unwrap();
    let near = source.folder(context);
    crate::extra_disks::add_virtual_disk(context, &mut source, 1, None).unwrap();
    for folder in [near.as_path(), scratch.root()] {
        crate::extra_disks::add_virtual_disk(context, &mut source, 1, Some(folder)).unwrap();
    }
    for (disk, byte) in source.extra_disks.iter().zip([0x22, 0x33, 0x44]) {
        fill(&disk.path, byte);
    }
    source
}

#[test]
fn every_disk_in_the_machines_own_folders_is_copied_and_any_other_is_named() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = with_disks_all_over(&scratch, &context);
    let paths: Vec<&str> = source.extra_disks.iter().map(|disk| disk.path.as_str()).collect();
    assert!(Path::new(paths[0]).starts_with(&source.disk_folder), "{paths:?}");
    let plan = plan_duplicate(&context, &source, "Far Copy", false).unwrap();
    let own = [&source.disk, paths[0], paths[1]].map(taken_gib);
    assert!((plan.disk_gib - own.iter().sum::<f64>()).abs() < 1e-9 && own[1] > 0.0, "all it copies counts");
    assert_eq!(plan.disks_left_out, [paths[2]]);
    assert!(
        plan.cost_text()
            .contains(&format!("Not copied, as they are outside the machine's folders: {}.", paths[2]))
    );

    let vm = RawDiskUser::of(Path::new(paths[0]));
    assert_eq!(copy_called(&context, &source, "Far Copy").unwrap_err().0, DISK_IN_USE);
    drop(vm);
    let copy = copy_called(&context, &source, "Far Copy").unwrap();
    let copied: Vec<&str> = copy.extra_disks.iter().map(|disk| disk.path.as_str()).collect();
    assert_eq!(copied.len(), 2);
    assert_eq!(Path::new(copied[0]), Path::new(&copy.disk_folder).join("disk-2.qcow2"));
    assert!(Path::new(copied[1]).starts_with(copy.folder(&context)));
    assert!(holds(copied[0], 0x22) && holds(copied[1], 0x33));
    fill(copied[0], 0x55);
    assert!(holds(paths[0], 0x22), "the copy's is its own");

    // A disk that is gone is said to be, and nothing is left on the other drive.
    fs::remove_file(paths[0]).unwrap();
    assert!(copy_called(&context, &source, "Again").unwrap_err().0.contains("disk-2.qcow2 is missing"));
    assert_eq!(sorted_names(&scratch.path("other-drive")), ["far", "far-copy"]);
}

#[test]
fn a_copy_deleted_once_it_has_run_takes_no_disk_but_its_own_from_the_other_drive() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = with_disks_all_over(&scratch, &context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, DUPLICATE_TASK, source.clone());
    duplicate(&mut task, "Once", true, true).unwrap();
    let mut copy = load(&context, "once").unwrap();
    // The user moves a disk of the original's there, and attaches it.
    let moved = Path::new(&copy.disk_folder).join("photos.qcow2").display().to_string();
    fs::copy(&source.extra_disks[2].path, &moved).unwrap();
    crate::extra_disks::attach_virtual_disk(&context, &mut copy, &moved).unwrap();
    crate::throwaway::note_started(&context, &copy);
    let gone = crate::throwaway::delete_finished(&context);
    let far = Path::new(&copy.disk_folder).join("disk-2.qcow2").display().to_string();
    let said = gone[0].left.as_ref().expect("nobody else would say what is still there");
    assert!(gone[0].id == "once" && said.contains(&moved) && said.contains(&far), "{said}");
    assert!(holds(&moved, 0x44) && !Path::new(&copy.disk).exists() && !copy.folder(&context).exists());
    assert_eq!(sorted_names(Path::new(&copy.disk_folder)), ["disk-2.qcow2", "photos.qcow2"]);
    assert!(crate::log::read_log(&context).contains(&format!("its disk {moved} was kept")));
    assert!(source.extra_disks.iter().all(|disk| Path::new(&disk.path).exists()));
}

#[test]
fn a_machine_that_does_not_own_its_disk_makes_one_that_does() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let disk = context.paths.store.join("disk/win.qcow2");
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    assert!(
        Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .arg(&disk)
            .arg("1G")
            .status()
            .unwrap()
            .success()
    );
    scratch.write("home/.local/share/guesthouse/disk/vars.fd", "settings");
    let imported = crate::library::import_existing(&context).unwrap().unwrap();
    let copy = copy_called(&context, &imported, "Win Copy").unwrap();
    assert!(!imported.owns_files(&context) && copy.owns_files(&context));
    assert_eq!(Path::new(&copy.disk), copy.folder(&context).join(DISK_FILE));
    assert_eq!(fs::read_to_string(&copy.vars).unwrap(), "settings");
}

/// A raw disk of 1 GiB, nearly all of it holes, that its guest made begin as a qcow2 built on a file of
/// the user's.
fn raw_disk(disk: &Path) {
    use std::os::unix::fs::FileExt;
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    let file = File::create(disk).unwrap();
    file.set_len(GIB).unwrap();
    let mut header = vec![0; 1 << 20];
    header[..4].copy_from_slice(b"QFI\xfb");
    header[7] = 3;
    // Where the backing file's name is, how long it is, and the name.
    header[14] = 2;
    header[19] = 11;
    header[512..523].copy_from_slice(b"/etc/passwd");
    file.write_all_at(&header, 0).unwrap();
    file.write_all_at(&[0x33; 4096], GIB / 2).unwrap();
}

#[test]
fn a_raw_disk_is_copied_as_it_is_with_its_holes() {
    use std::os::unix::fs::FileExt;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let made = create(&context, &new_plain(&scratch, "Native", "")).unwrap();
    // The disk it had on QEMU stays in its folder, which a copy has no use for.
    let old = PathBuf::from(&made.disk);
    let source = Machine {
        disk: made.folder(&context).join("disk.raw").display().to_string(),
        vmm_backend: crate::vmm_backend::VmmBackend::Native,
        ..made
    };
    raw_disk(Path::new(&source.disk));
    source.save(&context).unwrap();
    let copy = copy_called(&context, &source, "Native Copy").unwrap();
    assert_eq!(Path::new(&copy.disk), copy.folder(&context).join("disk.raw"));
    assert_eq!(copy.vmm_backend, source.vmm_backend);
    assert!(old.exists() && !copy.folder(&context).join(DISK_FILE).exists());
    let (from, to) = (File::open(&source.disk).unwrap(), File::open(&copy.disk).unwrap());
    assert_eq!(to.metadata().unwrap().len(), GIB);
    assert!(taken_gib(&copy.disk) < 0.1, "{} GiB", taken_gib(&copy.disk));
    for (at, size) in [(0, 1 << 20), (GIB / 2, 4096)] {
        let (mut one, mut other) = (vec![0; size], vec![0; size]);
        from.read_exact_at(&mut one, at).unwrap();
        to.read_exact_at(&mut other, at).unwrap();
        assert!(one == other, "the bytes at {at}");
    }
}

#[test]
fn a_raw_disk_from_outside_its_machines_folder_becomes_the_copys_own() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let outside = scratch.path("elsewhere/win.img");
    raw_disk(&outside);
    let source = Machine {
        disk: outside.display().to_string(),
        vmm_backend: crate::vmm_backend::VmmBackend::Native,
        ..create(&context, &new_plain(&scratch, "Outside", "")).unwrap()
    };
    // An earlier raw disk in its folder isn't the one it starts from.
    fs::write(source.folder(&context).join("disk.raw"), "an old one").unwrap();
    source.save(&context).unwrap();
    let copy = copy_called(&context, &source, "Outside Copy").unwrap();
    assert_eq!(Path::new(&copy.disk), copy.folder(&context).join("disk.raw"));
    assert_eq!(fs::metadata(&copy.disk).unwrap().len(), GIB);
    let plan = plan_duplicate(&context, &source, "Another", false).unwrap();
    assert!(plan.disk_gib < 0.1, "it costs what it takes, not what it can hold: {}", plan.disk_gib);
}

/// Files with the names the app gives a machine's own disk: one is an extra disk here, and the other is
/// left from before.
#[test]
fn a_copy_has_every_extra_disk_whatever_its_name_and_nothing_unused() {
    use crate::vmm_backend::VmmBackend::{Native, Qemu};
    for (backend, own, extra, left) in [
        (Native, "main.raw", "disk.raw", Some("disk.qcow2")),
        // The machine made below has its own disk.qcow2 already.
        (Native, "disk.raw", "disk.qcow2", None),
        (Native, "outside.raw", "disk.raw", Some("disk.qcow2")),
        (Qemu, "outside.qcow2", "disk.qcow2", None),
        (Qemu, "outside.qcow2", "data.qcow2", Some("disk.qcow2")),
    ] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let made = create(&context, &new_plain(&scratch, "Disks", "")).unwrap();
        let folder = made.folder(&context);
        let make = |name: &str, byte: u8| {
            let path = if name.starts_with("outside") { scratch.path(name) } else { folder.join(name) };
            let disk = path.display().to_string();
            if name.ends_with(".qcow2") {
                crate::library::make_disk(&context, &Machine { disk: disk.clone(), ..made.clone() }, 1)
                    .unwrap();
                fill(&disk, byte);
            } else {
                fs::write(&path, vec![byte; 1 << 16]).unwrap();
            }
            disk
        };
        left.map(|name| make(name, 0x33));
        let source = Machine {
            disk: make(own, 0x11),
            extra_disks: vec![ExtraDisk::attached(make(extra, 0x22))],
            vmm_backend: backend,
            ..made.clone()
        };
        source.save(&context).unwrap();
        let copy = copy_called(&context, &source, "Two").unwrap();
        let new = copy.folder(&context);
        assert_eq!(Path::new(&copy.extra_disks[0].path), new.join(extra));
        assert_ne!(copy.disk, copy.extra_disks[0].path, "{own} and {extra}");
        for (disk, byte) in [(&copy.disk, 0x11), (&copy.extra_disks[0].path, 0x22)] {
            let same = if disk.ends_with(".qcow2") {
                holds(disk, byte)
            } else {
                fs::read(disk).unwrap() == vec![byte; 1 << 16]
            };
            assert!(same, "{own} and {extra}: {disk}");
        }
        let unused = |name: &str| new.join(name).exists() && new.join(name) != Path::new(&copy.disk);
        assert!(!left.is_some_and(unused), "{own}: {left:?} came along");
    }
}

#[test]
fn a_copy_whose_disk_would_be_missing_or_shared_is_not_made() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let made = create(&context, &new_plain(&scratch, "Odd", "")).unwrap();
    let folder = made.folder(&context);
    fs::create_dir(scratch.path("away")).unwrap();
    fs::write(scratch.path("away/data.raw"), "data").unwrap();
    // A copy leaves out links, and what is behind them.
    std::os::unix::fs::symlink(scratch.path("away"), folder.join("link")).unwrap();
    fs::create_dir(folder.join("more")).unwrap();
    fs::write(folder.join("more/data.raw"), "data").unwrap();
    for (paths, why) in [
        (&["gone.qcow2"][..], "missing"),
        (&["link/data.raw"], "missing"),
        (&["../odd/disk.qcow2"], "missing"),
        (&["./disk.qcow2"], "main disk"),
        (&["more/data.raw", "more/./data.raw"], "two of its disks"),
    ] {
        let extra_disk = |path: &&str| ExtraDisk::attached(format!("{}/{path}", folder.display()));
        let source = Machine { extra_disks: paths.iter().map(extra_disk).collect(), ..made.clone() };
        let refused = copy_called(&context, &source, "Two").unwrap_err().0;
        assert!(refused.contains(why), "{paths:?}: {refused}");
        assert_eq!(sorted_names(&context.paths.machines), ["odd"]);
    }
}

#[test]
fn a_raw_disk_a_vm_has_is_neither_copied_nor_deleted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let made = create(&context, &new_plain(&scratch, "Native", "")).unwrap();
    let folder = made.folder(&context);
    let path = |name: &str| folder.join(name).display().to_string();
    let source = Machine {
        disk: path("disk.raw"),
        extra_disks: vec![ExtraDisk { path: path("data.raw"), made: true }],
        vmm_backend: crate::vmm_backend::VmmBackend::Native,
        ..made
    };
    fs::remove_file(folder.join("disk.qcow2")).unwrap();
    for disk in ["disk.raw", "data.raw"] {
        fs::write(folder.join(disk), vec![0x33; 1 << 16]).unwrap();
    }
    source.save(&context).unwrap();
    // Another program has the disk, which no process of this PC's that the app knows says.
    for disk in ["disk.raw", "data.raw"] {
        let vm = RawDiskUser::of(&folder.join(disk));
        assert_eq!(copy_called(&context, &source, "Two").unwrap_err().0, DISK_IN_USE, "{disk}");
        assert_eq!(crate::library::delete(&context, &source).unwrap_err().0, DISK_IN_USE, "{disk}");
        assert!(folder.join("disk.raw").exists() && folder.join("data.raw").exists());
        assert_eq!(sorted_names(&context.paths.machines), ["native"]);
        drop(vm);
    }
    copy_called(&context, &source, "Two").unwrap();
    crate::library::delete(&context, &source).unwrap();
    assert!(!folder.exists());
}

#[test]
fn a_disk_built_on_another_reads_the_same_one_from_its_new_folder() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = create(&context, &new_plain(&scratch, "Layered", "")).unwrap();
    let base = scratch.path("home/.local/share/guesthouse/machines/layered/base.qcow2");
    assert!(
        Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .arg(&base)
            .arg("1G")
            .status()
            .unwrap()
            .success()
    );
    let rebased = Command::new("qemu-img")
        .args(["rebase", "-u", "-f", "qcow2", "-F", "qcow2", "-b", "base.qcow2", &source.disk])
        .status()
        .unwrap();
    assert!(rebased.success());
    let refused = copy_called(&context, &source, "Layered Copy").unwrap_err();
    assert!(refused.0.starts_with("The copy was not made, as its disk is built on"), "{}", refused.0);
    let named = vec![BackingFile { path: base.display().to_string(), format: "qcow2".into() }];
    let source = Machine { backing_files: named.clone(), ..source };
    source.save(&context).unwrap();
    let copy = copy_called(&context, &source, "Layered Copy").unwrap();
    assert_eq!(found_chain(Path::new(&copy.disk)).unwrap(), named);
    assert_eq!(copy.backing_files, named, "the copy's settings name it too");
}

#[test]
fn a_machine_that_is_running_installing_or_held_by_another_qemu_is_not_copied() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = create(&context, &new_plain(&scratch, "Busy", "")).unwrap();
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slots::first()).display());
    let drive = format!("file={},format=qcow2", source.disk);
    fake_process(&context, 60, &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
    assert_eq!(plan_duplicate(&context, &source, "Two", false).unwrap_err().0, SHUT_DOWN_FIRST);
    fs::remove_dir_all(context.processes.join("60")).unwrap();
    let installing = Machine { installing: true, ..source.clone() };
    assert!(plan_duplicate(&context, &installing, "Two", false).unwrap_err().0.contains("installing"));
    struct HolderGuard(Option<Child>);
    impl Drop for HolderGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let mut holder = HolderGuard(Some(
        Command::new("qemu-io")
            .args(["-f", "qcow2", &source.disk])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    {
        let child = holder.0.as_mut().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"length\n").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        let read = BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        if read == 0 {
            let status = child.wait().unwrap();
            let mut err = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut err);
            }
            panic!("qemu-io exited before holding the disk ({status}): {err}");
        }
        child.stdin = Some(stdin);
    }
    assert!(!disk_is_free(&source.disk, DiskFormat::Qcow2));
    assert_eq!(plan_duplicate(&context, &source, "Two", false).unwrap_err().0, DISK_IN_USE);
    let mut child = holder.0.take().unwrap();
    child.stdin.take().unwrap().write_all(b"quit\n").unwrap();
    child.wait().unwrap();
    assert!(plan_duplicate(&context, &source, " ", false).unwrap_err().0.contains("needs a name"));
    plan_duplicate(&context, &source, "Two", false).unwrap();
    assert!(sorted_names(&context.paths.machines) == ["busy"], "a plan makes nothing");
}

#[test]
fn a_copy_that_fails_halfway_leaves_nothing_and_the_original_as_it_was() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let other = scratch.path("other-drive");
    fs::create_dir_all(&other).unwrap();
    let source = create(&context, &new_plain(&scratch, "Locked", &other.display().to_string())).unwrap();
    let unreadable = scratch.write("home/.local/share/guesthouse/machines/locked/private", "mine");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&unreadable).is_ok() {
        return; // Run as root, which reads anything.
    }
    assert!(copy_called(&context, &source, "Locked Copy").is_err());
    assert_eq!(sorted_names(&context.paths.machines), ["locked"]);
    assert_eq!(sorted_names(&other), ["locked"]);
    assert!(next_token_file(&context, &source).exists() || !source.token_file(&context).exists());
}

#[test]
fn what_a_copy_cut_short_left_is_taken_away_and_one_at_work_is_not() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let other = scratch.path("other-drive");
    let root = staging_root(&context);
    for id in ["cut", "working"] {
        scratch.write(&format!("{}/{id}/machine/vars.fd", root.display()), "half");
        scratch.write(&format!("{}/{id}/lock", root.display()), "");
        let staged = other.join(format!("{OTHER_DRIVE_PREFIX}{id}"));
        scratch.write(&format!("{}/disk.qcow2", staged.display()), "half a disk");
        fs::write(root.join(id).join(OTHER_DRIVE_NOTE), staged.to_string_lossy().as_bytes()).unwrap();
    }
    scratch.write(&format!("{}/cut/disk.qcow2", other.display()), "moved, with no machine");
    scratch.write(&format!("{}/kept/disk.qcow2", other.display()), "someone else's");
    // Cut short with its disks already in place, or with others there by now under the same names.
    let place = other.join("two");
    let path = |name: &str| place.join(name).display().to_string();
    let copy = Machine {
        disk_folder: place.display().to_string(),
        extra_disks: vec![ExtraDisk::attached(path("disk-2.qcow2"))],
        ..Machine::new("two", "Two", &path("disk.qcow2"), "/vars.fd")
    };
    let staged = root.join("two");
    scratch.write(&format!("{}/lock", staged.display()), "");
    fs::create_dir(staged.join("machine")).unwrap();
    write_json(&staged.join("machine").join(MACHINE_FILE), &copy).unwrap();
    let note = other.join(format!("{OTHER_DRIVE_PREFIX}two")).display().to_string();
    fs::write(staged.join(OTHER_DRIVE_NOTE), note).unwrap();
    for name in ["disk.qcow2", "disk-2.qcow2"] {
        scratch.write(&path(name), "someone else's");
    }
    let held = File::open(root.join("working/lock")).unwrap();
    flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();
    sweep_abandoned(&context);
    assert_eq!(sorted_names(&root), ["working"]);
    assert_eq!(sorted_names(&other), [".duplicate-working", "cut", "kept", "two"]);
    assert_eq!(sorted_names(&place), ["disk-2.qcow2", "disk.qcow2"], "a name says nothing of whose it is");
    assert!(crate::log::read_log(&context).contains(&format!("{} may be of a copy", place.display())));
    assert!(load_all(&context).1.is_empty(), "work in progress is not a broken machine");
}

#[test]
fn the_cost_says_what_a_copy_takes() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut source = create(&context, &new_plain(&scratch, "Cost", "")).unwrap();
    fill(&source.disk, 0x33);
    source.drives = vec![Drive::new("usb-Some_Stick")];
    let plan = plan_duplicate(&context, &source, &copy_name(&source), false).unwrap();
    assert_eq!(plan.copy.name, "Cost Copy");
    assert!(plan.disk_gib > 0.0);
    let text = plan.cost_text();
    assert!(text.contains("GiB") && text.ends_with("Host drives stay with the original."), "{text}");
}

#[test]
fn a_throwaway_copy_starts_from_the_originals_state_and_leaves_its_run_behind() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = create(&context, &new_plain(&scratch, "Base", "")).unwrap();
    let folder = source.folder(&context);
    fs::write(folder.join("display.json"), "as installed").unwrap();
    scratch.write(&format!("{}/throwaway/vars.fd", folder.display()), "a run's");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, DUPLICATE_TASK, source.clone());
    duplicate(&mut task, "Try Things", true, false).unwrap();
    let copy = load(&context, "try-things").unwrap();
    assert!(copy.throwaway && !source.throwaway);
    let new = copy.folder(&context);
    assert_eq!(fs::read_to_string(new.join("throwaway-clean/display.json")).unwrap(), "as installed");
    assert!(!new.join("throwaway").exists(), "a run's files are not the machine's");
}

#[test]
fn a_change_of_token_still_waiting_goes_with_the_copy_and_both_owe_another() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = create(&context, &new_plain(&scratch, "Waiting", "")).unwrap();
    let folder = source.folder(&context);
    scratch.write(&format!("{}/guest.token", folder.display()), "old\n");
    scratch.write(&format!("{}/guest.token.next", folder.display()), "middle\n");
    let copy = copy_called(&context, &source, "Waiting Copy").unwrap();
    for machine in [&source, &copy] {
        let next = next_token_file(&context, machine);
        assert_eq!(fs::read_to_string(&next).unwrap(), "middle\n", "the guest may hold it already");
        assert!(crate::settings::with_suffix(&next, ".again").exists(), "{}", machine.id);
    }
}

#[test]
fn a_copy_asked_to_go_is_deleted_by_the_next_look_once_it_has_run_and_stopped() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = create(&context, &new_plain(&scratch, "Base", "")).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, DUPLICATE_TASK, source.clone());
    assert!(duplicate(&mut task, "Plain Copy", false, true).unwrap_err().0.contains("Only a throwaway"));
    duplicate(&mut task, "Once", true, true).unwrap();
    let copy = load(&context, "once").unwrap();
    assert!(crate::throwaway::delete_finished(&context).is_empty(), "it hasn't run yet");
    crate::throwaway::note_started(&context, &copy);
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slots::first()).display());
    let drive = format!("file={},format=qcow2", copy.disk);
    fake_process(&context, 60, &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
    assert!(crate::throwaway::delete_finished(&context).is_empty(), "it's running");
    fs::remove_dir_all(context.processes.join("60")).unwrap();
    let gone = crate::throwaway::delete_finished(&context);
    assert_eq!(gone, [crate::throwaway::Finished { id: "once".into(), left: None }]);
    assert!(!copy.folder(&context).exists() && source.folder(&context).exists());
}

#[test]
fn only_duplicate_marks_a_machine_to_go_and_nothing_carries_the_mark_on() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = create(&context, &new_plain(&scratch, "Base", "")).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, DUPLICATE_TASK, source.clone());
    duplicate(&mut task, "Once", true, true).unwrap();
    let mut copy = load(&context, "once").unwrap();
    crate::throwaway::note_started(&context, &copy);
    let mut task = Task::new(&context, &host, DUPLICATE_TASK, copy.clone());
    duplicate(&mut task, "Of Once", false, false).unwrap();
    assert!(
        !load(&context, "of-once").unwrap().folder(&context).join(crate::throwaway::DELETE_MARK).exists()
    );
    crate::throwaway::set_throwaway(&context, &mut copy, false).unwrap();
    assert!(crate::throwaway::delete_finished(&context).is_empty(), "made ordinary, it's kept");
    assert_eq!(load_all(&context).0.len(), 3);
}

/// A guest's agent that only answers to its token, takes a new one as the real one does, and counts
/// the changes it was asked for.
struct Guest {
    token: std::sync::Mutex<String>,
    changes: std::sync::Mutex<Vec<String>>,
}

impl crate::agent::GuestAgent for Guest {
    fn ask(&self, _end: &crate::guest_end::GuestEnd, token: &str, script: &str, _seconds: u64) -> String {
        let mut held = self.token.lock().unwrap();
        if *held != token {
            return String::new();
        }
        if let Some(new) = crate::token_change::token_in_change(script) {
            self.changes.lock().unwrap().push(new.to_owned());
            *held = new.to_owned();
            return "token changed\n".to_owned();
        }
        "up\n".to_owned()
    }
}

#[test]
fn a_copys_first_start_moves_its_guest_to_a_token_of_its_own_in_one_change() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let guest = std::sync::Arc::new(Guest { token: "old".to_owned().into(), changes: Vec::new().into() });
    context.agent = guest.clone();
    let source = create(&context, &new_plain(&scratch, "Base", "")).unwrap();
    scratch.write(&format!("{}/guest.token", source.folder(&context).display()), "old\n");
    let copy = copy_called(&context, &source, "Base Copy").unwrap();
    crate::token_change::finish_token_change(
        &context,
        &copy,
        &crate::guest_end::GuestEnd::agent(&context, &copy, None),
    );
    let changes = guest.changes.lock().unwrap().clone();
    let [only] = &changes[..] else { panic!("one change, not {changes:?}") };
    assert_eq!(fs::read_to_string(copy.token_file(&context)).unwrap().trim(), only);
    let source_next = fs::read_to_string(next_token_file(&context, &source)).unwrap();
    assert_ne!(source_next.trim(), only, "not the token the original moves to");
    crate::token_change::finish_token_change(
        &context,
        &copy,
        &crate::guest_end::GuestEnd::agent(&context, &copy, None),
    );
    assert_eq!(guest.changes.lock().unwrap().len(), 1, "the next start has nothing to change");
    let log = fs::read_to_string(context.paths.log_file()).unwrap_or_default();
    assert_eq!(log.matches("its guest's agent has a new token").count(), 1, "{log}");
}

#[test]
fn a_copy_is_the_same_guest_so_it_keeps_lean_windows_and_what_defender_leaves_out() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = create(&context, &new_plain(&scratch, "Lean", "")).unwrap();
    crate::lean::write_lean(&context, &source, true).unwrap();
    let outcome = crate::lean::Outcome { taken_out: vec!["MSTeams".into()], ..Default::default() };
    crate::lean::write_outcome(&context, &source, &outcome).unwrap();
    crate::scan_exclusions::write_exclusions(&context, &source, &[r"D:\Games".to_owned()]).unwrap();
    crate::scan_exclusions::mark_applied(&context, &source).unwrap();
    let copy = copy_called(&context, &source, "Lean Copy").unwrap();
    assert!(crate::lean::is_lean(&context, &copy));
    assert_eq!(crate::lean::read_outcome(&context, &copy), outcome);
    assert_eq!(
        crate::scan_exclusions::state_text(&context, &copy),
        crate::scan_exclusions::state_text(&context, &source)
    );
}

/// Two machines can't listen on one port, so the remote view's switch and its port stay with the
/// original. The copy starts with it off and gets a port of its own when it is turned on. What a
/// pairing held off in the guest and owes back goes with the disk it was held off on.
#[test]
fn a_copy_starts_with_remote_view_off_and_gets_a_port_of_its_own() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut source = create(&context, &new_plain(&scratch, "Lab", "")).unwrap();
    (source.kind, source.cores, source.ram_gib) = (Kind::Windows, 2, 4);
    source.save(&context).unwrap();
    let port = remote_view::set_allowed(&context, &source, true).unwrap().remote_port.unwrap();
    let folder = source.folder(&context);
    let switch = fs::read_to_string(folder.join(SWITCH_FILE)).unwrap();
    scratch.write(&format!("{}/{}", folder.display(), remote_view::HELD_FILE), "held");

    let copy = copy_called(&context, &source, "Lab Copy").unwrap();
    assert!(!copy.folder(&context).join(SWITCH_FILE).exists());
    assert!(!remote_view::allowed(&context, &copy));
    assert_eq!(remote_view::port(&context, &copy), None);
    assert_eq!(fs::read_to_string(folder.join(SWITCH_FILE)).unwrap(), switch, "the original keeps its own");
    assert!(remote_view::allowed(&context, &source));
    assert!(copy.folder(&context).join(remote_view::HELD_FILE).is_file());

    let own = remote_view::set_allowed(&context, &copy, true).unwrap().remote_port.unwrap();
    assert_ne!(own, port);
}

#[test]
fn a_raw_machines_copy_has_its_snapshots_and_says_what_they_take() {
    use crate::snapshots::raw::tests::{live_on, native, time_of};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let source = native(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", source.clone());
    for (name, byte) in [("One", 2), ("Two", 3), ("Three", 4)] {
        crate::snapshots::take_snapshot(&mut task, name).unwrap();
        live_on(&context, &source, byte);
    }
    let one = taken_gib(&source.disk);
    let plan = plan_duplicate(&context, &source, "Copy", false).unwrap();
    let kept: f64 = snapshot_disks(&context, &source).iter().map(|disk| taken_gib(disk)).sum();
    assert!(kept > 0.0 && (plan.disk_gib - one - kept).abs() < f64::EPSILON, "{}", plan.disk_gib);
    let copy = copy_called(&context, &source, "Copy").unwrap();
    let names = |machine: &Machine| -> Vec<String> {
        crate::snapshots::list_snapshots(&context, machine).into_iter().map(|kept| kept.name).collect()
    };
    assert_eq!(names(&copy), ["One", "Two", "Three"], "in the order they were taken");
    assert!(taken_gib(&copy.disk) < 2.0 * one, "holes stay holes");
    let first = crate::snapshots::list_snapshots(&context, &copy)[0].tag.clone();
    let mut task = Task::new(&context, &host, "go_back", copy.clone());
    crate::snapshots::go_back(&mut task, &first).unwrap();
    assert_eq!(time_of(&context, &copy).0, 1);
    assert_eq!(time_of(&context, &source), (4, true), "the original goes nowhere");
}
