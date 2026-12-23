//! A native machine's disks: which images `guesthouse-vmm` takes, and its words for each of them.

use super::linux_gpu_boot;
use crate::disk_image::header::looks_like_qcow2;
use crate::failure::{Failure, Result};
use crate::host_drives::FIRST_DRIVE_FD;
use crate::machine::Drive;
use crate::vm_args::{Boot, THROWAWAY_FDS, UbuntuBoot, VmPlan};
use std::fs;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

/// Where the VMM finds a throwaway run's file, as QEMU finds its overlay.
const SCRATCH_FD: RawFd = THROWAWAY_FDS[0];

pub(super) fn is_qcow2_extension(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("qcow2"))
}

fn is_named_qcow2(path: &Path) -> bool {
    is_qcow2_extension(path) || fs::read_link(path).is_ok_and(|target| is_qcow2_extension(&target))
}

fn validate_raw_disk(path: &Path, role: &str) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if is_named_qcow2(path) {
        return Err(Failure(format!(
            "Native guesthouse-vmm requires raw disk images, but {role} '{}' is a .qcow2 image. \
             Use the QEMU backend for this machine: a disk converted to raw by hand loses every snapshot in it.",
            path.display()
        )));
    }
    // Written by a guest that had the disk as a raw one, or an image that isn't raw under another name.
    // QEMU would go by those bytes, and open whatever file they name.
    if looks_like_qcow2(path) {
        return Err(Failure(format!(
            "The start of {role} '{}' was overwritten: it is a raw disk, and now begins as a .qcow2 image \
             does. Put back a copy of the disk from before, and don't use it with QEMU.",
            path.display()
        )));
    }
    Ok(())
}

/// Validates that every primary, extra, throwaway, scratch, and Linux GPU driver/setup disk in
/// `plan` is raw (never `.qcow2` by extension or `QFI\xfb` magic, and never a backing chain).
pub(crate) fn validate_raw_disks(plan: &VmPlan) -> Result<()> {
    if !plan.backing_files.is_empty() {
        return Err(Failure::new(
            "Native guesthouse-vmm requires standalone raw disk images and does not support .qcow2 backing chains. \
             Use the QEMU backend for this machine: a disk converted to raw by hand loses every snapshot in it.",
        ));
    }
    if let Some(ref throwaway) = plan.throwaway {
        validate_raw_disk(Path::new(throwaway), "throwaway disk")?;
    }
    if !plan.disk.is_empty() {
        validate_raw_disk(Path::new(&plan.disk), "primary disk")?;
    }
    for extra in &plan.extra_disks {
        validate_raw_disk(Path::new(&extra.path), "extra disk")?;
    }
    if let Some(ref scratch) = plan.scratch_disk {
        validate_raw_disk(Path::new(scratch), "scratch disk")?;
    }
    match linux_gpu_boot(&plan.boot) {
        Some(UbuntuBoot::WithGpu { image, .. }) => validate_raw_disk(image, "NVIDIA driver image")?,
        Some(UbuntuBoot::Amd(amd)) => {
            if let Some(setup_image) = amd.setup_image.as_deref() {
                validate_raw_disk(setup_image, "Linux GPU setup image")?;
            }
        }
        Some(UbuntuBoot::NoGpu { .. }) | None => {}
    }
    Ok(())
}

pub(super) fn resolve_raw_extra_disk(path: &Path, role: &str) -> Result<PathBuf> {
    validate_raw_disk(path, role)?;
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        let canonical = fs::canonicalize(path).map_err(|err| {
            Failure(format!("Native guesthouse-vmm could not resolve {role} '{}': {err}", path.display()))
        })?;
        validate_raw_disk(&canonical, role)?;
        return Ok(canonical);
    }
    Ok(path.to_path_buf())
}

fn virtio_disk_spec(path: &Path, serial: &str, read_only: bool) -> String {
    serde_json::json!({
        "path": path.display().to_string(),
        "read_only": read_only,
        "controller": "virtio-blk",
        "serial": serial,
    })
    .to_string()
}

