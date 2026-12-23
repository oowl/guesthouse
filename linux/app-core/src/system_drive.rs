//! Setting a machine to start from a drive of this PC, and back to its disk image. The image and all
//! that goes with it are never touched: what the drive's Windows needs of its own is in a folder for
//! that drive (see [`Machine::windows_folder`]), and stays there when the machine goes back.

use crate::agent::make_token;
use crate::context::{Context, make_private_folder};
use crate::failure::{Failure, Result};
use crate::guest_driver_store::offered_version_in;
use crate::host_drives::{look_at_system_drive, system_drive::choose};
use crate::machine::{DRIVES_FOLDER, Machine, SystemDrive, sorted_names};
use crate::settings::driver_folder;
use crate::setup::inf::retail_version;
use crate::tasks::{State, status};
use crate::updates::VERSION;
use crate::writable_copy::copy_writable;
use std::fs;
use std::path::Path;

const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
const FINISH_INSTALL: &str =
    "Windows has not finished installing in this machine. Finish the install first, then choose a drive.";
const NOT_NATIVE: &str = "This machine runs on the native backend, which starts from a disk image only. \
                          Set its backend to qemu first, then choose a drive.";
/// Why a drive's Windows has none of what is made of a disk image.
const NO_IMAGE: &str = "as this machine starts from a drive of this PC and not from its disk image. Set it back to its image first";

/// What has to be done in that Windows before its first start here, which Guesthouse can't do for it. The
/// agent's token is said after it.
pub fn first_steps(context: &Context) -> String {
    let driver = offered_version_in(&driver_folder(context)).map_or_else(
        || "the version this PC's Linux has".to_owned(),
        |version| format!("{}, which this machine uses", retail_version(&version)),
    );
    format!(
        "Before its first start here, start this PC from the drive, and in that Windows:\n\
         1. Run powercfg /hibernate off as administrator, which turns Fast Startup off too.\n\
         2. If BitLocker is on, have its recovery key at hand: the key is in this PC's TPM, so Windows asks \
         for it at each start here. Or suspend BitLocker.\n\
         3. Install NVIDIA's driver {driver}.\n\
         4. Install Guesthouse Tools with the setup of this version, {VERSION}, and put the token below in \
         C:\\ProgramData\\Guesthouse\\token.txt.\n\
         5. Turn it off with Shut down, and start this PC from its own drive again."
    )
}

fn must_be_off(context: &Context, machine: &Machine) -> Result<()> {
    let now = status(context, machine);
    if now.state == State::Off && !now.busy { Ok(()) } else { Err(Failure::new(SHUT_DOWN_FIRST)) }
}

/// Refuses `what`, as "A snapshot can't be taken", for a machine that starts from a drive.
pub fn needs_image(machine: &Machine, what: &str) -> Result<()> {
    if machine.starts_from_drive() { Err(Failure(format!("{what}, {NO_IMAGE}."))) } else { Ok(()) }
}

/// Has the machine start from the drive `given`, by any path to it or its name.
pub fn use_drive(context: &Context, machine: &mut Machine, given: &str) -> Result<()> {
    must_be_off(context, machine)?;
    if machine.installing {
        return Err(Failure::new(FINISH_INSTALL));
    }
    if crate::vmm_backend::runs_native(machine) {
        return Err(Failure::new(NOT_NATIVE));
    }
    // What is wrong with the machine is said before anything about the drive.
    let system_drive = choose(context, machine, given)?;
    look_at_system_drive(context, &system_drive)?;
    save_with(context, machine, Some(system_drive))
}

/// Has the machine start from its disk image again.
pub fn use_image(context: &Context, machine: &mut Machine) -> Result<()> {
    must_be_off(context, machine)?;
    save_with(context, machine, None)
}

