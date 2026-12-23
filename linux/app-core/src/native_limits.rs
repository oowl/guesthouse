//! What the native backend and the raw disks a machine has on it can't do, and the words for it. Each is
//! asked before anything is changed, so a machine that can't have something done to it stays as it was, and
//! never ends up with a disk its backend can't start from.

use crate::context::Context;
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::linux::amd::default_linux_gpu;
use crate::linux::card::forwarded_card;
use crate::machine::{Kind, Machine};
use crate::native_vmm::resolve_native_firmware_path;
use crate::vmm_backend::{
    NativeVmmBinaries, VMM_BACKEND_ENV, VmmBackend, find_native_vmm_binaries, runs_native,
};
use std::path::Path;

pub const NO_SNAPSHOTS: &str = "This disk can't hold snapshots, as it is not a file.";
pub const NO_GROWING: &str = "This disk can't be made larger here, as it is not a file.";
const NOT_THIS_KIND: &str = "The native backend runs no macOS or Android machines.";
pub(crate) const NO_UBUNTU: &str = "The native backend doesn't run Ubuntu machines yet.";
const NO_NEW_WINDOWS: &str = "Windows can't be installed on the native backend, as its setup has no driver \
    for a network card there, and GUESTHOUSE_VMM_BACKEND keeps the install from running on QEMU. Make and \
    install it without that, with --backend native.";
const NO_NVIDIA_LINUX: &str = "The native backend can't give a Linux machine an NVIDIA card yet.";
const NO_AMD_LINUX: &str = "The native backend can't give a Linux machine its GPU in this build of Guesthouse: \
    guesthouse-virgl-worker was not found.";
const NOT_FROM_DRIVE: &str = "The native backend starts a machine from its disk image only, and not from a \
    drive of this PC. guesthouse-vm set NAME system-drive none has it start from its image.";
const NO_PROGRAM: &str =
    "The native backend is not in this build of Guesthouse: guesthouse-vmm was not found.";

/// Whether `disk`, one of the machine's, is raw and something else than a file, such as a drive of this
/// PC's somebody wrote into the settings. One that is missing is somebody else's to say.
fn is_no_file(machine: &Machine, disk: &str) -> bool {
    DiskFormat::of(machine, disk) == DiskFormat::Raw
        && std::fs::metadata(disk).is_ok_and(|found| !found.is_file())
}

pub fn check_snapshots(machine: &Machine) -> Result<()> {
    if is_no_file(machine, &machine.disk) { Err(Failure::new(NO_SNAPSHOTS)) } else { Ok(()) }
}

/// Whether `disk`, one of the machine's, can grow.
pub fn check_growing(machine: &Machine, disk: &str) -> Result<()> {
    if is_no_file(machine, disk) { Err(Failure::new(NO_GROWING)) } else { Ok(()) }
}

/// Whether a new machine of this kind can be made for the native backend. Windows' setup brings a driver for
/// none of the backend's network cards, and a machine without its network never finishes one. So its install
/// runs on QEMU, which it can't where the environment sends every start to the native backend.
pub(crate) fn check_new(kind: Kind) -> Result<()> {
    let only_native = VmmBackend::from_env() == Some(VmmBackend::Native);
    if kind == Kind::Windows && only_native { Err(Failure::new(NO_NEW_WINDOWS)) } else { Ok(()) }
}

/// Why a Linux machine would not start there with the GPU it is to have. Its start fails then, and does not
/// go on without one, so this is asked before the machine is made or moved.
fn linux_gpu_problem(
    context: &Context,
    machine: &Machine,
    native: &NativeVmmBinaries,
) -> Option<&'static str> {
    let wants_gpu = machine.own_linux_gpu() || (machine.kind == Kind::Linux && machine.gpu_preview);
    if !wants_gpu {
        return None;
    }
    if !machine.amd_gpu.is_empty() {
        return native.virgl_worker.is_none().then_some(NO_AMD_LINUX);
    }
    // Without a card it starts, and has no GPU.
    (native.nvfwd_worker.is_none() && forwarded_card(context).is_some()).then_some(NO_NVIDIA_LINUX)
}

/// Why Ubuntu can't be made for the native backend on this PC, if it can't.
pub fn new_ubuntu_problem(context: &Context) -> Option<String> {
    let ubuntu = Machine {
        kind: Kind::Linux,
        gpu_preview: true,
        amd_gpu: default_linux_gpu(context),
        tpm: false,
        ..Machine::new("", "", "", "")
    };
    check_native(context, &ubuntu).err().map(|refused| refused.0)
}

/// Refuses a machine set to start from a drive of this PC, whose image must not start in its place.
pub(crate) fn check_start_disk(machine: &Machine) -> Result<()> {
    if machine.starts_from_drive() { Err(Failure::new(NOT_FROM_DRIVE)) } else { Ok(()) }
}

/// Whether the native backend can run a machine like this one here, whatever format its disks are in now.
pub fn check_native(context: &Context, machine: &Machine) -> Result<()> {
    if machine.macos() || machine.android() {
        return Err(Failure::new(NOT_THIS_KIND));
    }
    if machine.kind == Kind::Linux {
        return Err(Failure::new(NO_UBUNTU));
    }
    check_start_disk(machine)?;
    let native = find_native_vmm_binaries(&context.paths).ok_or_else(|| Failure::new(NO_PROGRAM))?;
    if let Some(problem) = linux_gpu_problem(context, machine, &native) {
        return Err(Failure::new(problem));
    }
    let firmware = &context.paths.firmware;
    let code = if machine.tpm { &firmware.code_secure } else { &firmware.code };
    resolve_native_firmware_path(code, "UEFI firmware code", true).map(drop)
}

