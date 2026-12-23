//! What to say when a VM stops and nobody here asked it to. QEMU can go in many ways and the app isn't
//! its parent, so all it sees is a VM that's gone. A guest that shut itself down looks the same.

use crate::capped_log;
use crate::context::Context;
use crate::ending::{GUEST_SHUTDOWN, take_reason};
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::Machine;
use crate::slots;
use crate::tasks::{read_task, write_task};
use crate::vm_args::OUTPUT_FILE;
use std::fs;

/// What this app does to stop a VM on purpose.
const STOPPING_ACTIONS: [&str; 3] = ["stop", "force", "install"];
const LAST_WORDS_LINES: usize = 3;
const STOPPED_BY_ITSELF: &str =
    "It stopped, and this app didn't stop it. Unless the guest shut itself down, the log has more.";

/// What `guesthouse-vmm` says as it ends (`log_exit` in `shared/vmm/src/machine/linux_x86_64/reset.rs` and
/// `exit_code_for_outcome` in its `main.rs`). It has no monitor that would say it as QEMU's does, and its
/// exit status, 75 for a restart, goes to a parent that has long gone by then.
const NATIVE_POWER_OFF: &str = "guesthouse-vmm: VM stopped (guest power off)";
const NATIVE_RESTART: &str = "guesthouse-vmm: the guest restarts";
/// Around the names of what it gave up on (`watch` in `shared/vmm/src/storage/last_saves.rs`). It ends right
/// after that, whatever it has said of the end before.
const NATIVE_GAVE_UP: [&str; 2] = [
    "guesthouse-vmm: gave up on ",
    " s after the end was asked for. What the guest wrote there last may be missing",
];
pub(crate) const NOT_SAVED: &str = "The VM is off, but not everything could be saved, so what the guest \
     wrote last may be missing. Check that the drive its disks are on works before you start it again. \
     The log says what was not saved.";
const RESTART_FAILED: &str = "The guest restarted, and the VM could not start it again, so it is off. \
     Start it yourself. The log says what went wrong.";

/// How a native VM ended, by its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeEnd {
    PoweredOff,
    /// Its disks, the firmware's variables or the TPM did not take what was to be saved.
    NotSaved,
    /// The guest restarts inside the running VMM, and one that ends for it could not do that.
    RestartFailed,
}

fn native_end(output: &str) -> Option<NativeEnd> {
    let [before, after] = NATIVE_GAVE_UP;
    let gave_up = |line: &str| line.starts_with(before) && line.trim_end().ends_with(after);
    if output.lines().any(gave_up) {
        return Some(NativeEnd::NotSaved);
    }
    output.lines().rev().find_map(|line| match line.trim_end() {
        NATIVE_POWER_OFF => Some(NativeEnd::PoweredOff),
        NATIVE_RESTART => Some(NativeEnd::RestartFailed),
        _ => None,
    })
}

/// What to say first of a VM that went while it was being started, if the end it says it had needs more
/// than its own words, which are only for whoever knows them.
pub(crate) fn failed_end(output: &str) -> Option<&'static str> {
    match native_end(output)? {
        NativeEnd::NotSaved => Some(NOT_SAVED),
        NativeEnd::RestartFailed => Some(RESTART_FAILED),
        NativeEnd::PoweredOff => None,
    }
}

/// Whether the last VM of this process's slot could not save everything. Then nothing starts by itself what
/// comes after it, nor changes where its disks are: that is the user's to do, once they have looked.
pub(crate) fn was_not_saved(context: &Context) -> bool {
    native_end(&output(context, context.slot.number())) == Some(NativeEnd::NotSaved)
}

/// Refuses if the VM of this process's slot, which has just ended, could not save everything.
pub(crate) fn saved(context: &Context, machine: &Machine) -> Result<()> {
    if !was_not_saved(context) {
        return Ok(());
    }
    let output = output(context, context.slot.number());
    let _ = write_log(context, &format!("{} was not saved whole: {}", machine.id, last_words(&output)));
    Err(Failure::new(NOT_SAVED))
}

