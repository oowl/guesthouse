//! `disk`: manage extra virtual disks on a machine that is off.

use super::args::DiskChange;
use crate::context::Context;
use crate::disk_image::disk_size_gib;
use crate::disk_image::format::DiskFormat;
use crate::extra_disks::{add_virtual_disk, attach_virtual_disk, grow_virtual_disk, remove_virtual_disk};
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use std::io::Write;
use std::path::Path;

fn gib_word(text: &str) -> Result<u32> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    text.parse().ok().filter(|_| digits).ok_or_else(|| Failure::new("Size must be a whole number of GiB."))
}

pub(super) fn run(
    context: &Context,
    mut machine: Machine,
    change: &DiskChange<'_>,
    out: &mut dyn Write,
) -> Result<()> {
    match change {
        DiskChange::List => {
            if machine.extra_disks.is_empty() {
                return Ok(writeln!(out, "{} has no extra virtual disks.", machine.name)?);
            }
            for disk in &machine.extra_disks {
                match disk_size_gib(&disk.path, DiskFormat::of(&machine, &disk.path)) {
                    Ok(size) => writeln!(out, "{} ({size} GiB)", disk.path)?,
                    Err(_) => writeln!(out, "{} (missing)", disk.path)?,
                }
            }
            Ok(())
        }
        DiskChange::Add { gib, folder } => {
            let gib = gib_word(gib)?;
            let added = add_virtual_disk(context, &mut machine, gib, folder.map(Path::new))?;
            Ok(writeln!(out, "Added {} ({gib} GiB).", added.path)?)
        }
        DiskChange::Attach { path } => {
            let attached = attach_virtual_disk(context, &mut machine, path)?;
            Ok(writeln!(out, "Attached {}.", attached.path)?)
        }
        DiskChange::Grow { path, gib } => {
            let gib = gib_word(gib)?;
            grow_virtual_disk(context, &machine, path, gib)?;
            Ok(writeln!(out, "Grew {path} to {gib} GiB.")?)
        }
        DiskChange::Remove { path, delete } => {
            remove_virtual_disk(context, &mut machine, path, *delete)?;
            let verb = if *delete { "Removed and deleted" } else { "Detached" };
            Ok(writeln!(out, "{verb} {path}.")?)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::headless::run;
    use crate::machine::Machine;
    use crate::testing::{Scratch, scratch_context};
    use std::fs;
    use std::path::Path;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn say(context: &crate::context::Context, command: &str) -> String {
        let mut out = Vec::new();
        run(context, &words(command), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn cli_disk_and_iso_commands_round_trip() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let disk = context.paths.machines.join("win/disk.qcow2");
        let vars = context.paths.machines.join("win/vars.fd");
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        Machine::new("win", "Win", &disk.to_string_lossy(), &vars.to_string_lossy()).save(&context).unwrap();

        let iso = scratch.write("tools.iso", "disc");
        say(&context, &format!("set win iso {}", iso.display()));
        assert!(say(&context, "show win").contains(&iso.display().to_string()));
        say(&context, "set win iso none");
        assert!(!say(&context, "show win").contains("iso:"));

        assert!(say(&context, "disk win list").contains("no extra virtual disks"));
        let added = say(&context, "disk win add 1");
        let extra = context.paths.machines.join("win/disk-2.qcow2");
        assert!(added.contains(&extra.display().to_string()), "{added}");
        assert!(say(&context, "disk win list").contains("1 GiB"));

        say(&context, &format!("disk win grow {} 2", extra.display()));
        assert!(say(&context, "disk win list").contains("2 GiB"));

        say(&context, &format!("disk win remove {}", extra.display()));
        assert!(extra.exists());
        say(&context, &format!("disk win attach {}", extra.display()));
        say(&context, &format!("disk win remove {} --delete", extra.display()));
        assert!(!Path::new(&extra).exists());
    }
}
