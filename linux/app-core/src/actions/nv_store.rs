//! A start that brings the guest's copy of NVIDIA's driver to this PC's version: see
//! [`crate::guest_driver_store`]. The disc is in the VM from its first boot. Once the agent answers,
//! and before anything here uses the GPU, `nv-store.ps1` copies it beside the guest's copy, checks
//! it, and has the two change places. By the time the agent answers, dwm has the driver loaded. On
//! the lab's Windows 11 guest the folders still changed places, and the old copy could not be removed
//! until a restart. Where Windows refuses the rename, the change is queued for the next boot. Either
//! way Windows restarts once.
//! The same script runs at each boot from a task the first such start leaves in the guest, so a
//! boot that gets there before Windows loads the driver needs no restart.
//!
//! A Windows on a drive of this PC has this copy as well, from its first start here, and only a VM reads
//! it. Its next boot may be the PC's own, though, so nothing is left for a boot: no task, and no change
//! in Windows' queue.
//!
//! Nothing here stops the start: Windows keeps the driver it had, the start says why, and the next
//! start tries again, as the note of the guest's version is only written once the guest has it.

use super::Task;
use super::desktop::{in_data, in_program, put_file};
use super::identity_restart::restart_windows;
use crate::agent::QUICK_SECONDS;
use crate::failure::Result;
use crate::guest_driver_store::{
    BEHIND, StoreAnswer, disc_path, due, make_disc, read_answer, record_clean_version, record_version,
    recorded_version,
};
use crate::log::write_log;
use crate::settings::driver_folder;
use crate::setup::inf::retail_version;
use std::path::PathBuf;
use std::time::Duration;

pub(super) const SCRIPT: &str = "nv-store.ps1";
const STATUS: &str = "nv-store.status";
const BOOT_STATUS: &str = "nv-store-boot.status";
const BOOT_TASK: &str = "gpupv-nv-store";
const NO_QUEUE: &str = " -NoQueue";
const LAUNCHED: &str = "store launched";
const LAUNCH_SECONDS: u64 = 30;
/// The copy is about 1.5 GB from a virtual disc, so well under this.
const COPY_WAIT: Duration = Duration::from_secs(30 * 60);
const COPY_POLL: Duration = Duration::from_secs(3);
/// From the restart to the agent's first answer. Windows took about 20 seconds to the firmware's next
/// boot line, and the agent starts with Windows.
const AGENT_WAIT: Duration = Duration::from_secs(10 * 60);
const AGENT_POLL: Duration = Duration::from_secs(3);
const AGENT_MARK: &str = "agent up";
const KEPT_OLD: &str = "NVIDIA's driver in Windows stays at the version it had";
/// The same for a Windows on a drive of this PC that never had the copy.
pub(super) const NO_COPY_YET: &str =
    "Programs in this Windows find no GPU, as NVIDIA's driver for the VM did not go in";

/// The disc for this start, made the first time a version is due. `None` when nothing is due, or
/// the disc could not be made, which is logged: the guest then keeps its copy, as before.
pub(super) fn driver_disc_for_start(task: &Task) -> Option<PathBuf> {
    let version = due(task.context, &task.machine)?;
    if !disc_path(task.context, &version).is_file() {
        task.step("Putting NVIDIA's driver on a disc for Windows");
    }
    match make_disc(task.context, &driver_folder(task.context), &version) {
        Ok(disc) => Some(disc),
        Err(failure) => {
            let _ = write_log(task.context, &format!("driver store: {}", failure.0));
            None
        }
    }
}

/// Starts the script in the guest on its own, so the agent answers while it copies, and the status
/// file it writes has only this run's lines. The boot task goes in beside it, if it isn't there. A
/// Windows on a drive of this PC is given none, and one an earlier version left there goes.
fn launch_script(version: &str, on_drive: bool) -> String {
    let status = in_data(STATUS);
    // The program's folder has a space in its name, and the data's has none.
    let run = format!("-NoProfile -ExecutionPolicy Bypass -File \"{}\"", in_program(SCRIPT));
    let queue = if on_drive { NO_QUEUE } else { "" };
    let now = format!("{run} -Version {version} -Status {status}{queue}");
    let boot_task = if on_drive {
        format!("Unregister-ScheduledTask -TaskName '{BOOT_TASK}' -Confirm:$false -ea 0")
    } else {
        // A boot takes whatever version is waiting. Its own status file keeps it out of this run's.
        let boot = format!("{run} -Status {}", in_data(BOOT_STATUS));
        format!(
            "if (-not (Get-ScheduledTask -TaskName '{BOOT_TASK}' -ea 0)) {{\n\
             $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '{boot}'\n\
             $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0\n\
             Register-ScheduledTask -TaskName '{BOOT_TASK}' -Action $action -Trigger (New-ScheduledTaskTrigger -AtStartup) -User 'SYSTEM' -RunLevel Highest -Settings $settings -Force | Out-Null\n\
             }}"
        )
    };
    format!(
        "Remove-Item -LiteralPath '{status}' -Force -ea 0\n\
         {boot_task}\n\
         Start-Process -FilePath 'powershell.exe' -ArgumentList '{now}' -WindowStyle Hidden\n\
         '{LAUNCHED}'"
    )
}