/// A drive of the host's, which the app leaves open in `guesthouse-vmm` where QEMU finds it too
/// ([`crate::host_drives::OpenDrives`]): a whole one as its device, and some of its partitions as the
/// socket of the disk made around them. No throwaway or flush mode is for such a disk.
fn host_drive_spec(at: usize, drive: &Drive, controller: &str) -> String {
    serde_json::json!({
        "fd": FIRST_DRIVE_FD + at as RawFd,
        "kind": if drive.partitions.is_empty() { "block" } else { "nbd" },
        "controller": controller,
        "serial": host_drive_serial(drive),
    })
    .to_string()
}

/// Whether these words are of a `guesthouse-vmm` that was given this drive, or partitions of it. Its open
/// descriptors can't be read, so its order for the drive is all that shows it.
pub(crate) fn has_host_drive(words: &[Vec<u8>], drive: &Drive) -> bool {
    let serial = host_drive_serial(drive);
    crate::processes::is_native_vmm_words(words)
        && words.windows(2).filter(|pair| pair[0] == b"--disk-spec").any(|pair| {
            serde_json::from_slice::<serde_json::Value>(&pair[1])
                .is_ok_and(|spec| spec["fd"].is_i64() && spec["serial"] == serial.as_str())
        })
}

/// What the guest tells the drive apart by. It goes by the drive, so another one added or removed changes
/// nothing for it, and is a hash (FNV-1a), as QEMU's guests aren't told the drive's real number either and
/// NVMe and VirtIO have room for 20 letters.
fn host_drive_serial(drive: &Drive) -> String {
    let hash = drive
        .id
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3));
    format!("gh-{hash:016x}")
}

/// The controller the machine's own disk is on with QEMU, as a guest may have no driver for another one at
/// boot: Windows starts only from the kind it was installed on or readied for, and a Linux from what its
/// initramfs has. The extra disks and the host's drives go on the same kind.
fn controller(plan: &VmPlan) -> &'static str {
    match &plan.boot {
        Boot::Ubuntu(_) | Boot::UbuntuInstall(_) => "virtio",
        _ if plan.virtio_disk => "virtio",
        _ if plan.nvme => "nvme",
        _ => "sata",
    }
}

