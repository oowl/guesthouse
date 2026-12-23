//! A machine that starts from a drive of this PC. The Windows on it also starts the PC itself, with
//! NVIDIA's own driver and the settings its user gave it, so a start changes only what is Guesthouse's:
//! its folders, its service and tools, and the copy of NVIDIA's driver that only a VM reads. The rest
//! of what a start does for an image's Windows is left out here, and the tasks that would change this
//! one are refused.

use super::desktop::wait_for_windows;
use super::guest_files::send_list;
use super::{CONTINUE_TASK, PAUSE_TASK, Task, apply_plugins, confirm_gpu, set_up_desktop};
use crate::agent::guest_script;
use crate::failure::{Failure, Result};
use crate::guest_driver_store::offered_version_in;
use crate::log::write_log;
use crate::machine::Machine;
use crate::settings::driver_folder;
use crate::setup::guest_files::guest_file_list;
use crate::setup::inf::retail_version;
use crate::system_drive::needs_image;
use std::time::Duration;

/// The tasks such a machine has. Any other is refused, also one that is added later, until somebody has
/// thought about what it does to a Windows that is not only Guesthouse's.
const ALLOWED: [&str; 13] = [
    "start",
    "stop",
    "restart",
    "force_restart",
    "force",
    "resume",
    PAUSE_TASK,
    CONTINUE_TASK,
    "clean_up",
    "after_reboot",
    // Sets the size and rate of the VM's own screen, which the PC's have nothing of.
    "apply_display",
    // Both only run Windows' own dxdiag, and leave what it says in Guesthouse's folder.
    "dxdiag",
    "api-check",
];

/// Put before a guest script that does more than look after Guesthouse's own things, which then leaves
/// the rest alone.
const ALSO_STARTS_PC: &str = "$alsoStartsPc = $true\n";
const HIBERNATION_SCRIPT: &str = include_str!("../../data/hibernation.ps1");
const HIBERNATION_SECONDS: u64 = 20;
/// An agent that has just come up can miss a question. One that answers is taken at its word.
const HIBERNATION_ASKS: u32 = 3;
const ASK_AGAIN: Duration = Duration::from_secs(3);
const HIBERNATION_MARK: &str = "hibernation ";
const FAST_STARTUP_MARK: &str = "fast startup ";
const TURN_OFF: &str = "Start this PC from the drive, run powercfg /hibernate off there as administrator, \
                        which turns both off, choose Shut down, and then start this machine again.";

const COMPARE_SCRIPT: &str = "nv-files.ps1";
/// It only looks at versions and sizes.
const COMPARE_SECONDS: u64 = 60;
const DIFFERS_MARK: &str = "differs ";
/// The most of what the comparison says that goes into the log.
const COMPARED_SAID_MOST: usize = 1000;

/// Refuses a task that would change the Windows on the drive, or that is about the disk image.
pub(super) fn refuse_task(machine: &Machine, action: &str) -> Result<()> {
    if ALLOWED.contains(&action) {
        return Ok(());
    }
    needs_image(machine, &refused(action))
}

/// What can't be done, for the tasks a user can ask for. The others only name themselves.
fn refused(action: &str) -> String {
    let said = match action {
        "take_snapshot" => "A snapshot can't be taken",
        "go_back" => "It can't go back to a snapshot",
        "delete_snapshot" => "A snapshot can't be deleted",
        super::clean_state::REFRESH_CLEAN_TASK => "Its clean state can't be refreshed",
        "grow" => "Its disk can't grow",
        "install" => "Windows can't be installed again",
        crate::export::EXPORT_TASK => "It can't be exported",
        crate::duplicate::DUPLICATE_TASK => "It can't be duplicated",
        "install_display" => "Guesthouse's display driver can't be put in Windows",
        crate::remote_access::APPLY_TASK => "Remote Desktop and SSH can't be set in Windows",
        super::RECIPE_TASK => "A recipe can't be run in Windows",
        super::LEAN_TASK => "Windows can't be made lean",
        super::SCAN_ALL_TASK => "What Defender scans can't be changed",
        other => return format!("The task {other} can't be done"),
    };
    said.to_owned()
}

/// `script` as this machine's Windows is to run it.
pub(super) fn told(machine: &Machine, script: String) -> String {
    if machine.starts_from_drive() { format!("{ALSO_STARTS_PC}{script}") } else { script }
}

/// Whether this Windows can leave part of itself in a hibernation file, as it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sleep {
    Off,
    On { hibernation: bool, fast_startup: bool },
    Unclear,
}

impl Sleep {
    fn read(said: &str) -> Self {
        let state = |mark: &str| said.lines().find_map(|line| line.trim().strip_prefix(mark));
        let (hibernation, fast_startup) = (state(HIBERNATION_MARK), state(FAST_STARTUP_MARK));
        if [hibernation, fast_startup].contains(&Some("on")) {
            return Self::On {
                hibernation: hibernation == Some("on"),
                fast_startup: fast_startup == Some("on"),
            };
        }
        if (hibernation, fast_startup) == (Some("off"), Some("off")) { Self::Off } else { Self::Unclear }
    }

