//! What runs a machine: `set MACHINE backend native|qemu`, and `old-disk` for what a switch keeps. The work
//! is a task's, as it can take minutes and nothing else may happen to the machine meanwhile.

use super::make::read_backend;
use super::run_task_with;
use crate::backend_switch::{FORGET_TASK, PUT_BACK_TASK, SWITCH_TASK};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::{Machine, load};
use crate::old_disk::{NONE_KEPT, Setup, going_to, old_disk};
use crate::vmm_backend::VmmBackend;
use std::io::Write;

pub(super) const SETTING: &str = "backend";
const ASK_AGAIN: &str = "Run it again with --yes to go on.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OldDiskChange {
    Show,
    GoBack,
    Forget,
}

fn name_of(backend: VmmBackend) -> &'static str {
    if backend == VmmBackend::Native { "the native backend" } else { "QEMU" }
}

/// Runs the task to its end and says any note it left. A note and a failure come the same way, and `did` tells
/// them apart, from the machine before and after.
fn run(
    context: &Context,
    machine: &Machine,
    (action, words): (&str, &[&str]),
    did: impl Fn(&Machine, &Machine) -> bool,
    out: &mut dyn Write,
) -> Result<Machine> {
    let before = load(context, &machine.id)?;
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    let said = run_task_with(context, machine, action, &words, true, out)?.unwrap_or_default().error;
    let after = load(context, &machine.id)?;
    if !said.is_empty() && !did(&before, &after) {
        return Err(Failure(said));
    }
    if !said.is_empty() {
        writeln!(out, "Note: {said}")?;
    }
    Ok(after)
}

pub(super) fn set(context: &Context, machine: &Machine, word: &str, out: &mut dyn Write) -> Result<()> {
    let to = read_backend(SETTING, word)?;
    let after = run(context, machine, (SWITCH_TASK, &[to.as_str()]), |before, after| before != after, out)?;
    if after.vmm_backend != to {
        return Err(Failure(format!("{} was not switched. The log has more.", machine.name)));
    }
    writeln!(out, "{} runs on {} from its next start.", machine.name, name_of(to))?;
    say_kept(&after, context, out)
}

/// What the machine keeps from before a switch, if it does.
pub(super) fn say_kept(machine: &Machine, context: &Context, out: &mut dyn Write) -> Result<()> {
    let Some(old) = old_disk(context, machine) else { return Ok(()) };
    writeln!(out, "Its disk from before stays: {}.", listed(&old.kept))?;
    Ok(writeln!(
        out,
        "If it doesn't start there, old-disk {0} go-back goes back to it. Once you don't need it any more, \
         old-disk {0} forget says which files you can delete.",
        machine.id
    )?)
}

fn listed(setup: &Setup) -> String {
    setup.disks().collect::<Vec<_>>().join(", ")
}

pub(super) fn old(
    context: &Context,
    machine: &Machine,
    change: OldDiskChange,
    yes: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let name = &machine.name;
    let old = old_disk(context, machine).ok_or_else(|| Failure::new(NONE_KEPT))?;
    // A going back that was cut short goes on to where it was going, and not back again.
    let to =
        going_to(context, machine).filter(|_| change == OldDiskChange::GoBack).unwrap_or(old.kept.clone());
    let (disks, runs) = (listed(&to), name_of(to.backend));
    match change {
        OldDiskChange::Show => {
            Ok(writeln!(out, "{name} ran on {runs} before, and what it had there is kept: {disks}.")?)
        }
        OldDiskChange::GoBack if !yes => {
            let left = match old.left_by_going_back(machine)[..] {
                [] => String::new(),
                ref left => {
                    format!(
                        " It is then without {}, attached since, which stays where it is.",
                        left.join(", ")
                    )
                }
            };
            Err(Failure(format!(
                "{name} goes back to {runs} and to {disks}, as they were before the switch. What was done on \
                 it since is not in there. It stays in {}, which is kept in its place.{left} {ASK_AGAIN}",
                machine.disk
            )))
        }
        OldDiskChange::GoBack => {
            let after =
                run(context, machine, (PUT_BACK_TASK, &[&to.disk]), |_, after| after.disk == to.disk, out)?;
            writeln!(out, "{name} is back on {runs}.")?;
            let kept = old_disk(context, &after).map_or(String::new(), |old| listed(&old.kept));
            Ok(writeln!(out, "What it had meanwhile is kept: {kept}.")?)
        }
        OldDiskChange::Forget => {
            let files = old.files(context, machine);
            if !yes {
                writeln!(out, "{name} would forget these, and can't go back to them then:")?;
            }
            for (file, gib) in &files {
                writeln!(out, "  {file} ({gib:.1} GiB)")?;
            }
            if !yes {
                return Err(Failure(format!(
                    "None of them is deleted: do that yourself once you don't need them. What is kept with them, \
                     the firmware settings, the TPM and the notes, goes. {ASK_AGAIN}"
                )));
            }
            let asked = [machine.disk.as_str(), &old.kept.disk];
            run(context, machine, (FORGET_TASK, &asked), |_, after| old_disk(context, after).is_none(), out)?;
            Ok(writeln!(out, "{name} has forgotten them. They stay until you delete them.")?)
        }
    }
}
