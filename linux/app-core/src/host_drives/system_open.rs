//! Taking the drive a machine starts from, for as long as it runs. The names, sysfs and udev were judged
//! before; here the drive that was opened is asked itself whether it is the one that was chosen, before
//! any program that could write to it is given it.

use super::partitions::guid_bytes;
use super::system_drive::{Sectors, StartDrive, kernel_name, sector_problem, system_drive_problems};
use super::{SECTOR_BYTES, open_drive_to, saved_session};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::{Machine, SystemDrive};
use crate::usb::sysfs_text;
use rustix::fs::{fstat, major, minor};
use std::fs::{self, File};
use std::io::{Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt, FileTypeExt};

/// A GPT's header is in the drive's second sector, with these first and the table's GUID further on.
const GPT_SIGNATURE: &[u8] = b"EFI PART";
const GPT_GUID_AT: usize = 56;
const GUID_BYTES: usize = 16;
/// The drive is open for direct reads, which need whole sectors to an address of their size.
const PAGE: usize = 4096;

#[repr(align(4096))]
struct Pages([u8; 2 * PAGE]);

/// The GUID in the partition table of what `file` is open on.
fn table_guid(file: &File, logical: u32) -> Option<[u8; GUID_BYTES]> {
    let header = usize::try_from(logical).ok().filter(|at| *at <= PAGE)?;
    let mut pages = Box::new(Pages([0; 2 * PAGE]));
    file.read_exact_at(&mut pages.0, 0).ok()?;
    let table = &pages.0[header..];
    if !table.starts_with(GPT_SIGNATURE) {
        return None;
    }
    table[GPT_GUID_AT..GPT_GUID_AT + GUID_BYTES].try_into().ok()
}

fn changed(id: &str) -> Failure {
    Failure(format!(
        "The drive {id} is not the one that was looked at a moment ago, so nothing was started. Look at \
         what is plugged in, and start again."
    ))
}

/// Whether the opened drive is the one this machine was set to start from, as large as the kernel says
/// and with sectors of the size the guest is shown.
fn is_the_one(file: &mut File, system: &SystemDrive, bytes: u64, sectors: Sectors) -> bool {
    let size = file.seek(SeekFrom::End(0)).and_then(|size| file.rewind().map(|()| size));
    let chosen = guid_bytes(&system.table);
    size.is_ok_and(|size| size == bytes && size > 0)
        && chosen.is_some()
        && table_guid(file, sectors.logical) == chosen
}

fn session_saved(id: &str) -> Failure {
    Failure(format!(
        "The Windows on the drive {id} saved its session there when it was last turned off, as hibernation \
         and Fast Startup do. Taken up on other hardware, it could damage what is on the drive. Start this PC \
         from the drive, run powercfg /hibernate off there as administrator, and shut it down."
    ))
}

/// Opens the drive for this start and nobody else, or says why it can't be. `planned` is what the line
/// QEMU gets was made from, which must still hold.
pub(super) fn open(context: &Context, machine: &Machine, planned: &StartDrive) -> Result<OwnedFd> {
    let system = machine
        .system_drive
        .as_ref()
        .filter(|system| system.drive() == planned.drive)
        .ok_or_else(|| changed(&planned.drive.id))?;
    if let Some(problem) = system_drive_problems(context, machine).into_iter().next() {
        return Err(Failure(problem));
    }
    let name = kernel_name(context, &system.id).ok_or_else(|| changed(&system.id))?;
    if let Some(problem) = sector_problem(&system.id, &name, planned.sectors) {
        return Err(Failure(problem));
    }
    let sectors = planned.sectors.ok_or_else(|| changed(&system.id))?;
    if StartDrive::read(context, system) != *planned {
        return Err(changed(&system.id));
    }
    let opened = open_drive_to(context, &planned.drive, true)?;
    let file = File::from(checked(context, system, &name, sectors, opened)?);
    if saved_session::is_on(context, &name, &file) {
        return Err(session_saved(&system.id));
    }
    Ok(file.into())
}

