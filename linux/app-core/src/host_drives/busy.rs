//! What a start says when the kernel won't let the app have a drive to itself. The host's mounts, swap
//! and volumes are judged before a start ([`super::drive_problems`]), so by the time the open is refused
//! it's usually something else: a program with the drive open, a pool the kernel keeps it for without a
//! volume in sysfs, or something this user can't see. Each is looked for, and the first found is named.

use super::{PARTITION_FILE, host_drives, node, udev_value};
use crate::context::Context;
use crate::machine::{Drive, sorted_names};
use crate::native_vmm::has_host_drive;
use crate::processes::process_words;
use crate::usb::sysfs_text;
use std::fs;
use std::path::{Path, PathBuf};

/// What udev calls a partition or disk that is part of a ZFS pool. ZFS keeps an imported pool's disks
/// to itself without mounting anything or showing as a holder in sysfs.
const ZFS_MEMBER: &str = "zfs_member";
/// The end of what udev calls any other part of a pool or set.
const MEMBER_END: &str = "_member";

/// The disk and its partitions, by the kernel's names, each with its major and minor number.
struct Parts(Vec<(String, String)>);

impl Parts {
    fn of(context: &Context, drive: &Drive) -> Option<Self> {
        let real = fs::canonicalize(node(context, drive)).ok()?;
        let disk = real.file_name()?.to_string_lossy().into_owned();
        let folder = context.block_devices.join(&disk);
        let mut parts = vec![(disk.clone(), sysfs_text(&folder.join("dev")))];
        for name in sorted_names(&folder) {
            let partition = folder.join(&name);
            if partition.join(PARTITION_FILE).exists() {
                parts.push((name, sysfs_text(&partition.join("dev"))));
            }
        }
        Some(Self(parts))
    }

    fn disk(&self) -> &str {
        &self.0[0].0
    }

    fn nodes(&self) -> Vec<PathBuf> {
        self.0.iter().map(|(name, _)| Path::new("/dev").join(name)).collect()
    }
}

/// Why the drive `drive` is busy, as the start says it.
pub(super) fn busy(context: &Context, drive: &Drive) -> String {
    let id = &drive.id;
    let start = format!("The drive {id} is in use on this PC");
    // Mounted or taken into a volume since the start's checks, which say it best.
    let listed = host_drives(context).into_iter().find(|host| host.id == *id);
    if let Some(reason) = listed.and_then(|host| host.in_use) {
        return format!("The drive {id} is {reason}. Unmount it, or stop what else has it, and start again.");
    }
    let Some(parts) = Parts::of(context, drive) else {
        return format!("{start}. Unmount it, or stop what else has it, and start again.");
    };
    let programs = programs_with(context, drive, &parts.nodes());
    if !programs.is_empty() {
        let verb = if programs.len() == 1 { "has" } else { "have" };
        return format!("{start}: {} {verb} it open. Close it there, and start again.", programs.join(", "));
    }
    if let Some(member) = member(context, &parts) {
        return format!("{start}: {member}");
    }
    let disk = parts.disk();
    format!(
        "{start}, by something this user can't see: a program run as root, or the kernel for a pool or set \
         it is part of. sudo fuser -v /dev/{disk}* names a program, and lsblk -f /dev/{disk} what it is \
         part of."
    )
}

/// The programs this user can see with one of `nodes` open, as their name and pid. A native VMM lets nobody
/// look at what it has open, but its words say which drives it was started with.
fn programs_with(context: &Context, drive: &Drive, nodes: &[PathBuf]) -> Vec<String> {
    let mut found = Vec::new();
    for pid in sorted_names(&context.processes).into_iter().filter(|name| name.parse::<u32>().is_ok()) {
        let process = context.processes.join(&pid);
        let has_it = sorted_names(&process.join("fd"))
            .into_iter()
            .filter_map(|fd| fs::read_link(process.join("fd").join(fd)).ok())
            .any(|target| nodes.contains(&target))
            || pid
                .parse()
                .ok()
                .and_then(|pid| process_words(context, pid))
                .is_some_and(|words| has_host_drive(&words, drive));
        if has_it {
            let name = sysfs_text(&process.join("comm"));
            found.push(if name.is_empty() { format!("pid {pid}") } else { format!("{name} (pid {pid})") });
        }
    }
    found
}

