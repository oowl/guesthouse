//! A whole drive of this PC as what a Windows machine starts from: finding the one the user means, and
//! everything that stands against it. All of it is judged when the drive is chosen and again at each
//! start, and [`super::system_open`] looks once more at the very drive it opened.

use super::partitions::guid_bytes;
use super::{HostDrive, HostPartition, PARTITION_FILE, Uses, can_open, host_drives, is_offered, udev_value};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::gpu_maker::GpuMaker;
use crate::machine::{Drive, Machine, SystemDrive, load_all, sorted_names};
use crate::usb::sysfs_text;
use std::fs;
use std::path::{Path, PathBuf};

const GPT: &str = "gpt";
/// The type of the partition a PC's firmware starts an operating system from.
const EFI_PARTITION: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
/// What udev calls the filesystems Windows is installed on, the second when it's locked.
const WINDOWS_FILESYSTEMS: [&str; 2] = ["ntfs", "BitLocker"];
const NVME: &str = "nvme";
/// QEMU's NVMe controller has formats of these two, and its SATA disks only of the first.
const SMALL_SECTOR: u32 = 512;
const LARGE_SECTOR: u32 = 4096;
/// The largest QEMU takes for a disk's physical sectors.
const LARGEST_PHYSICAL: u32 = 2 << 20;
/// AMD's and Intel's drivers are installed in Windows, where NVIDIA's are only files in a folder that
/// nothing but a virtual machine reads.
const FOR_NVIDIA: &str = "Only a machine on an NVIDIA card can start from a drive of this PC. Another maker's \
                          driver would have to be installed in that Windows, which also starts this PC.";
/// How deep volumes on volumes are followed. LVM on LUKS on RAID is three.
const MOST_LAYERS: usize = 8;

/// The sizes of a drive's sectors, which its partition table and file systems are laid out in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sectors {
    pub logical: u32,
    pub physical: u32,
}

/// What a window says of a drive a machine is to start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Fits,
    /// Only the udev rule is missing.
    NeedsAccess,
    Refused(String),
}

/// How a drive goes on the guest's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartDrive {
    pub drive: Drive,
    /// On an NVMe controller, as on the PC. Any other drive is on SATA, whose driver every Windows has.
    pub nvme: bool,
    /// None if they can't be read, and then nothing opens the drive.
    pub sectors: Option<Sectors>,
}

impl StartDrive {
    pub fn read(context: &Context, system: &SystemDrive) -> Self {
        let kernel_name = kernel_name(context, &system.id).unwrap_or_default();
        Self { drive: system.drive(), nvme: is_nvme(&kernel_name), sectors: sectors(context, &kernel_name) }
    }
}

fn is_nvme(kernel_name: &str) -> bool {
    kernel_name.starts_with(NVME)
}

fn sectors(context: &Context, kernel_name: &str) -> Option<Sectors> {
    let queue = context.block_devices.join(kernel_name).join("queue");
    let read = |name: &str| sysfs_text(&queue.join(name)).parse::<u32>().ok().filter(|size| *size > 0);
    Some(Sectors { logical: read("logical_block_size")?, physical: read("physical_block_size")? })
}

/// Where a drive's name leads, or nothing if it isn't plugged in.
fn real_node(context: &Context, id: &str) -> Option<PathBuf> {
    fs::canonicalize(context.drive_ids.join(id)).ok()
}

/// What the kernel calls the drive now.
pub(super) fn kernel_name(context: &Context, id: &str) -> Option<String> {
    Some(real_node(context, id)?.file_name()?.to_string_lossy().into_owned())
}

/// Whether two names are the same drive: the same name, or two names the PC has for one.
pub(super) fn same_drive(context: &Context, one: &str, other: &str) -> bool {
    one == other || real_node(context, one).is_some_and(|node| real_node(context, other) == Some(node))
}

/// The machine of these that starts from the drive `id`.
pub(super) fn started_by<'a>(context: &Context, id: &str, machines: &'a [Machine]) -> Option<&'a Machine> {
    machines
        .iter()
        .find(|machine| machine.system_drive.as_ref().is_some_and(|own| same_drive(context, &own.id, id)))
}