fn output(context: &Context, slot: u8) -> String {
    let file = context.run_folder(Some(slots::number(slot))).join(OUTPUT_FILE);
    capped_log::settled(&file);
    String::from_utf8_lossy(&fs::read(file).unwrap_or_default()).into_owned()
}

fn last_words(text: &str) -> String {
    let lines: Vec<&str> = text.lines().rev().take(LAST_WORDS_LINES).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" ")
}

/// Notes why a VM that was running in `slot` has gone, if nobody here stopped it. It goes in the slot's
/// task record, so the machine's row says so until the next time it's started.
pub fn note_if_stopped_by_itself(context: &Context, machine: &Machine, slot: u8) {
    let number = Some(slots::number(slot));
    let mut task = read_task(context, number);
    if task.machine == machine.id && STOPPING_ACTIONS.contains(&task.action.as_str()) {
        // Taken all the same, so it can't be read as the reason for a later VM in this slot.
        take_reason(context, slot);
        return;
    }
    let Some(error) = said_for_a_stop(context, machine, slot) else { return };
    task.machine.clone_from(&machine.id);
    task.pid = 0;
    task.error = error.to_owned();
    let _ = write_task(context, number, &task);
}

/// What to tell the user about a VM in `slot` that went with nobody here stopping it, if anything.
/// The log gets a line either way. A guest that powered itself off, from its own menu or on its own,
/// is nothing gone wrong.
pub fn said_for_a_stop(context: &Context, machine: &Machine, slot: u8) -> Option<&'static str> {
    let output = output(context, slot);
    let native = native_end(&output);
    let reason = take_reason(context, slot);
    let failed = failed_end(&output);
    if failed.is_none()
        && (reason.as_deref() == Some(GUEST_SHUTDOWN) || native == Some(NativeEnd::PoweredOff))
    {
        let _ = write_log(context, &format!("{} was shut down from inside the guest.", machine.id));
        return None;
    }
    let words = last_words(&output);
    let _ = write_log(context, &format!("{} stopped by itself. QEMU's last words: {words}", machine.id));
    Some(failed.unwrap_or(STOPPED_BY_ITSELF))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tasks::task_path;
    use crate::testing::{Scratch, scratch_context};
    use serde_json::json;

    pub(crate) const GAVE_UP: &str = "guesthouse-vmm: gave up on NVMe disk 0, OVMF NVRAM 15 s after the end was \
         asked for. What the guest wrote there last may be missing";

    /// The words are another program's, which this one is not built with.
    #[test]
    fn what_the_vmm_says_when_it_gives_up_is_what_is_looked_for() {
        let vmm = concat!(env!("CARGO_MANIFEST_DIR"), "/../../shared/vmm/src/storage/last_saves.rs");
        let vmm = fs::read_to_string(vmm).unwrap();
        let [before, after] = NATIVE_GAVE_UP;
        let (program, words) = before.split_once(' ').unwrap();
        assert!(vmm.contains(&format!("eprintln!(\"{program} {{why}}\")")));
        assert!(vmm.contains(&format!("\"{words}{{what}} {{}}{after}\"")));
        assert_eq!(native_end(GAVE_UP), Some(NativeEnd::NotSaved));
    }

    fn after_action(context: &Context, action: &str) {
        let file = task_path(context, Some(slots::number(1)));
        context.make_run_folder(Some(slots::number(1))).unwrap();
        let record = json!({"action": action, "machine": "vm", "pid": 0, "step": "", "error": ""});
        fs::write(file, record.to_string()).unwrap();
    }

    fn machine() -> Machine {
        Machine::new("vm", "My VM", "/d", "/v")
    }

    #[test]
    fn a_vm_that_went_with_no_stop_says_so() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        after_action(&context, "start");
        let folder = context.run_folder(Some(slots::number(1)));
        fs::write(folder.join(OUTPUT_FILE), "first\nsecond\nthird\nfourth\n").unwrap();
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(read_task(&context, Some(slots::number(1))).error, STOPPED_BY_ITSELF);
        assert!(crate::log::read_log(&context).contains("second third fourth"));
    }

    #[test]
    fn a_guest_that_powered_itself_off_is_only_logged() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        after_action(&context, "start");
        let folder = context.run_folder(Some(slots::number(1)));
        fs::write(folder.join("ended-as"), GUEST_SHUTDOWN).unwrap();
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(read_task(&context, Some(slots::number(1))).error, "");
        assert!(crate::log::read_log(&context).contains("vm was shut down from inside the guest."));
        // The reason was for that VM. The next to go with no word from QEMU says so as before.
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(read_task(&context, Some(slots::number(1))).error, STOPPED_BY_ITSELF);
    }

    #[test]
    fn a_native_vm_s_own_last_line_tells_a_shutdown_from_a_restart_that_failed() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let folder = context.run_folder(Some(slots::number(1)));
        let up = "guesthouse-vmm: sandbox=applied unlink_rules=0\n\
                  guesthouse-vmm: VM restarted in place, #1 after 12 ms (port 0xcf9)\n";
        let stopped = "guesthouse-vmm: VM stopped (guest power off)\n";
        let (gave_up_last, gave_up_first) =
            (format!("{stopped}{GAVE_UP}\n"), format!("{GAVE_UP}\n{stopped}"));
        let in_the_guests_words = format!("[ovmf] {GAVE_UP}\n{stopped}");
        for (end, said) in [
            (stopped, ""),
            // What an exit with status 74 leaves behind, the two lines written by two threads.
            (&gave_up_last, NOT_SAVED),
            (&gave_up_first, NOT_SAVED),
            (&in_the_guests_words, ""),
            // What an exit with status 75 leaves behind.
            (
                "guesthouse-vmm: restart in place failed (port 0xcf9): SMRAM could not be reopened\n\
                 guesthouse-vmm: VM stopped (guest reset, to be started again)\n\
                 guesthouse-vmm: the guest restarts\n",
                RESTART_FAILED,
            ),
            (
                "guesthouse-vmm: VM stopped (triple fault)\nguesthouse-vmm: fatal VM exit: x\n",
                STOPPED_BY_ITSELF,
            ),
            ("guesthouse-vmm: VM stopped (quit requested)\n", STOPPED_BY_ITSELF),
            // Only whole lines count: a guest can have its own words in the output.
            ("[ovmf] guesthouse-vmm: VM stopped (guest power off)\n", STOPPED_BY_ITSELF),
            ("", STOPPED_BY_ITSELF),
        ] {
            after_action(&context, "start");
            fs::write(folder.join(OUTPUT_FILE), format!("{up}{end}")).unwrap();
            note_if_stopped_by_itself(&context, &machine(), 1);
            assert_eq!(read_task(&context, Some(slots::number(1))).error, said, "{end}");
        }
        assert!(crate::log::read_log(&context).contains("SMRAM could not be reopened"));
        assert_eq!(failed_end(NATIVE_RESTART), Some(RESTART_FAILED));
        assert_eq!(failed_end(NATIVE_POWER_OFF), None);
    }

    #[test]
    fn the_row_says_so_until_the_next_start() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        after_action(&context, "start");
        note_if_stopped_by_itself(&context, &machine(), 1);
        assert_eq!(crate::tasks::status(&context, &machine()).error, STOPPED_BY_ITSELF);
    }

    #[test]
    fn a_vm_the_app_stopped_says_nothing() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        for action in ["stop", "force"] {
            after_action(&context, action);
            note_if_stopped_by_itself(&context, &machine(), 1);
            assert_eq!(read_task(&context, Some(slots::number(1))).error, "");
        }
    }
}