    /// Why the start doesn't go on.
    fn problem(self) -> Option<String> {
        let found = match self {
            Self::Off => return None,
            Self::On { hibernation: true, fast_startup: true } => "has hibernation and Fast Startup on",
            Self::On { hibernation: true, .. } => "has hibernation on",
            Self::On { .. } => "has Fast Startup on",
            Self::Unclear => "did not say whether hibernation and Fast Startup are off",
        };
        Some(format!(
            "The Windows on this drive {found}, so it is shut down again, and nothing was put in it. With \
             either on, it can save its session on the drive, and taken up on other hardware that damages \
             what is on the drive. {TURN_OFF}"
        ))
    }
}

/// The first question to the Windows on a drive, before anything is put there: can it save its session
/// on the drive? A start goes on only with a clear no.
pub(super) fn may_go_on(task: &Task) -> Result<()> {
    if !task.machine.starts_from_drive() {
        return Ok(());
    }
    task.step("Asking Windows about hibernation");
    let mut said = String::new();
    for ask in 0..HIBERNATION_ASKS {
        if ask > 0 {
            task.sleep(ASK_AGAIN);
        }
        said = task.ask_guest(&format!("& {{\n{HIBERNATION_SCRIPT}\n}}"), HIBERNATION_SECONDS);
        if !said.trim().is_empty() {
            break;
        }
    }
    match Sleep::read(&said).problem() {
        None => Ok(()),
        Some(why) => {
            let answer = said.split_whitespace().collect::<Vec<_>>().join(" ");
            let _ = write_log(task.context, &format!("start from a drive: Windows said \"{answer}\""));
            Err(Failure(why))
        }
    }
}

/// The rest of a start once Guesthouse's own things are in: the desktop, the GPU, the screen and the
/// shared folder. NVIDIA's files in Windows' own folders are only looked at.
pub(super) fn get_ready(task: &mut Task) -> Result<()> {
    task.step("Waiting for the desktop");
    wait_for_windows(task, "Windows started, but its desktop never came up.")?;
    confirm_gpu(task)?;
    if !task.desktop_owed {
        set_up_desktop(task)?;
    }
    if task.pid().is_none() {
        let slot = task.context.slot.number();
        let why = crate::stopped::said_for_a_stop(task.context, &task.machine, slot);
        task.error = why.unwrap_or_default().to_owned();
        return Ok(());
    }
    apply_plugins(task);
    compare_driver_files(task);
    Ok(())
}

/// Looks whether Windows has the files of the machine's driver in its own folders, where other machines
/// are given them and programs find them by name. Without them the start is as good, but a program may
/// find no GPU, so it says which driver to install.
fn compare_driver_files(task: &mut Task) {
    let note = |said: String| drop(write_log(task.context, &format!("driver files: {said}")));
    task.step("Checking the driver's files");
    let ready = guest_file_list(task.context).and_then(|list| {
        let version = offered_version_in(&driver_folder(task.context))
            .ok_or_else(|| Failure::new("this PC's NVIDIA driver names no version"))?;
        Ok((list, version, guest_script(task.context, COMPARE_SCRIPT)?))
    });
    let (list, version, script) = match ready {
        Ok(ready) => ready,
        Err(failure) => return note(failure.0),
    };
    let list = send_list(task, &list);
    let said =
        task.ask_guest(&format!("& {{\n{script}\n}} '{list}' -Compare -Driver '{version}'"), COMPARE_SECONDS);
    let differing = said.lines().rev().find_map(|line| line.trim().strip_prefix(DIFFERS_MARK)?.parse().ok());
    let words = said.split_whitespace().collect::<Vec<_>>().join(" ");
    let words: String = words.chars().take(COMPARED_SAID_MOST).collect();
    if differing != Some(0) {
        note(format!("compared with {version}, Windows said \"{words}\""));
    }
    if let Some(count) = differing.filter(|count| *count > 0) {
        let missing = driver_note(count, &retail_version(&version));
        task.error = [task.error.as_str(), missing.as_str()].join(" ").trim().to_owned();
    }
}

/// What a start says when `count` of the driver's files aren't in Windows as version `retail` has them.
fn driver_note(count: u32, retail: &str) -> String {
    let files = if count == 1 { "1 file" } else { &format!("{count} files") };
    format!(
        "Programs in this Windows may not find the GPU: {files} of NVIDIA's driver {retail} are missing from \
         its system folders, or are another version's. Start this PC from the drive and install NVIDIA's \
         driver {retail} there."
    )
}

#[cfg(test)]
#[path = "on_drive_tests.rs"]
mod tests;