fn has_beside(context: &Context, id: &str, machine: &Machine) -> bool {
    machine.drives.iter().any(|drive| same_drive(context, &drive.id, id))
}

/// The drive the user means, by any path that leads to it or its name under `/dev/disk/by-id`, as one
/// a machine can keep. Nothing is opened.
pub fn find(context: &Context, given: &str) -> Result<HostDrive> {
    let given = given.trim();
    let path = if given.contains('/') { PathBuf::from(given) } else { context.drive_ids.join(given) };
    let no_such = || {
        Failure(format!(
            "There is no drive {given} on this PC. Give its name under /dev/disk/by-id, or a path such as \
             /dev/sdb. lsblk lists the drives."
        ))
    };
    let real = fs::canonicalize(&path).map_err(|_| no_such())?;
    let name = real.file_name().ok_or_else(no_such)?.to_string_lossy().into_owned();
    if context.block_devices.join(&name).join(PARTITION_FILE).exists() {
        return Err(Failure(format!(
            "{given} is a partition. A machine starts from a whole drive, so give the drive it is on."
        )));
    }
    // The same file name elsewhere isn't the drive, so where the kept name leads is compared too.
    let found = host_drives(context).into_iter().find(|host| host.kernel_name == name);
    let found = found.filter(|host| real_node(context, &host.id).as_deref() == Some(&*real));
    found.ok_or_else(|| {
        let device = context.block_devices.join(&name).exists();
        Failure(if device && !is_offered(&name) {
            format!("{given} is not a drive of its own but one made of others or of a file.")
        } else if device {
            format!("{given} has no name under /dev/disk/by-id that stays with it, or nothing in it.")
        } else {
            format!("{given} is not a drive.")
        })
    })
}

/// Everything that stands against starting `machine` from `host`, first what the user must see first.
/// `others` are all the other machines, running or not.
fn against(context: &Context, machine: &Machine, host: &HostDrive, others: &[Machine]) -> Vec<String> {
    let id = &host.id;
    let mut found = Vec::new();
    if runs_this_pc(context, host) {
        found.push(format!("This PC itself runs from the drive {id}, so no machine can start from it."));
    } else if let Some(reason) = &host.in_use {
        found.push(format!(
            "The drive {id} is {reason}. This PC has to let go of it before a machine can start from it."
        ));
    }
    if let Some(other) = started_by(context, id, others) {
        found.push(format!("{} starts from the drive {id}. Only one machine can.", other.name));
    }
    if let Some(other) = others.iter().find(|other| has_beside(context, id, other)) {
        found.push(format!("{} has the drive {id} beside its disk. Take it out there first.", other.name));
    }
    if has_beside(context, id, machine) {
        found.push(format!("This machine has the drive {id} beside its disk. Take it out there first."));
    }
    if sysfs_text(&context.block_devices.join(&host.kernel_name).join("ro")) == "1" {
        found.push(format!("The drive {id} can only be read, and Windows writes to the drive it runs from."));
    }
    found.extend(sector_problem(id, &host.kernel_name, sectors(context, &host.kernel_name)));
    found
}

/// Why a guest can't be shown the drive's real sectors. Shown others, it would read its partition table
/// in the wrong place, and write in the wrong places too.
pub(super) fn sector_problem(id: &str, kernel_name: &str, sectors: Option<Sectors>) -> Option<String> {
    let Some(Sectors { logical, physical }) = sectors else {
        return Some(format!("This PC does not say how large the sectors of the drive {id} are."));
    };
    let on_sata = !is_nvme(kernel_name);
    let logical_fits = logical == SMALL_SECTOR || logical == LARGE_SECTOR && !on_sata;
    let physical_fits = physical.is_power_of_two() && (logical..=LARGEST_PHYSICAL).contains(&physical);
    if logical_fits && physical_fits {
        return None;
    }
    let kind = if on_sata { "a SATA or USB drive" } else { "an NVMe drive" };
    Some(format!(
        "The drive {id} has sectors of {logical} bytes, {physical} on the medium, which QEMU can't show a \
         guest on {kind}."
    ))
}

