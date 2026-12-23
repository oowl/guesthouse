//! Extra virtual disks and mounting an ISO on machines that have an AHCI controller. A machine on QEMU has
//! qcow2 disks, and one on the native backend raw ones.
//!
//! Host drives and extra virtual disks share the free ports on the machine's SATA/AHCI controller
//! (`MAX_DRIVES`). Snapshots and Throwaway apply to the main disk only.

use crate::context::Context;
use crate::disk_image::backing::{check_before_use, checked_chain};
use crate::disk_image::format::DiskFormat;
use crate::disk_image::header::looks_like_qcow2;
use crate::disk_image::hold::hold;
use crate::disk_image::whole::make_empty;
use crate::disk_image::{NOT_LARGER, disk_info, disk_size_gib, lengthen};
use crate::disk_users::{self, But, is_same_file};
use crate::duplicate::{disk_in_use, disk_is_free};
use crate::failure::{Failure, Result};
use crate::host::GIB;
use crate::library::{MAX_DISK_GIB, MIN_PLAIN_DISK_GIB};
use crate::machine::{ExtraDisk, Kind, MAX_DRIVES, Machine};
use crate::native_limits::{check_growing, disk_ending, raw_problem};
use crate::network_settings::other_machines;
use crate::tasks::{State, status};
use std::fs;
use std::path::{Path, PathBuf};

const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
const IN_USE: &str = "That disk is in use by a running VM.";

/// Whether a machine's QEMU has an AHCI/SATA controller and drivers for extra virtual disks.
pub fn can_have_extra_disks(machine: &Machine) -> bool {
    machine.kind != Kind::Linux && !machine.android()
}

/// Whether a user can choose an ISO to mount as a DVD on this machine.
pub fn can_mount_iso(machine: &Machine) -> bool {
    machine.kind != Kind::Linux && !machine.android() && !machine.macos()
}

fn ensure_off(context: &Context, machine: &Machine) -> Result<()> {
    let found = status(context, machine);
    if found.state != State::Off || found.busy {
        return Err(Failure::new(SHUT_DOWN_FIRST));
    }
    Ok(())
}

fn ensure_ready_for_change(context: &Context, machine: &Machine, what: &str) -> Result<()> {
    if machine.installing {
        return Err(Failure(format!("{what} can be changed once the install finishes.")));
    }
    ensure_off(context, machine)
}

/// Sets the ISO file mounted as the guest's optical drive (`cd0`) while the machine is off.
pub fn mount_iso(context: &Context, machine: &mut Machine, path: &str) -> Result<()> {
    if !can_mount_iso(machine) {
        return Err(Failure::new("An ISO can only be mounted on a Windows or plain machine."));
    }
    ensure_ready_for_change(context, machine, "The ISO")?;
    let file = Path::new(path);
    if !file.is_absolute() {
        return Err(Failure(format!("{path} must be a full path on this PC.")));
    }
    if !file.is_file() {
        return Err(Failure(format!("{path} is not a file on this PC.")));
    }
    machine.iso = path.to_owned();
    machine.save(context)
}

fn ensure_slot_available(machine: &Machine) -> Result<()> {
    if !can_have_extra_disks(machine) {
        return Err(Failure::new("Virtual disks are not supported on this kind of machine."));
    }
    if machine.drives.len() + machine.extra_disks.len() >= MAX_DRIVES {
        return Err(Failure(format!("A machine can have {MAX_DRIVES} drives at most.")));
    }
    Ok(())
}

fn target_folder(context: &Context, machine: &Machine, folder: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = folder {
        if !dir.is_absolute() {
            return Err(Failure(format!("{} must be a full path on this PC.", dir.display())));
        }
        if !dir.is_dir() {
            return Err(Failure(format!("{} is not a folder on this PC.", dir.display())));
        }
        return Ok(dir.to_owned());
    }
    if !machine.disk_folder.is_empty() {
        return Ok(PathBuf::from(&machine.disk_folder));
    }
    Ok(machine.folder(context))
}

fn next_disk_path(machine: &Machine, folder: &Path) -> PathBuf {
    for number in 2u32.. {
        let candidate = folder.join(format!("disk-{number}{}", disk_ending(machine)));
        let text = candidate.to_string_lossy();
        let taken = candidate.exists()
            || machine.disk == text.as_ref()
            || machine.extra_disks.iter().any(|disk| disk.path == text.as_ref());
        if !taken {
            return candidate;
        }
    }
    unreachable!("unbounded range")
}