/// What the drive or one of its partitions is part of, if udev says, with what to do about it.
fn member(context: &Context, parts: &Parts) -> Option<String> {
    parts.0.iter().find_map(|(name, device)| {
        let kind = udev_value(context, device, "ID_FS_TYPE");
        if kind == ZFS_MEMBER {
            return Some(format!(
                "{name} is part of a ZFS pool, which keeps the drive while it is imported. Export the pool with \
                 zpool export, and start again."
            ));
        }
        let set = kind.strip_suffix(MEMBER_END)?;
        Some(format!(
            "{name} is part of a {set} set, which may keep the drive. Stop the set, and start again."
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_drives::tests::pc_with_a_disk;
    use crate::testing::Scratch;
    use std::os::unix::fs::symlink;

    const DISK: &str = "ata-Samsung_SSD_860_S3Z";

    fn said(context: &Context) -> String {
        busy(context, &Drive::new(DISK.to_owned()))
    }

    fn open_in(scratch: &Scratch, pid: u32, name: &str, target: &str) {
        scratch.write(&format!("proc/{pid}/comm"), format!("{name}\n"));
        fs::create_dir_all(scratch.path(&format!("proc/{pid}/fd"))).unwrap();
        symlink(target, scratch.path(&format!("proc/{pid}/fd/7"))).unwrap();
    }

    #[test]
    fn a_program_with_a_partition_open_is_named_with_its_pid() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        open_in(&scratch, 4242, "gparted", "/dev/sda2");
        open_in(&scratch, 4300, "bash", "/dev/pts/1");
        let text = said(&context);
        assert!(text.contains("in use on this PC: gparted (pid 4242) has it open."), "{text}");
    }

    #[test]
    fn two_programs_are_both_named() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        open_in(&scratch, 10, "qemu-system-x86", "/dev/sda");
        open_in(&scratch, 11, "dd", "/dev/sda1");
        let text = said(&context);
        assert!(text.contains("qemu-system-x86 (pid 10), dd (pid 11) have it open"), "{text}");
    }

    #[test]
    fn a_native_vmm_is_named_by_the_drive_it_was_started_with() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        // The serial its order names the drive by is made from the drive's name.
        let spec = |serial: &str| format!(r#"{{"fd":40,"kind":"block","serial":"{serial}"}}"#);
        let vmm = |pid: u32, serial: &str| {
            scratch.write(&format!("proc/{pid}/comm"), "guesthouse-vmm\n");
            let words = ["/opt/guesthouse-vmm", "--disk-spec", &spec(serial), ""].join("\0");
            scratch.write(&format!("proc/{pid}/cmdline"), words);
        };
        vmm(20, "gh-0000000000000001");
        assert!(said(&context).contains("by something this user can't see"), "another drive's");
        vmm(21, "gh-138c9fee58facfe9");
        let text = said(&context);
        assert!(text.contains("in use on this PC: guesthouse-vmm (pid 21) has it open."), "{text}");
    }

    #[test]
    fn a_zfs_member_is_named_with_how_to_let_it_go() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        scratch.write("udev/b8:2", "E:ID_FS_TYPE=zfs_member\n");
        let text = said(&context);
        assert!(text.contains("sda2 is part of a ZFS pool"), "{text}");
        assert!(text.contains("zpool export"), "{text}");
    }

    #[test]
    fn another_set_is_named_by_its_kind() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        scratch.write("udev/b8:0", "E:ID_FS_TYPE=linux_raid_member\n");
        assert!(said(&context).contains("sda is part of a linux_raid set"), "{}", said(&context));
    }

    #[test]
    fn a_plain_file_system_is_not_taken_for_a_set() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        scratch.write("udev/b8:1", "E:ID_FS_TYPE=vfat\n");
        assert!(said(&context).contains("by something this user can't see"), "{}", said(&context));
    }

    #[test]
    fn with_nothing_to_see_it_says_how_to_look_as_root() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        let text = said(&context);
        assert!(text.contains("by something this user can't see"), "{text}");
        assert!(text.contains("sudo fuser -v /dev/sda*"), "{text}");
        assert!(text.contains("lsblk -f /dev/sda "), "{text}");
    }

    #[test]
    fn a_mount_made_since_the_checks_is_said_first() {
        let scratch = Scratch::new();
        let context = pc_with_a_disk(&scratch);
        scratch.write("mountinfo", "22 1 8:1 / /boot rw - ext4 /dev/sda1 rw\n");
        open_in(&scratch, 4242, "gparted", "/dev/sda2");
        let text = said(&context);
        assert!(text.contains("sda1 is mounted at /boot"), "{text}");
    }
}