/// Looks at the drive as a start would, without being able to write to it, and lets go of it again. The
/// kernel then has its say too: what sysfs doesn't show, as a pool the drive is part of, holds it from
/// being taken. A session saved on it is left to the start, as the user turns that off on the same visit
/// to that Windows as the token goes in.
pub fn look(context: &Context, system: &SystemDrive) -> Result<()> {
    let node = context.drive_ids.join(&system.id);
    // A start refuses anything else, and it has the last word.
    if !fs::metadata(node).is_ok_and(|found| found.file_type().is_block_device()) {
        return Ok(());
    }
    let name = kernel_name(context, &system.id).ok_or_else(|| changed(&system.id))?;
    let sectors = StartDrive::read(context, system).sectors.ok_or_else(|| changed(&system.id))?;
    let opened = open_drive_to(context, &system.drive(), false)?;
    checked(context, system, &name, sectors, opened).map(drop)
}

/// What was opened, if it's the drive the kernel calls `name` and the one that was chosen.
fn checked(
    context: &Context,
    system: &SystemDrive,
    name: &str,
    sectors: Sectors,
    opened: OwnedFd,
) -> Result<OwnedFd> {
    let folder = context.block_devices.join(name);
    let device = fstat(&opened).map_err(std::io::Error::from)?.st_rdev;
    let same_device = format!("{}:{}", major(device), minor(device)) == sysfs_text(&folder.join("dev"));
    let bytes = sysfs_text(&folder.join("size")).parse::<u64>().unwrap_or(0) * SECTOR_BYTES;
    let mut file = File::from(opened);
    if !same_device || !is_the_one(&mut file, system, bytes, sectors) {
        return Err(changed(&system.id));
    }
    Ok(file.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    const TABLE: &str = "c4a1d5f2-0b7e-4c36-9b52-6a0f8d1e2c33";
    const SMALL: Sectors = Sectors { logical: 512, physical: 4096 };
    const LARGE: Sectors = Sectors { logical: 4096, physical: 4096 };

    /// A drive's first sectors with a table of this GUID, its header where `logical` puts it.
    fn drive_with(scratch: &Scratch, table: &str, logical: usize) -> File {
        let mut bytes = vec![0; 16 * PAGE];
        bytes[logical..logical + GPT_SIGNATURE.len()].copy_from_slice(GPT_SIGNATURE);
        bytes[logical + GPT_GUID_AT..][..GUID_BYTES].copy_from_slice(&guid_bytes(table).unwrap());
        File::open(scratch.write("drive", bytes)).unwrap()
    }

    fn chosen(table: &str) -> SystemDrive {
        SystemDrive::new("ata-Disk_1", table)
    }

    #[test]
    fn the_drive_with_the_chosen_table_is_the_one_with_either_size_of_sectors() {
        let scratch = Scratch::new();
        for sectors in [SMALL, LARGE] {
            let mut file = drive_with(&scratch, TABLE, sectors.logical as usize);
            assert!(is_the_one(&mut file, &chosen(TABLE), 16 * PAGE as u64, sectors));
        }
    }

    #[test]
    fn a_drive_with_another_table_another_size_or_no_table_is_not() {
        let scratch = Scratch::new();
        let whole = 16 * PAGE as u64;
        let mut file = drive_with(&scratch, "00000000-0b7e-4c36-9b52-6a0f8d1e2c33", 512);
        assert!(!is_the_one(&mut file, &chosen(TABLE), whole, SMALL), "another drive's table");
        let mut file = drive_with(&scratch, TABLE, 512);
        assert!(!is_the_one(&mut file, &chosen(TABLE), whole + 512, SMALL), "another size");
        assert!(!is_the_one(&mut file, &chosen(TABLE), whole, LARGE), "the table isn't there");
        assert!(!is_the_one(&mut file, &chosen("no GUID"), whole, SMALL), "nothing to compare with");
        let mut empty = File::open(scratch.write("empty", vec![0; 16 * PAGE])).unwrap();
        assert!(!is_the_one(&mut empty, &chosen(TABLE), whole, SMALL), "no table at all");
        let mut nothing = File::open(scratch.write("nothing", "")).unwrap();
        assert!(!is_the_one(&mut nothing, &chosen(TABLE), 0, SMALL));
    }
}