/// Creates a new standalone virtual disk and attaches it to the machine.
pub fn add_virtual_disk(
    context: &Context,
    machine: &mut Machine,
    gib: u32,
    folder: Option<&Path>,
) -> Result<ExtraDisk> {
    ensure_ready_for_change(context, machine, "Virtual disks")?;
    ensure_slot_available(machine)?;
    if !(MIN_PLAIN_DISK_GIB..=MAX_DISK_GIB).contains(&gib) {
        return Err(Failure(format!(
            "The disk size must be a whole number from {MIN_PLAIN_DISK_GIB} to {MAX_DISK_GIB} GiB."
        )));
    }
    let dir = target_folder(context, machine, folder)?;
    fs::create_dir_all(&dir)?;
    let path = next_disk_path(machine, &dir);
    let path_str = path.to_string_lossy().into_owned();
    make_empty(&path, DiskFormat::of(machine, &path_str), u64::from(gib) * GIB)
        .map_err(|failure| Failure(format!("The virtual disk could not be made: {}", failure.0)))?;
    let added = ExtraDisk { path: path_str, made: true };
    machine.extra_disks.push(added.clone());
    if let Err(failure) = machine.save(context) {
        machine.extra_disks.pop();
        let _ = fs::remove_file(&path);
        return Err(failure);
    }
    Ok(added)
}

/// Attaches an existing standalone virtual disk file to the machine. Which format it is read in is the
/// machine's, and never what the file looks like: one of the other format is refused.
pub fn attach_virtual_disk(context: &Context, machine: &mut Machine, path: &str) -> Result<ExtraDisk> {
    ensure_ready_for_change(context, machine, "Virtual disks")?;
    ensure_slot_available(machine)?;
    let file = Path::new(path);
    if !file.is_absolute() {
        return Err(Failure(format!("{path} must be a full path on this PC.")));
    }
    if !file.is_file() {
        return Err(Failure(format!("{path} is not a file on this PC.")));
    }
    if is_same_file(file, machine.disk.as_ref()) {
        return Err(Failure(format!("{path} is already this machine's main disk.")));
    }
    if machine.extra_disks.iter().any(|disk| is_same_file(file, disk.path.as_ref())) {
        return Err(Failure(format!("{path} is already attached to this machine.")));
    }
    disk_users::check_stands_by_itself(context, file)?;
    if let Some(other) = other_machines(context)
        .into_iter()
        .find(|other| other.disk == path || other.extra_disks.iter().any(|disk| disk.path == path))
    {
        return Err(Failure(format!("{path} is in use by {}, which is running.", other.name)));
    }
    if DiskFormat::on(machine.vmm_backend) == DiskFormat::Raw {
        if let Some(problem) = raw_problem(file) {
            return Err(Failure(problem));
        }
        hold(file).map_err(|why| why.failure(file, IN_USE))?;
    } else {
        if !looks_like_qcow2(file) {
            return Err(Failure(format!("{path} must be a qcow2 virtual disk.")));
        }
        checked_chain(file, &[])?;
        disk_info(path, DiskFormat::Qcow2)?;
    }
    let added = ExtraDisk::attached(path.to_owned());
    machine.extra_disks.push(added.clone());
    if let Err(failure) = machine.save(context) {
        machine.extra_disks.pop();
        return Err(failure);
    }
    Ok(added)
}