/// One run of the script, to its answer. `None` if it never gave one in time.
fn run_script(task: &Task, version: &str) -> Option<StoreAnswer> {
    if !task
        .ask_guest(&launch_script(version, task.machine.starts_from_drive()), LAUNCH_SECONDS)
        .contains(LAUNCHED)
    {
        return None;
    }
    let look = ["Get-Content -LiteralPath '", &in_data(STATUS), "' -ea 0"].concat();
    let end = task.now() + COPY_WAIT;
    let mut copying = false;
    while task.now() < end {
        task.sleep(COPY_POLL);
        match read_answer(&task.ask_guest(&look, QUICK_SECONDS)) {
            None => {}
            Some(StoreAnswer::Copying) => {
                if !copying {
                    task.step(&format!("Copying NVIDIA's driver {} into Windows", retail_version(version)));
                    copying = true;
                }
            }
            Some(answer) => return Some(answer),
        }
    }
    None
}

/// Whether Windows is to start again for what the guest said. The first copy in a Windows on a drive had
/// nothing in its place that could be in use, but Windows started its screen without a driver to find.
fn restart_owed(task: &Task, answer: &StoreAnswer) -> bool {
    let first_copy = task.machine.starts_from_drive() && matches!(answer, StoreAnswer::Replaced { .. });
    first_copy || answer.restart()
}

/// Whether the agent answered again, after a restart, in time.
fn wait_for_agent(task: &Task) -> bool {
    let end = task.now() + AGENT_WAIT;
    while task.now() < end {
        if task.ask_guest(&format!("'{AGENT_MARK}'"), QUICK_SECONDS).contains(AGENT_MARK) {
            return true;
        }
        task.sleep(AGENT_POLL);
    }
    false
}

/// What the start says when the guest kept its copy, which the log has more of.
fn kept(task: &mut Task, why: &str) -> Result<()> {
    write_log(task.context, &format!("driver store: {why}"))?;
    let never_had =
        task.machine.starts_from_drive() && recorded_version(task.context, &task.machine).is_none();
    let stays = if never_had { NO_COPY_YET } else { KEPT_OLD };
    let note = format!("{stays}: {why}. The next start tries again.");
    task.error = if task.error.is_empty() { note } else { format!("{} {note}", task.error) };
    Ok(())
}

/// A throwaway's run starts from its clean state. One whose clean disk had the version already gets it
/// noted there, so its next start asks nothing. One that copied it in will copy it again next run, so
/// the start says how to make that the clean state.
fn for_a_throwaway(task: &mut Task, had_it: bool) -> Result<()> {
    if had_it {
        return record_clean_version(task.context, &task.machine);
    }
    let note = format!(
        "{BEHIND} Refresh Clean State in its settings, or guesthouse-vm refresh-clean {}, does it once.",
        task.machine.id
    );
    task.error = if task.error.is_empty() { note } else { format!("{} {note}", task.error) };
    Ok(())
}

/// Brings the guest's copy to this PC's version, if it is due and the disc is in the VM. Only the
/// agent is needed, so a Windows at its sign-in screen gets it as well.
pub(super) fn refresh_driver_store(task: &mut Task) -> Result<()> {
    let Some(version) = due(task.context, &task.machine) else { return Ok(()) };
    if !disc_path(task.context, &version).is_file() {
        return Ok(());
    }
    task.step(&format!("Bringing NVIDIA's driver in Windows to {}", retail_version(&version)));
    let (local, there) = (task.context.paths.guest_files().join(SCRIPT), in_program(SCRIPT));
    if !local.is_file() {
        return kept(task, "this program folder has no script to copy it");
    }
    let arrived = put_file(task, &local, &there)?;
    if !arrived {
        return kept(task, "the script that copies it did not reach Windows");
    }
    let mut answer = run_script(task, &version);
    // Nothing was copied: the disk the run started from has the version already.
    let had_it =
        matches!(&answer, Some(StoreAnswer::Current { version: had, restart: false }) if *had == version);
    if answer.as_ref().is_some_and(|answer| restart_owed(task, answer)) {
        write_log(task.context, &format!("driver store: before the restart the guest said {answer:?}"))?;
        task.step(&format!("Restarting Windows once for NVIDIA's driver {}", retail_version(&version)));
        if !restart_windows(task) {
            return kept(task, "Windows did not restart when asked");
        }
        if !wait_for_agent(task) {
            return kept(task, "Windows did not come back after its restart");
        }
        answer = run_script(task, &version);
    }
    match answer {
        Some(StoreAnswer::Current { version: had, .. } | StoreAnswer::Replaced { version: had, .. })
            if had == version =>
        {
            write_log(task.context, &format!("driver store: Windows has NVIDIA's driver {version}"))?;
            record_version(task.context, &task.machine, &version)?;
            if task.machine.throwaway {
                for_a_throwaway(task, had_it)?;
            }
            Ok(())
        }
        Some(StoreAnswer::Queued) => kept(task, "the change is still waiting for Windows to restart"),
        Some(StoreAnswer::NoDisc) => kept(task, "Windows did not find the driver's disc"),
        Some(StoreAnswer::NoRoom(why)) => kept(task, &format!("there is not room for it: {why}")),
        Some(StoreAnswer::Failed(why)) => kept(task, &why),
        Some(other) => kept(task, &format!("the guest said {other:?}")),
        None => kept(task, "the guest did not say how the copy went"),
    }
}

#[cfg(test)]
#[path = "nv_store_tests.rs"]
mod tests;
