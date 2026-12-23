//! Pause and continue as tasks, by the rules in [`crate::pause`]. Each is a list of steps, taken in
//! order: one that fails undoes those before it, the latest first, so a refused `stop` leaves no
//! note, and a daemon that won't park leaves the guest running and no note. A guest the daemon serves
//! has the daemon parked after `Hold` and unparked before `Release`.

use super::Task;
use crate::failure::{Failure, Result};
use crate::guest_shell::ShellAnswer;
use crate::machine::Kind;
use crate::pause;
use crate::vm_control::{VmmControl, vm_in_slot};
use guesthouse_daemon::park::Op;
use std::time::{SystemTime, UNIX_EPOCH};

const NOT_RUNNING: &str = "The machine is not running.";
const STOP_REFUSED: &str = "QEMU would not pause the machine, so it runs on.";
const CONT_REFUSED: &str = "QEMU would not let the machine go on, so it is still paused.";
/// A guest held with its daemon's deadlines running would have its GPU work failed, so it goes on.
pub(crate) const PARK_FAILED: &str =
    "The GPU daemon did not answer, so the machine was not paused and runs on.";
/// A machine started by an older build has no control socket, so it must be restarted once first.
pub(crate) const OLDER_DAEMON: &str =
    "This machine was started by an older version and cannot be paused until it is restarted.";
/// The guest runs either way: a daemon left parked only holds its deadlines, and the app's look
/// unparks it once it answers.
pub(crate) const UNPARK_FAILED: &str = "The machine runs again, but the GPU daemon did not answer.";
const NOT_SHUT_DOWN: &str = "The machine is paused and would not continue, so it can't be asked to shut down. Force Off turns it off.";
/// A guest whose clock wasn't set runs behind by the time it was held, until its own time service
/// sets it.
pub(crate) const CLOCK_NOT_SET: &str =
    "The machine runs again, but its clock could not be set, so it is behind by the time it was paused.";
/// What the guest says once its clock is right.
const CLOCK_SET: &str = "clock set";
const CLOCK_SECONDS: u64 = 10;
/// Less than this is left to the guest's own time service, as the script takes a moment to get there.
const CLOCK_SLACK_MS: u64 = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The note that the machine is paused on purpose, so nothing resumes it.
    Note,
    /// The VM is held ([`VmmControl::stop`]).
    Hold,
    /// The daemon is parked, so none of the guest's deadlines runs out while it is held.
    Park,
    /// The daemon is unparked. One that doesn't answer is a line on the row, and the guest goes on.
    Unpark,
    /// The VM goes on, and is asked whether it does.
    Release,
    /// The note goes.
    Unnote,
    /// The guest's wall clock is set, as well as it can be: what goes wrong is a line on its row.
    Clock,
}

const PAUSE: [Step; 2] = [Step::Note, Step::Hold];
const PAUSE_PARKED: [Step; 3] = [Step::Note, Step::Hold, Step::Park];
const CONTINUE: [Step; 3] = [Step::Release, Step::Unnote, Step::Clock];
const CONTINUE_PARKED: [Step; 4] = [Step::Unpark, Step::Release, Step::Unnote, Step::Clock];
/// A guest that is about to shut down is let go so it hears the power button. Its clock can wait.
const BEFORE_SHUTDOWN: [Step; 2] = [Step::Release, Step::Unnote];
const BEFORE_SHUTDOWN_PARKED: [Step; 3] = [Step::Unpark, Step::Release, Step::Unnote];

/// The steps for this task's machine: with the daemon's, if a daemon serves its guest.
fn steps<'a>(task: &Task, plain: &'a [Step], parked: &'a [Step]) -> &'a [Step] {
    if pause::parks_daemon(&task.machine) { parked } else { plain }
}

/// Holds the running machine in this task's slot. A second pause changes nothing.
pub(super) fn pause(task: &mut Task) -> Result<()> {
    if let Some(why) = pause::refusal(task.context, &task.machine) {
        return Err(Failure(why));
    }
    if task.pid().is_none() {
        return Err(Failure::new(NOT_RUNNING));
    }
    if pause::on_purpose(task.context, &task.machine, None) {
        return Ok(());
    }
    task.step("Pausing the machine");
    take(task, steps(task, &PAUSE, &PAUSE_PARKED))
}

/// Lets a machine paused on purpose go on, and sets its guest's clock. One that isn't paused is left
/// as it is. This is never turned off, so a machine paused before still goes on.
pub(super) fn go_on(task: &mut Task) -> Result<()> {
    if !pause::on_purpose(task.context, &task.machine, None) {
        return Ok(());
    }
    if task.pid().is_none() {
        // Its QEMU has gone, and the note with it.
        pause::remove_note(task.context)?;
        return Err(Failure::new(NOT_RUNNING));
    }
    task.step("Continuing the machine");
    take(task, steps(task, &CONTINUE, &CONTINUE_PARKED))
}

/// A machine paused on purpose goes on before it is asked to shut down, so its guest hears it.
pub(super) fn before_shutdown(task: &mut Task) -> Result<()> {
    if !pause::on_purpose(task.context, &task.machine, None) || task.pid().is_none() {
        return Ok(());
    }
    task.step("Continuing the machine, so it can shut down");
    take(task, steps(task, &BEFORE_SHUTDOWN, &BEFORE_SHUTDOWN_PARKED))
        .map_err(|_| Failure::new(NOT_SHUT_DOWN))
}