/// Every disk the guest gets, in the order it sees them, as `guesthouse-vmm`'s flags. `others` are images
/// of the app's own, with their serials and whether they are only read.
pub(super) fn disk_arguments(
    plan: &VmPlan,
    is_throwaway: bool,
    others: &[(PathBuf, &'static str, bool)],
) -> Vec<(&'static str, String)> {
    let controller = controller(plan);
    let mut words = Vec::new();
    let own_disk = plan.throwaway.as_deref().unwrap_or(&plan.disk);
    if !own_disk.is_empty() {
        // Said of this disk alone: what a guest writes to its extra disks and drives stays, as with QEMU.
        words.push(if is_throwaway {
            ("--disk-spec", throwaway_disk_spec(own_disk, controller))
        } else {
            ("--disk", own_disk.to_owned())
        });
    }
    words.extend(plan.extra_disks.iter().map(|extra| ("--disk", extra.path.clone())));
    let own = others.iter().map(|(path, serial, read_only)| virtio_disk_spec(path, serial, *read_only));
    words.extend(own.map(|spec| ("--disk-spec", spec)));
    // The host's drives come after everything the guest had before, so none of that changes its place.
    let drives = plan.drives.iter().enumerate().map(|(at, drive)| host_drive_spec(at, drive, controller));
    words.extend(drives.map(|spec| ("--disk-spec", spec)));
    // An install cut short starts over on a new disk, and has no other.
    let installs = matches!(plan.boot, Boot::Install { .. } | Boot::UbuntuInstall(_));
    words.extend([
        ("--disk-controller", controller.to_owned()),
        ("--disk-serial", "win0".to_owned()),
        ("--disk-queues", plan.cores.clamp(1, 4).to_string()),
        ("--disk-flush", if installs { "none" } else { "barrier" }.to_owned()),
    ]);
    words
}

/// The machine's own disk in a throwaway run, which only reads it and writes to the file the run has open
/// ([`crate::throwaway::ThrowawayRun`]). Nothing is kept of that, so nothing waits for the host's disk either.
fn throwaway_disk_spec(path: &str, controller: &str) -> String {
    serde_json::json!({
        "path": path,
        "controller": controller,
        "cow": "auto",
        "flush": "none",
        "scratch_fd": SCRATCH_FD,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fake_binaries, flag_value, flag_values};
    use super::super::{BOOT_FRAME_SOCKET, FRAME_SOCKET, NativeVmmLaunchPlan};
    use super::*;
    use crate::machine::{ExtraDisk, Kind, Machine};
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn a_raw_disk_that_begins_as_a_qcow2_is_never_sent_to_qemu() {
        let scratch = Scratch::new();
        for (name, sent) in [("disk.raw", false), ("disk", false), ("disk.qcow2", true)] {
            let disk = scratch.write(name, b"QFI\xfb\0\0\0\x03");
            let refused = validate_raw_disk(&disk, "primary disk").unwrap_err().0;
            assert_eq!(refused.contains("Use the QEMU backend"), sent, "{refused}");
            assert_eq!(refused.contains("was overwritten"), !sent, "{refused}");
        }
    }

    #[test]
    fn a_throwaway_drops_its_own_disk_only_and_an_ordinary_machine_none() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        for throwaway in [false, true] {
            let machine = Machine {
                kind: Kind::Plain,
                sound: false,
                throwaway,
                extra_disks: vec![ExtraDisk::attached("/vm/more.raw".into())],
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
            let args = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap().args;
            assert_eq!(flag_value(&args, "--disk-cow"), None, "it would be for every disk");
            assert_eq!(flag_value(&args, "--disk-flush"), Some("barrier"), "the extra disk is kept");
            if throwaway {
                let own: serde_json::Value =
                    serde_json::from_str(flag_value(&args, "--disk-spec").unwrap()).unwrap();
                assert_eq!(own["path"], "/vm/disk.raw");
                assert_eq!((&own["cow"], &own["flush"]), (&"auto".into(), &"none".into()));
                assert_eq!(flag_values(&args, "--disk"), ["/vm/more.raw"]);
                let at = |flag: &str| args.iter().position(|word| word == flag).unwrap();
                assert!(at("--disk-spec") < at("--disk"), "the machine's own disk is the first");
            } else {
                assert_eq!(flag_values(&args, "--disk"), ["/vm/disk.raw", "/vm/more.raw"]);
                assert_eq!(flag_value(&args, "--disk-spec"), None);
            }
        }
    }

    /// A disk that turned up on another controller would leave Windows without its own to start from.
    #[test]
    fn the_disk_is_on_the_controller_it_has_with_qemu() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let no_gpu = || UbuntuBoot::NoGpu { reason_file: PathBuf::new() };
        for (kind, boot, nvme, virtio_disk, native, on_qemu) in [
            (Kind::Windows, Boot::Gpu, false, false, "sata", "ide-hd,"),
            (Kind::Windows, Boot::Gpu, true, false, "nvme", "nvme,"),
            (Kind::Windows, Boot::Gpu, true, true, "virtio", "virtio-blk-pci,"),
            (Kind::Plain, Boot::Plain { iso: String::new() }, false, false, "sata", "ide-hd,"),
            (Kind::Plain, Boot::Plain { iso: String::new() }, true, false, "nvme", "nvme,"),
            (Kind::Linux, Boot::Ubuntu(no_gpu()), false, false, "virtio", "virtio-blk-pci,"),
        ] {
            let machine = Machine {
                kind,
                sound: false,
                nvme,
                virtio_disk,
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
            let qemu = plan.qemu_arguments();
            let system = qemu.iter().find(|word| word.contains("drive=hd0") || word.contains("drive=system"));
            assert!(system.unwrap().starts_with(on_qemu), "{system:?}");
            let args = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap().args;
            assert_eq!(flag_value(&args, "--disk-controller"), Some(native));
        }
    }

    /// Bubblewrap shows the VMM the disk alone, and a file made there would be in memory.
    #[test]
    fn in_bubblewrap_a_throwaway_is_handed_its_file_and_never_sees_the_disks_folder() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        for throwaway in [false, true] {
            let machine = Machine {
                kind: Kind::Plain,
                sound: false,
                throwaway,
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
            let mut native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
            native.wrap_in_bwrap(Path::new("/usr/bin/bwrap"), &plan.run_folder);
            let words = native.command_words();
            assert!(!words.iter().any(|word| word == "/vm"), "{words:?}");
            assert!(words.windows(2).any(|pair| pair == ["--bind-try", "/vm/disk.raw"]));
            assert_eq!(words[0], "/usr/bin/bwrap");
            if !throwaway {
                assert!(!words.iter().any(|word| word.contains("scratch")));
                continue;
            }
            let own: serde_json::Value =
                serde_json::from_str(flag_value(&words, "--disk-spec").unwrap()).unwrap();
            assert_eq!((&own["cow"], &own["scratch_fd"]), (&"auto".into(), &50.into()));
        }
    }

    #[test]
    fn host_drives_are_handed_open_after_every_other_disk_and_are_never_images() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let whole = Drive::new("ata-Samsung_SSD_860_S3Z");
        let parts =
            Drive { partitions: vec!["0fc63daf-8483-4772-8e79-3d69d8477de4".into()], ..Drive::new("b") };
        let specs = |native: &NativeVmmLaunchPlan| -> Vec<serde_json::Value> {
            let pairs = native.args.windows(2).filter(|pair| pair[0] == "--disk-spec");
            pairs.map(|pair| serde_json::from_str(&pair[1]).unwrap()).collect()
        };
        for (kind, boot, controller) in
            [(Kind::Windows, Boot::Gpu, "sata"), (Kind::Plain, Boot::Plain { iso: String::new() }, "sata")]
        {
            let machine = Machine {
                kind,
                sound: false,
                // The machine's own disk goes back, and the drives are written to all the same, as with QEMU.
                throwaway: true,
                ..Machine::new("driven", "Driven", "/vm/disk.raw", "/vm/vars.fd")
            };
            let bare_plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
            let bare_plan_run = bare_plan.run_folder.clone();
            let bare = specs(&NativeVmmLaunchPlan::build(&bare_plan, &machine, &bins).unwrap());
            assert_eq!(bare.len(), 1, "the machine's own disk");
            let plan = VmPlan { drives: vec![whole.clone(), parts.clone()], ..bare_plan.clone() };
            let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
            let found = specs(&native);
            assert_eq!(found[0], bare[0]);
            assert_eq!(
                found[1..],
                [
                    serde_json::json!({
                        "fd": 40, "kind": "block", "controller": controller, "serial": "gh-138c9fee58facfe9",
                    }),
                    serde_json::json!({
                        "fd": 41, "kind": "nbd", "controller": controller, "serial": "gh-af63df4c8601f1a5",
                    }),
                ]
            );
            assert!(found[1..].iter().all(|spec| spec["serial"].as_str().unwrap().len() <= 20));
            // By the drive and not by its place.
            let plan = VmPlan { drives: vec![parts.clone()], ..bare_plan };
            let alone = specs(&NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap());
            assert_eq!(alone[1]["serial"], found[2]["serial"]);
            // The window's own input socket, whichever the guest, and the USB devices behind it.
            assert_eq!(flag_value(&native.args, "--input-sock"), bare_plan_run.join("input.sock").to_str());
            assert_eq!(flag_value(&native.args, "--xhci"), Some("1"));
            // The daemon has the socket the viewer looks for, where there is one.
            let frames = if kind == Kind::Windows { BOOT_FRAME_SOCKET } else { FRAME_SOCKET };
            let run = &bare_plan_run;
            assert_eq!(flag_value(&native.args, "--frame-sock"), Some(run.join(frames).to_str().unwrap()));
        }
    }
}
