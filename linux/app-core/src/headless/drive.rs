//! `system-drive`, the setting that has a Windows machine start from a drive of this PC in place of its
//! disk image, and what a terminal says of such a machine. The checks and the change are the app's own:
//! see [`crate::system_drive`].

use crate::agent::read_token;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::host_drives::system_drive::system_drive_problems;
use crate::machine::Machine;
use crate::system_drive::{first_steps, needs_image, use_drive, use_image};
use crate::tasks::{State, status};
use std::io::Write;

pub(super) const SETTING: &str = "system-drive";
const NO_DRIVE: &str = "none";
/// What `show` says of a setting that is for the image's Windows only.
pub(super) const NOT_USED: &str = "not used, as it starts from a drive";
/// The settings that a start puts in Windows, and those about the disk image. Such a machine has neither
/// until it is set back to its image, which has them as they were.
const FOR_AN_IMAGE: [&str; 12] = [
    "window-speed",
    "dlss",
    "remote-desktop",
    "ssh",
    "vendor-id",
    crate::remote_view::SETTING,
    crate::app_windows::SETTING,
    "auto-snapshot",
    super::change::START_SNAPSHOTS,
    super::change::VIRTIO_DISK,
    "throwaway",
    "backing-files",
];

/// Refuses a setting that such a machine doesn't have.
pub(super) fn refuse_setting(machine: &Machine, key: &str) -> Result<()> {
    if FOR_AN_IMAGE.contains(&key) {
        needs_image(machine, &format!("{key} can't be changed"))
    } else {
        Ok(())
    }
}

/// `set NAME system-drive DRIVE`, or `none`. What to do in that Windows first is said with the token its
/// agent needs, as nothing can be put on the drive from here.
pub(super) fn set(context: &Context, machine: &mut Machine, value: &str, out: &mut dyn Write) -> Result<()> {
    if value.eq_ignore_ascii_case(NO_DRIVE) {
        use_image(context, machine)?;
        writeln!(out, "{} starts from its disk image, which is as it was left.", machine.name)?;
        return Ok(());
    }
    use_drive(context, machine, value)?;
    let file = machine.token_file(context);
    let token = read_token(context, machine)
        .ok_or_else(|| Failure(format!("Its agent's token could not be read from {}.", file.display())))?;
    let drive = machine.system_drive.as_ref().map_or("", |system| &system.id);
    writeln!(out, "{} starts from the drive {drive} from now on.\n", machine.name)?;
    writeln!(out, "{}\n", first_steps(context))?;
    writeln!(out, "The token is {token}")?;
    writeln!(out, "This PC keeps it in {}", file.display())?;
    Ok(())
}

/// The drive, and while the machine is off, what stands against a start from it now.
pub(super) fn show(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    let Some(system) = &machine.system_drive else { return Ok(()) };
    super::change::line(out, SETTING, &system.drive().title())?;
    // Its own QEMU has the drive while it runs.
    if status(context, machine).state != State::Off {
        return Ok(());
    }
    let against = system_drive_problems(context, machine);
    if against.is_empty() {
        writeln!(out, "Nothing seen from here stands against a start from it.")?;
    }
    for problem in against {
        writeln!(out, "It can't start from it now: {problem}")?;
    }
    Ok(())
}