/// What the user can do about a drive that isn't theirs to open. The app never asks for root itself.
fn access_problem(context: &Context, host: &HostDrive) -> Option<String> {
    if can_open(context, &Drive::new(host.id.clone())) {
        return None;
    }
    let start = format!("This user can't read and write the drive {}.", host.id);
    Some(match host.access_command() {
        Ok(command) => format!(
            "{start} One udev rule allows it, for this user alone. It lets every program of this user write \
             to the drive too. To add it, run:\n{command}"
        ),
        Err(failure) => format!("{start} {}", failure.0),
    })
}

/// Whether the drive holds this PC's own root, itself or under volumes.
fn runs_this_pc(context: &Context, host: &HostDrive) -> bool {
    let uses = Uses::read(context);
    let roots: Vec<_> = uses.mounts.iter().filter(|mount| mount.point == "/").collect();
    let mut layer: Vec<String> = vec![host.kernel_name.clone()];
    layer.extend(host.partitions.iter().map(|part| part.kernel_name.clone()));
    for _ in 0..MOST_LAYERS {
        let mut above = Vec::new();
        for name in &layer {
            let folder = folder_of(context, &host.kernel_name, name);
            let device = sysfs_text(&folder.join("dev"));
            let volume = sysfs_text(&folder.join("dm/name"));
            let nodes = [format!("/dev/{name}"), format!("/dev/mapper/{volume}")];
            if roots.iter().any(|root| root.device == device || nodes.contains(&root.source)) {
                return true;
            }
            above.extend(sorted_names(&folder.join("holders")));
        }
        layer = above;
    }
    false
}

/// A block device's folder in sysfs. A partition's is in its drive's.
fn folder_of(context: &Context, disk: &str, name: &str) -> PathBuf {
    let inside = context.block_devices.join(disk).join(name);
    if inside.is_dir() { inside } else { context.block_devices.join(name) }
}

fn device_number(context: &Context, folder: &Path) -> String {
    sysfs_text(&context.block_devices.join(folder).join("dev"))
}

/// The GUID of the drive's partition table, as udev read it.
fn table_of(context: &Context, host: &HostDrive) -> String {
    let device = device_number(context, Path::new(&host.kernel_name));
    if udev_value(context, &device, "ID_PART_TABLE_TYPE") != GPT {
        return String::new();
    }
    udev_value(context, &device, "ID_PART_TABLE_UUID")
}

/// Why no Windows can start from what is on the drive.
fn no_windows(context: &Context, host: &HostDrive) -> Option<String> {
    let id = &host.id;
    if guid_bytes(&table_of(context, host)).is_none() {
        return Some(format!(
            "The drive {id} has no GPT partition table. A machine starts with UEFI, and Windows only starts \
             that way from a GPT drive."
        ));
    }
    let is_efi = |part: &HostPartition| {
        let device = device_number(context, &Path::new(&host.kernel_name).join(&part.kernel_name));
        udev_value(context, &device, "ID_PART_ENTRY_TYPE") == EFI_PARTITION
    };
    if !host.partitions.iter().any(is_efi) {
        return Some(format!(
            "The drive {id} has no EFI partition, so nothing starts from it. The boot files of a Windows on \
             it are on another drive of this PC."
        ));
    }
    let on_it = |part: &HostPartition| WINDOWS_FILESYSTEMS.contains(&part.filesystem.as_str());
    (!host.partitions.iter().any(on_it)).then(|| format!("There is no Windows on the drive {id}."))
}

fn all_others(context: &Context, machine: &Machine) -> Vec<Machine> {
    load_all(context).0.into_iter().filter(|other| other.id != machine.id).collect()
}

fn needs_nvidia(machine: &Machine) -> Option<String> {
    (machine.windows_maker() != Some(GpuMaker::Nvidia)).then(|| FOR_NVIDIA.to_owned())
}