/// Detaches an extra virtual disk from the machine, optionally deleting its image file.
pub fn remove_virtual_disk(
    context: &Context,
    machine: &mut Machine,
    path: &str,
    delete_file: bool,
) -> Result<()> {
    ensure_off(context, machine)?;
    if !machine.extra_disks.iter().any(|disk| disk.path == path) {
        return Err(Failure(format!("{path} is not attached to this machine.")));
    }
    let mut after = machine.clone();
    after.extra_disks.retain(|disk| disk.path != path);
    if delete_file {
        disk_users::check_file(context, Path::new(path), But::After(&after))?;
    }
    let format = DiskFormat::of(machine, path);
    // Held until it is gone, so no VM starts with it meanwhile.
    let _held = if delete_file && format == DiskFormat::Raw {
        Some(hold(Path::new(path)).map_err(|why| why.failure(Path::new(path), IN_USE))?)
    } else if delete_file && let Some(refused) = disk_in_use(path, format, IN_USE) {
        return Err(refused);
    } else {
        None
    };
    after.save(context)?;
    *machine = after;
    if delete_file && Path::new(path).exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Grows an attached extra virtual disk to `new_gib` GiB while the VM is off.
pub fn grow_virtual_disk(context: &Context, machine: &Machine, path: &str, new_gib: u32) -> Result<()> {
    ensure_ready_for_change(context, machine, "Virtual disks")?;
    if !machine.extra_disks.iter().any(|disk| disk.path == path) {
        return Err(Failure(format!("{path} is not attached to this machine.")));
    }
    check_growing(machine, path)?;
    if new_gib > MAX_DISK_GIB {
        return Err(Failure(format!("The largest disk here is {MAX_DISK_GIB} GiB.")));
    }
    let format = DiskFormat::of(machine, path);
    if format == DiskFormat::Qcow2 {
        check_before_use(path, &[], NOT_LARGER)?;
    }
    if !disk_is_free(path, format) {
        return Err(Failure::new(IN_USE));
    }
    let size = disk_size_gib(path, format)?;
    if f64::from(new_gib) <= size {
        return Err(Failure(format!("That disk is already {size} GiB, and it can only grow.")));
    }
    lengthen(machine, path, new_gib)
        .map_err(|failure| Failure(format!("The virtual disk did not grow: {}", failure.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::Drive;
    use crate::processes::stand_in::fake_process;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use std::io::{Read, Write};
    use std::process::Command;

    fn machine(context: &Context, id: &str) -> Machine {
        let disk = context.paths.machines.join(id).join("disk.qcow2");
        let vars = context.paths.machines.join(id).join("vars.fd");
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        let vm = Machine::new(id, id, &disk.to_string_lossy(), &vars.to_string_lossy());
        vm.save(context).unwrap();
        vm
    }

    fn run(context: &Context, vm: &Machine) {
        let qemu = context.paths.qemu.display().to_string();
        let drive = format!("file={},format=qcow2", vm.disk);
        let socket =
            format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slots::first()).display());
        fake_process(context, 70, &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
    }

    #[test]
    fn mount_iso_checks_machine_kind_file_and_running_state() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");
        let iso = scratch.write("tools.iso", "disc");
        mount_iso(&context, &mut vm, iso.to_str().unwrap()).unwrap();
        assert_eq!(vm.iso, iso.to_str().unwrap());

        assert!(mount_iso(&context, &mut vm, "relative.iso").is_err());
        assert!(mount_iso(&context, &mut vm, scratch.path("missing.iso").to_str().unwrap()).is_err());
        assert!(mount_iso(&context, &mut vm, scratch.path("").to_str().unwrap()).is_err());

        run(&context, &vm);
        assert!(mount_iso(&context, &mut vm, iso.to_str().unwrap()).is_err());

        let mut ubuntu = Machine { kind: Kind::Linux, ..machine(&context, "ub") };
        assert!(mount_iso(&context, &mut ubuntu, iso.to_str().unwrap()).is_err());

        let mut android =
            Machine { kind: Kind::Plain, android_data: "/a.qcow2".into(), ..machine(&context, "and") };
        assert!(mount_iso(&context, &mut android, iso.to_str().unwrap()).is_err());

        let mut mac = Machine { kind: Kind::Plain, opencore: "/oc.qcow2".into(), ..machine(&context, "mac") };
        assert!(mount_iso(&context, &mut mac, iso.to_str().unwrap()).is_err());
    }

    #[test]
    fn add_grow_and_remove_virtual_disks_respect_limits_and_cleanup() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");

        assert!(add_virtual_disk(&context, &mut vm, 0, None).is_err());
        assert!(add_virtual_disk(&context, &mut vm, MAX_DISK_GIB + 1, None).is_err());

        let d1 = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        assert!(d1.path.ends_with("disk-2.qcow2"));
        assert!(Path::new(&d1.path).is_file());
        assert_eq!(disk_size_gib(&d1.path, DiskFormat::Qcow2).unwrap(), 1.0);

        let custom = scratch.path("extra-folder");
        fs::create_dir_all(&custom).unwrap();
        let d2 = add_virtual_disk(&context, &mut vm, 1, Some(&custom)).unwrap();
        assert_eq!(Path::new(&d2.path).parent().unwrap(), custom);
        assert!(d2.path.ends_with("disk-2.qcow2"));

        vm.drives.push(Drive::new("host-drive"));
        assert!(add_virtual_disk(&context, &mut vm, 1, None).is_err(), "combined limit reached");
        vm.drives.clear();

        grow_virtual_disk(&context, &vm, &d1.path, 2).unwrap();
        assert_eq!(disk_size_gib(&d1.path, DiskFormat::Qcow2).unwrap(), 2.0);
        assert!(grow_virtual_disk(&context, &vm, &d1.path, 2).is_err(), "cannot shrink or stay same");
        assert!(grow_virtual_disk(&context, &vm, &d1.path, 1).is_err());

        remove_virtual_disk(&context, &mut vm, &d2.path, false).unwrap();
        assert!(Path::new(&d2.path).exists(), "detach keeps file");

        attach_virtual_disk(&context, &mut vm, &d2.path).unwrap();
        assert!(attach_virtual_disk(&context, &mut vm, &d2.path).is_err(), "duplicate refused");
        let main_disk = vm.disk.clone();
        assert!(attach_virtual_disk(&context, &mut vm, &main_disk).is_err(), "main disk refused");

        remove_virtual_disk(&context, &mut vm, &d2.path, true).unwrap();
        assert!(!Path::new(&d2.path).exists(), "delete removes file");
        remove_virtual_disk(&context, &mut vm, &d1.path, true).unwrap();
        assert!(vm.extra_disks.is_empty());
    }

    #[test]
    fn attach_refuses_backing_chains_and_non_qcow2() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");

        let raw = scratch.write("raw.img", "raw");
        assert!(attach_virtual_disk(&context, &mut vm, raw.to_str().unwrap()).is_err());

        let base = scratch.path("base.qcow2");
        let child = scratch.path("child.qcow2");
        assert!(
            Command::new("qemu-img")
                .args(["create", "-q", "-f", "qcow2", base.to_str().unwrap(), "1G"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("qemu-img")
                .args([
                    "create",
                    "-q",
                    "-f",
                    "qcow2",
                    "-F",
                    "qcow2",
                    "-b",
                    base.to_str().unwrap(),
                    child.to_str().unwrap(),
                ])
                .status()
                .unwrap()
                .success()
        );
        assert!(attach_virtual_disk(&context, &mut vm, child.to_str().unwrap()).is_err());
    }

    #[test]
    fn a_native_machine_has_raw_disks_and_takes_no_other() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");
        let qcow2 = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        remove_virtual_disk(&context, &mut vm, &qcow2.path, false).unwrap();
        vm.disk = vm.folder(&context).join("disk.raw").display().to_string();
        vm.vmm_backend = crate::vmm_backend::VmmBackend::Native;
        vm.save(&context).unwrap();
        fs::write(&vm.disk, [0; 512]).unwrap();
        let made = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        assert!(made.path.ends_with("disk-2.raw"));
        let found = fs::metadata(&made.path).unwrap();
        assert_eq!(found.len(), 1 << 30);
        assert!(crate::disk_image::whole::taken_bytes(Path::new(&made.path)).unwrap() < 1 << 20);
        fs::File::options().write(true).open(&made.path).unwrap().write_all(b"first").unwrap();
        grow_virtual_disk(&context, &vm, &made.path, 2).unwrap();
        assert_eq!(fs::metadata(&made.path).unwrap().len(), 2 << 30);
        let mut first = [0; 5];
        fs::File::open(&made.path).unwrap().read_exact(&mut first).unwrap();
        assert_eq!(&first, b"first");
        assert!(grow_virtual_disk(&context, &vm, &made.path, 1).unwrap_err().0.contains("only grow"));
        // A qcow2, by its name or only by its start, a file of no whole sectors, and the machine's own disk
        // by another name.
        let forged = scratch.write("forged.raw", fs::read(&qcow2.path).unwrap());
        let odd = scratch.write("odd.raw", [1; 700]);
        let empty = scratch.write("empty.raw", "");
        let link = scratch.path("link.raw");
        std::os::unix::fs::symlink(&vm.disk, &link).unwrap();
        for (path, why) in [
            (Path::new(&qcow2.path), "is a qcow2 disk"),
            (&forged, "is a qcow2 disk"),
            (&odd, "whole number of sectors"),
            (&empty, "whole number of sectors"),
            (&link, "main disk"),
        ] {
            let refused = attach_virtual_disk(&context, &mut vm, path.to_str().unwrap()).unwrap_err().0;
            assert!(refused.contains(why), "{refused}");
        }
        remove_virtual_disk(&context, &mut vm, &made.path, false).unwrap();
        let user = crate::disk_image::hold::tests::RawDiskUser::of(Path::new(&made.path));
        assert!(attach_virtual_disk(&context, &mut vm, &made.path).unwrap_err().0.contains("in use"));
        drop(user);
        attach_virtual_disk(&context, &mut vm, &made.path).unwrap();
        assert_eq!(
            crate::machine::load(&context, "win").unwrap().extra_disks,
            [ExtraDisk::attached(made.path)]
        );
    }

    /// A raw disk's guest writes its first bytes, and the machine then goes back to QEMU.
    #[test]
    fn a_disk_whose_header_names_another_file_is_neither_grown_nor_opened() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let users = scratch.path("users.img");
        fs::File::create(&users).unwrap().set_len(3 << 30).unwrap();
        let forged = scratch.path("data.raw").display().to_string();
        let data = format!("data_file={},data_file_raw=on", users.display());
        let mut made = Command::new("qemu-img");
        made.args(["create", "-q", "-f", "qcow2", "-o", &data, &forged, "1G"]);
        assert!(made.status().unwrap().success());
        fs::File::options().write(true).open(&users).unwrap().set_len(3 << 30).unwrap();
        let vm = Machine {
            extra_disks: vec![ExtraDisk::attached(forged.clone())],
            disk: forged.clone(),
            ..machine(&context, "win")
        };
        fs::write(&vm.vars, "firmware settings").unwrap();
        let refused = grow_virtual_disk(&context, &vm, &forged, 2).unwrap_err().0;
        assert!(refused.starts_with("The VM did not get a larger disk, as"), "{refused}");
        let host = crate::vm_host::stand_in::RecordingHost::default();
        let mut task = crate::actions::Task::new(&context, &host, "grow", vm);
        assert_eq!(crate::actions::grow(&mut task, 2).unwrap_err().0, refused);
        assert!(disk_size_gib(&forged, DiskFormat::Qcow2).unwrap_err().0.contains("another file"));
        assert!(
            crate::snapshots::take_snapshot(&mut task, "Mine").unwrap_err().0.contains("did not change, as")
        );
        assert_eq!(fs::metadata(&users).unwrap().len(), 3 << 30, "the user's file is as it was");
    }

    #[test]
    fn a_raw_disk_a_vm_has_is_not_deleted() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let own = scratch.write("data.raw", vec![7; 4096]);
        let path = own.display().to_string();
        let mut vm = Machine {
            vmm_backend: crate::vmm_backend::VmmBackend::Native,
            extra_disks: vec![ExtraDisk::attached(path.clone())],
            ..machine(&context, "win")
        };
        let other = crate::disk_image::hold::tests::RawDiskUser::of(&own);
        assert!(remove_virtual_disk(&context, &mut vm, &path, true).unwrap_err().0.contains("in use"));
        assert!(own.exists() && vm.extra_disks.len() == 1);
        drop(other);
        remove_virtual_disk(&context, &mut vm, &path, true).unwrap();
        assert!(!own.exists() && vm.extra_disks.is_empty());
    }

    #[test]
    fn machine_problems_validates_extra_disks() {
        let mut vm = Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd");
        vm.extra_disks.push(ExtraDisk::attached("/m/extra.qcow2".into()));
        assert!(vm.problems(28).is_empty());

        vm.extra_disks.push(ExtraDisk::attached("/m/extra.qcow2".into()));
        assert!(vm.problems(28).iter().any(|p| p.contains("attached twice")));

        vm.extra_disks = vec![ExtraDisk::attached("relative.qcow2".into())];
        assert!(vm.problems(28).iter().any(|p| p.contains("full path")));

        vm.extra_disks = vec![ExtraDisk::attached("/m/disk.qcow2".into())];
        assert!(vm.problems(28).iter().any(|p| p.contains("main disk")));

        vm.kind = Kind::Linux;
        assert!(vm.problems(28).iter().any(|p| p.contains("Extra virtual disks")));
    }

    /// Which one program was told, and the next is not. A test can't change its own environment, so this one
    /// runs itself again.
    #[test]
    fn a_disk_added_while_starts_are_sent_elsewhere_is_one_the_machines_own_backend_takes() {
        const SELF: &str = "extra_disks::tests::a_disk_added_while_starts_are_sent_elsewhere_is_one_the_machines_own_backend_takes";
        if std::env::var_os(crate::vmm_backend::VMM_BACKEND_ENV).is_none() {
            let mut again = Command::new(std::env::current_exe().unwrap());
            again.args(["--exact", SELF]).env(crate::vmm_backend::VMM_BACKEND_ENV, "native");
            let said = again.output().unwrap();
            assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stdout));
            assert!(String::from_utf8_lossy(&said.stdout).contains("1 passed"));
            return;
        }
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");
        let added = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        assert!(added.path.ends_with(".qcow2") && looks_like_qcow2(Path::new(&added.path)));
        // Nor is one it has by another name read as raw.
        assert_eq!(DiskFormat::of(&vm, "/m/disk.img"), DiskFormat::Qcow2);
    }
}