/// Saves the machine with this drive, or leaves it as it was.
fn save_with(context: &Context, machine: &mut Machine, drive: Option<SystemDrive>) -> Result<()> {
    // With 0.20 to 0.22 the drive's Windows had the image's token, and it still knows only that one.
    let known = machine.system_drive.as_ref().filter(|before| {
        !before.is_whole_and_known() && drive.as_ref().is_some_and(|now| now.id == before.id)
    });
    let its_token = known.map(|_| machine.token_file(context)).filter(|file| file.is_file());
    let before = std::mem::replace(&mut machine.system_drive, drive);
    let saved = machine.save(context).and_then(|()| prepare(context, machine, its_token.as_deref()));
    if saved.is_err() {
        machine.system_drive = before;
        let _ = machine.save(context);
    }
    saved
}

/// Makes what a start from the drive needs beside it, where it isn't there yet: firmware settings with
/// nothing in them, and the token its Windows is to be given, or `its_token` if it has one.
fn prepare(context: &Context, machine: &Machine, its_token: Option<&Path>) -> Result<()> {
    if !machine.starts_from_drive() {
        return Ok(());
    }
    make_private_folder(&machine.windows_folder(context))?;
    match its_token {
        Some(token) if !machine.token_file(context).exists() => {
            fs::copy(token, machine.token_file(context))?;
        }
        _ => {
            make_token(context, machine)?;
        }
    }
    make_firmware(context, machine)
}

/// Firmware settings with nothing in them, for a drive that has none: the firmware finds the drive's
/// EFI partition by itself.
pub fn make_firmware(context: &Context, machine: &Machine) -> Result<()> {
    let firmware = machine.drive_firmware(context);
    if !firmware.exists() {
        copy_writable(&context.paths.firmware.vars, &firmware)?;
    }
    Ok(())
}

/// What a drive's Windows can have in its folder.
const ITS_FILES: [&str; 10] = [
    "vars.fd",
    "guest.token",
    "guest.token.next",
    "guest.token.next.again",
    "guest.token.lock",
    "guest.token.refused",
    "remote-access.json",
    "gpu-identity.json",
    "display.json",
    "guest-driver-version",
];