/// An install writes over the disk, so whether it can start at all is asked first.
pub fn check_install(context: &Context, machine: &Machine) -> Result<()> {
    if let Some(problem) = disk_problem(machine) {
        return Err(Failure(problem));
    }
    if runs_native(machine) { check_native(context, machine) } else { Ok(()) }
}

/// Why the machine can't start from its disks on the backend a start uses now. Its settings go with its
/// disks, and `GUESTHOUSE_VMM_BACKEND` can say something else. QEMU would take a raw disk for a qcow2, by
/// a header its guest can have written.
pub fn disk_problem(machine: &Machine) -> Option<String> {
    let extra = machine.extra_disks.iter().map(|disk| disk.path.as_str());
    let disks = || std::iter::once(machine.disk.as_str()).chain(extra).filter(|disk| !disk.is_empty());
    let native = runs_native(machine);
    let other = if native { DiskFormat::Qcow2 } else { DiskFormat::Raw };
    let wrong = disks().find(|disk| DiskFormat::of(machine, disk) == other)?;
    Some(if native {
        format!(
            "{wrong} is a qcow2 disk, and the native backend takes raw ones. guesthouse-vm set {} backend \
             native writes it again as one, and keeps this one.",
            machine.id
        )
    } else {
        format!(
            "{wrong} is a raw disk, and {VMM_BACKEND_ENV} sends this start to QEMU, which takes qcow2 ones. \
             Start it without that."
        )
    })
}

/// What the file of a disk made for this machine is called, after `disk` or `disk-2`.
pub(crate) fn disk_ending(machine: &Machine) -> &'static str {
    if DiskFormat::of(machine, "") == DiskFormat::Raw { ".raw" } else { ".qcow2" }
}

/// Whether the file is one a raw disk can be: whole sectors, and not a qcow2 by its name or its start.
pub(crate) fn raw_problem(path: &Path) -> Option<String> {
    const SECTOR_BYTES: u64 = 512;
    let named_qcow2 = path.extension().is_some_and(|name| name.eq_ignore_ascii_case("qcow2"));
    if named_qcow2 || crate::disk_image::header::looks_like_qcow2(path) {
        return Some(format!(
            "{} is a qcow2 disk, and this machine's disks are raw, as it runs on the native backend.",
            path.display()
        ));
    }
    let length = std::fs::metadata(path).map_or(0, |found| found.len());
    (length == 0 || !length.is_multiple_of(SECTOR_BYTES))
        .then(|| format!("{} is not a raw disk: its size is not a whole number of sectors.", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use crate::vmm_backend::VmmBackend;

    fn native(disk: &str) -> Machine {
        Machine { vmm_backend: VmmBackend::Native, ..Machine::new("vm", "VM", disk, "/v") }
    }

    #[test]
    fn only_a_raw_disk_that_is_no_file_is_held_back() {
        let scratch = Scratch::new();
        let raw = native(&scratch.write("disk.raw", vec![0; 512]).display().to_string());
        let device = native("/dev/null");
        let gone = native("/nowhere/disk.raw");
        for machine in [&raw, &gone, &Machine { vmm_backend: VmmBackend::Qemu, ..device.clone() }] {
            assert_eq!(check_snapshots(machine), Ok(()));
            assert_eq!(check_growing(machine, &machine.disk), Ok(()));
        }
        assert_eq!(check_snapshots(&device).unwrap_err().0, NO_SNAPSHOTS);
        assert_eq!(check_growing(&device, &device.disk).unwrap_err().0, NO_GROWING);
    }

    #[test]
    fn the_native_backend_is_offered_where_it_can_start_the_machine() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine { kind: Kind::Plain, ..native("/m/disk.raw") };
        assert_eq!(check_native(&context, &machine).unwrap_err().0, NO_PROGRAM);
        crate::testing::with_native_backend(&scratch, &context);
        check_native(&context, &machine).unwrap();
        let drive = Some(crate::machine::SystemDrive::new("ata-Drive_1", "table"));
        let on_drive = Machine { system_drive: drive, ..machine.clone() };
        assert_eq!(check_native(&context, &on_drive).unwrap_err().0, NOT_FROM_DRIVE);
        let mac = Machine { opencore: "/m/opencore.qcow2".into(), ..machine.clone() };
        assert_eq!(check_native(&context, &mac).unwrap_err().0, NOT_THIS_KIND);
        let ubuntu = Machine { kind: Kind::Linux, ..machine.clone() };
        assert_eq!(check_native(&context, &ubuntu).unwrap_err().0, NO_UBUNTU);
        let mut fedora = context.clone();
        fedora.paths.firmware.code = scratch.write("firmware/CODE.qcow2", b"QFI\xfb");
        assert!(check_native(&fedora, &machine).unwrap_err().0.contains("raw .fd"));
        scratch.write("firmware/CODE.fd", "code");
        check_native(&fedora, &machine).unwrap();
    }

    #[test]
    fn a_disk_the_backend_can_not_read_is_named_before_a_start() {
        assert_eq!(disk_problem(&native("/m/disk.raw")), None);
        assert_eq!(disk_problem(&Machine::new("vm", "VM", "/m/disk.raw", "/v")), None, "QEMU's are qcow2");
        let mut moved = native("/m/disk.raw");
        moved.extra_disks = vec![crate::machine::ExtraDisk::attached("/m/disk-2.qcow2".into())];
        let said = disk_problem(&moved).unwrap();
        assert!(
            said.starts_with("/m/disk-2.qcow2 is a qcow2 disk") && said.contains("set vm backend native")
        );
    }
}