fn take(task: &mut Task, steps: &[Step]) -> Result<()> {
    for (at, step) in steps.iter().enumerate() {
        if let Err(failure) = one(task, *step) {
            for done in steps[..at].iter().rev() {
                undo(task, *done);
            }
            return Err(failure);
        }
    }
    Ok(())
}

fn one(task: &mut Task, step: Step) -> Result<()> {
    match step {
        Step::Note => Ok(pause::write_note(task.context, &task.machine)?),
        Step::Hold => vm(task).stop().map(drop).map_err(|_| Failure::new(STOP_REFUSED)),
        Step::Park => park(task),
        Step::Unpark => {
            unpark(task);
            Ok(())
        }
        Step::Release => release(task),
        Step::Unnote => Ok(pause::remove_note(task.context)?),
        Step::Clock => {
            set_clock(task);
            Ok(())
        }
    }
}

/// What undoes a step a later one failed after. A guest let go is not held again: it runs, and
/// its note is what is still to go. A guest that stays held has its daemon parked again.
fn undo(task: &mut Task, step: Step) {
    match step {
        Step::Note => {
            let _ = pause::remove_note(task.context);
        }
        Step::Hold => {
            let _ = vm(task).cont();
        }
        Step::Park => {
            let _ = task.context.ask_daemon(None, Op::Unpark);
        }
        Step::Unpark => {
            if let Err(error) = task.context.ask_daemon(None, Op::Park) {
                log(task, &format!("the GPU daemon was not parked again: {error}"));
            }
        }
        Step::Release | Step::Unnote | Step::Clock => {}
    }
}

/// Parks the daemon. One that doesn't answer in time may still park later, so it is told to unpark,
/// before the steps before this one let the guest go.
fn park(task: &Task) -> Result<()> {
    let Err(error) = task.context.ask_daemon(None, Op::Park) else { return Ok(()) };
    log(task, &format!("the GPU daemon did not park: {error}"));
    if error.kind() == std::io::ErrorKind::NotFound {
        return Err(Failure::new(OLDER_DAEMON));
    }
    let _ = task.context.ask_daemon(None, Op::Unpark);
    Err(Failure::new(PARK_FAILED))
}

/// Unparks the daemon. One that doesn't answer leaves a line on the row, and the guest goes on.
fn unpark(task: &mut Task) {
    if let Err(error) = task.context.ask_daemon(None, Op::Unpark) {
        log(task, &format!("the GPU daemon did not unpark: {error}"));
        say(task, UNPARK_FAILED);
    }
}

/// A line for the row, after any said before it in this task.
fn say(task: &mut Task, line: &str) {
    if task.error.is_empty() {
        task.error = line.to_owned();
    } else {
        task.error = format!("{} {line}", task.error);
    }
}

fn log(task: &Task, line: &str) {
    let _ = crate::log::write_log(task.context, &format!("{}: {line}", task.machine.name));
}

/// The VM in this task's slot.
fn vm<'a>(task: &Task<'a>) -> Box<dyn VmmControl + 'a> {
    vm_in_slot(task.context, None)
}

/// Lets the guest go, then asks QEMU where it stands. A busy monitor that answered the command is
/// taken at its word, as it is for a stop.
fn release(task: &Task) -> Result<()> {
    let vm = vm(task);
    let answered = vm.cont();
    match vm.is_running() {
        Ok(Some(true)) => Ok(()),
        Ok(None) | Err(_) if answered.is_ok() => Ok(()),
        _ => Err(Failure::new(CONT_REFUSED)),
    }
}

/// A Windows guest's clock is set through its agent, and an Ubuntu guest's through the shell its install
/// gave the host. Ubuntu's own time service steps a clock only as it starts and then moves it slowly, so
/// a guest held for half an hour would be wrong for hours. Any other guest is left to its own time
/// service: Guesthouse has no way in to set theirs.
fn set_clock(task: &mut Task) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let is_set = match task.machine.kind {
        Kind::Windows => task.ask_guest(&clock_script(now), CLOCK_SECONDS).contains(CLOCK_SET),
        Kind::Linux if task.machine.has_ssh_key(task.context) => {
            let now = format!("{now}\n");
            let answer =
                task.context.ask_shell(&task.machine, &clock_command(), now.as_bytes(), CLOCK_SECONDS);
            matches!(answer, ShellAnswer::Ran { status: 0, output } if output.contains(CLOCK_SET))
        }
        Kind::Linux | Kind::Plain => return,
    };
    if !is_set {
        say(task, CLOCK_NOT_SET);
    }
}

/// Moves the guest's clock by how far it is from the host's time when this was written.
fn clock_script(host_ms: u128) -> String {
    format!(
        "$behind = {host_ms} - [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()\n\
         if ([Math]::Abs($behind) -gt {CLOCK_SLACK_MS}) {{ \
         Set-Date -Adjust ([TimeSpan]::FromMilliseconds($behind)) -ErrorAction Stop | Out-Null }}\n\
         '{CLOCK_SET}'"
    )
}

/// The same for an Ubuntu guest, which reads the host's time on its standard input.
fn clock_command() -> String {
    format!(
        "read -r host && [ -n \"$host\" ] && behind=$((host - $(date +%s%3N))) && \
         if [ ${{behind#-}} -gt {CLOCK_SLACK_MS} ]; then \
         date -u -s \"@$((host / 1000)).$(printf %03d $((host % 1000)))\" >/dev/null; fi && \
         echo '{CLOCK_SET}'"
    )
}

#[cfg(test)]
mod tests;