/// Takes away what every drive's Windows has in the machine's folder. Anything else in there stays.
pub(crate) fn forget_drives(context: &Context, machine: &Machine) {
    let drives = machine.folder(context).join(DRIVES_FOLDER);
    // Nothing is taken out through a link.
    let is_folder = |path: &Path| fs::symlink_metadata(path).is_ok_and(|found| found.is_dir());
    for table in sorted_names(&drives).iter().map(|name| drives.join(name)) {
        if is_folder(&drives) && is_folder(&table) {
            for name in ITS_FILES {
                let _ = fs::remove_file(table.join(name));
            }
            let _ = fs::remove_dir(table);
        }
    }
    let _ = fs::remove_dir(drives);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_drives::system_drive::tests::{DRIVE, TABLE, chosen, pc_with_windows};
    use crate::machine::load;
    use crate::processes::stand_in::fake_process;
    use crate::testing::Scratch;

    fn saved(context: &Context) -> Machine {
        let machine = Machine { tpm: true, ..Machine::new("win", "Win", "/d.qcow2", "/v.fd") };
        machine.save(context).unwrap();
        machine
    }

    #[test]
    fn a_machine_goes_to_a_drive_and_back_with_nothing_of_its_image_changed() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let before = saved(&context);
        let mut machine = before.clone();
        use_drive(&context, &mut machine, &scratch.path("dev/nvme7n1").display().to_string()).unwrap();
        assert_eq!(machine.system_drive, chosen());
        assert_eq!(load(&context, "win").unwrap(), machine);
        let own = machine.windows_folder(&context);
        assert_eq!(fs::read_to_string(own.join("vars.fd")).unwrap(), "blank firmware settings");
        let token = fs::read_to_string(machine.token_file(&context)).unwrap();
        assert!(!before.token_file(&context).exists(), "the image's Windows keeps its own");
        fs::write(own.join("vars.fd"), "what Windows wrote").unwrap();

        use_image(&context, &mut machine).unwrap();
        assert_eq!(load(&context, "win").unwrap(), before);
        // The same drive again: its Windows still has its token, and its firmware settings.
        use_drive(&context, &mut machine, DRIVE).unwrap();
        assert_eq!(fs::read_to_string(machine.token_file(&context)).unwrap(), token);
        assert_eq!(fs::read_to_string(own.join("vars.fd")).unwrap(), "what Windows wrote");
    }

    #[test]
    fn an_entry_that_goes_takes_only_what_the_drives_windows_had() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let mut machine = saved(&context);
        use_drive(&context, &mut machine, DRIVE).unwrap();
        let folder = machine.folder(&context);
        crate::library::remove_entry(&context, &machine).unwrap();
        assert!(!folder.exists());
        machine = saved(&context);
        use_drive(&context, &mut machine, DRIVE).unwrap();
        let theirs = machine.windows_folder(&context).join("notes.txt");
        fs::write(&theirs, "the user's").unwrap();
        crate::library::remove_entry(&context, &machine).unwrap();
        assert_eq!(fs::read_to_string(&theirs).unwrap(), "the user's");
        assert!(!machine.token_file(&context).exists() && !folder.join("machine.json").exists());
    }

    #[test]
    fn a_drive_that_is_refused_changes_nothing() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let before = saved(&context);
        let mut machine = before.clone();
        assert!(use_drive(&context, &mut machine, "gone").is_err());
        machine.throwaway = true;
        let said = use_drive(&context, &mut machine, DRIVE).unwrap_err().0;
        assert!(said.contains("throwaway"), "{said}");
        assert_eq!(machine.system_drive, None);
        assert!(!machine.folder(&context).join("system-drive").exists());
    }

    #[test]
    fn a_running_machine_is_shut_down_first() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let mut machine = saved(&context);
        let qemu = context.paths.qemu.display().to_string();
        let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
        fake_process(
            &context,
            40,
            &[&qemu, "-qmp", &socket, "-drive", "file=/d.qcow2,format=qcow2"],
            &[],
            "",
        );
        assert_eq!(use_drive(&context, &mut machine, DRIVE), Err(Failure::new(SHUT_DOWN_FIRST)));
        assert_eq!(use_image(&context, &mut machine), Err(Failure::new(SHUT_DOWN_FIRST)));
        assert_eq!(machine.system_drive, None);
    }

    #[test]
    fn what_a_start_needs_is_made_again_when_the_drive_is_chosen_again() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let mut machine = saved(&context);
        use_drive(&context, &mut machine, DRIVE).unwrap();
        fs::remove_dir_all(machine.folder(&context).join("system-drive")).unwrap();
        use_drive(&context, &mut machine, DRIVE).unwrap();
        assert!(machine.drive_firmware(&context).is_file() && machine.token_file(&context).is_file());
        assert!(machine.drive_firmware(&context).to_string_lossy().contains(TABLE));
    }

    /// With 0.20 to 0.22 the Windows on the drive was given the image's token.
    #[test]
    fn a_drive_an_earlier_version_chose_keeps_the_token_its_windows_knows() {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let mut machine = saved(&context);
        let token = make_token(&context, &machine).unwrap();
        machine.system_drive = Some(SystemDrive::new(DRIVE, ""));
        machine.save(&context).unwrap();
        use_drive(&context, &mut machine, DRIVE).unwrap();
        assert_eq!(machine.system_drive, chosen());
        let own = machine.token_file(&context);
        assert!(own.starts_with(machine.windows_folder(&context)));
        assert_eq!(fs::read_to_string(own).unwrap().trim(), token);
    }

    #[test]
    fn what_needs_an_image_is_refused_in_words() {
        let mut machine = Machine::new("win", "Win", "/d", "/v");
        assert_eq!(needs_image(&machine, "It can't be exported"), Ok(()));
        machine.system_drive = chosen();
        let said = needs_image(&machine, "It can't be exported").unwrap_err().0;
        assert!(said.starts_with("It can't be exported, as this machine starts from a drive"), "{said}");
    }
}