/// The first thing that stands against starting `machine` from `host`, but for this user's access.
fn unfit(context: &Context, machine: &Machine, host: &HostDrive, others: &[Machine]) -> Option<String> {
    against(context, machine, host, others).into_iter().next().or_else(|| no_windows(context, host))
}

/// The drive the user gave as this machine can keep it, or the first thing that stands against it.
pub fn choose(context: &Context, machine: &Machine, given: &str) -> Result<SystemDrive> {
    if let Some(problem) = needs_nvidia(machine) {
        return Err(Failure(problem));
    }
    let host = find(context, given)?;
    // Access is last, as a rule for a drive that can't be used anyway would be of no use.
    let problem = unfit(context, machine, &host, &all_others(context, machine))
        .or_else(|| access_problem(context, &host));
    match problem {
        Some(problem) => Err(Failure(problem)),
        None => Ok(SystemDrive::new(host.id.clone(), table_of(context, &host))),
    }
}

/// Each of this PC's drives, with whether `machine` can be set to start from it.
pub fn offer(context: &Context, machine: &Machine) -> Vec<(HostDrive, Standing)> {
    let others = all_others(context, machine);
    let standing = |host: &HostDrive| {
        let problem = needs_nvidia(machine).or_else(|| unfit(context, machine, host, &others));
        match problem {
            Some(problem) => Standing::Refused(problem),
            None if access_problem(context, host).is_some() => Standing::NeedsAccess,
            None => Standing::Fits,
        }
    };
    let drives = host_drives(context).into_iter();
    drives.map(|host| (host.clone(), standing(&host))).collect()
}

/// How the drive this machine starts from stands now, or nothing for a machine with an image.
pub fn standing(context: &Context, machine: &Machine) -> Option<Standing> {
    machine.system_drive.as_ref()?;
    let (unfit, access) = stands_against(context, machine);
    Some(match unfit.into_iter().next() {
        Some(problem) => Standing::Refused(problem),
        None if access.is_some() => Standing::NeedsAccess,
        None => Standing::Fits,
    })
}

/// Why the drive this machine starts from can't be used now. Empty for a machine with an image.
pub fn system_drive_problems(context: &Context, machine: &Machine) -> Vec<String> {
    let (mut found, access) = stands_against(context, machine);
    found.extend(access);
    found
}

/// What stands against the drive itself, and then this user's access to it.
fn stands_against(context: &Context, machine: &Machine) -> (Vec<String>, Option<String>) {
    let only = |problem: String| (vec![problem], None);
    let Some(system) = &machine.system_drive else { return (Vec::new(), None) };
    let id = &system.id;
    if !system.partitions.is_empty() {
        return only(format!(
            "This machine was set to start from some partitions of the drive {id}, and this version of \
             Guesthouse only starts one from a whole drive. Set it back to its disk image, or choose a drive."
        ));
    }
    if !system.is_whole_and_known() {
        return only(format!(
            "An earlier version of Guesthouse set this machine to start from the drive {id}. Choose the drive \
             once more, so this one notes which it is: guesthouse-vm set {} system-drive {id}",
            machine.id
        ));
    }
    if let Some(problem) = needs_nvidia(machine) {
        return only(problem);
    }
    let missing = || {
        only(format!(
            "The drive {id}, which this machine starts from, is missing. Plug it in again, or set the \
             machine back to its disk image."
        ))
    };
    let Some(name) = kernel_name(context, id) else { return missing() };
    let host = match find(context, id) {
        Ok(host) if host.kernel_name == name => host,
        Ok(_) => return missing(),
        Err(failure) => return only(failure.0),
    };
    let mut found = against(context, machine, &host, &all_others(context, machine));
    if table_of(context, &host) != system.table {
        found.insert(
            0,
            format!(
                "The drive {id} is not the one this machine was set to start from, as its partition table is \
                 another. If it is the right drive, choose it again in the machine's settings."
            ),
        );
    }
    (found, access_problem(context, &host))
}

#[cfg(test)]
pub(crate) mod tests;
