// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Turning a machine off without asking its guest.

use super::*;

/// Immediate hard reset via QMP `system_reset`, without waiting on guest ACPI (#1003).
pub(super) fn force_restart(task: &mut Task) -> Result<()> {
    #[cfg(feature = "live-ram-preview")]
    if live_ram::started(task).is_some() {
        return Err(Failure::new("Shut this VM down and start it again so its memory can be checked."));
    }
    task.step("Force restarting the VM");
    let _ = write_log(task.context, "force_restart: sending QMP system_reset");
    let reset = vm_in_slot(task.context, None).reset();
    if reset.is_err_and(|error| error.kind() == std::io::ErrorKind::NotConnected) {
        return Err(Failure::new("Could not reach QEMU to force restart the machine."));
    }
    Ok(())
}

fn signal(pid: u32, sent: Signal) {
    if let Some(pid) = Pid::from_raw(pid as i32) {
        let _ = kill_process(pid, sent);
    }
}

/// Takes over from another task, if given one. For the guest this is a power cut.
pub(super) fn force(task: &mut Task, other: Option<&str>) -> Result<()> {
    if let Some(pid) = other.and_then(|text| text.parse().ok()).and_then(Pid::from_raw) {
        let _ = kill_process_group(pid, Signal::TERM);
    }
    task.step("Turning off the VM");
    let was_up = task.pid().is_some();
    // SIGTERM lets QEMU write out its disk cache, and then nothing is left to stop.
    for (sent, seconds) in [(Signal::TERM, SIGTERM_WAIT_SECONDS), (Signal::KILL, SIGKILL_WAIT_SECONDS)] {
        let Some(pid) = task.pid() else { break };
        signal(pid, sent);
        let end = task.now() + Duration::from_secs(seconds);
        while task.pid().is_some() && task.now() < end {
            task.sleep(FORCE_POLL);
        }
    }
    if task.pid().is_some() {
        return Err(Failure::new("QEMU will not stop, even when killed."));
    }
    if was_up && let Err(failure) = crate::stopped::saved(task.context, &task.machine) {
        task.error = failure.0;
    }
    crate::remote_view::end(task.context, None);
    crate::remote_view::sweep_clocks(task.context, &task.machine);
    crate::plugins::end(task.context, None);
    if task.machine.has_gpu() { task.host.release() } else { Ok(()) }
}

pub(super) fn clean_up(task: &mut Task) -> Result<()> {
    task.step("Cleaning up after the VM");
    if task.pid().is_none() {
        crate::remote_view::end(task.context, None);
        crate::remote_view::sweep_clocks(task.context, &task.machine);
        crate::plugins::end(task.context, None);
    }
    task.host.release()
}
