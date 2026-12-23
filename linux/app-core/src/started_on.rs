//! What a running Windows machine was started on, so the app can say when this PC has since got
//! something newer for it.
//!
//! Every start of a Windows machine brings the guest the files of this build of the app, of this PC's
//! graphics driver, and the display driver that came with the app. A machine that stays on through an
//! update of any of them keeps what it was started with, and nothing said so. A start that succeeds
//! now leaves a note of the three in the machine's folder, and while the machine runs the note is read
//! against what this PC has. Nothing is asked of the guest for it. The app brings a running machine
//! the guest files of a new build itself (`actions/running_tools.rs`), which the note then names;
//! the drivers wait for the next start.
//!
//! A machine started by a build from before this has no note and gets no notice until its next start.

use crate::actions::Task;
use crate::auto_snapshot::risks::host_driver_version;
use crate::context::Context;
use crate::display::DriverPackage;
use crate::log::write_log;
use crate::machine::Machine;
use crate::settings::write_json;
use crate::updates::VERSION;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const NOTE_FILE: &str = "started-on.json";

/// What a start brings a guest. A part this PC can't name is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedOn {
    /// The build of the app.
    #[serde(default)]
    pub app: String,
    /// The version of the graphics driver this PC has for the machine's card.
    #[serde(default)]
    pub driver: String,
    /// The display driver package that came with the app.
    #[serde(default)]
    pub display: String,
}

fn file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(NOTE_FILE)
}

/// What a start of this machine would bring it now.
pub fn now(context: &Context, machine: &Machine) -> StartedOn {
    StartedOn {
        app: VERSION.to_owned(),
        driver: host_driver_version(context, machine).unwrap_or_default(),
        // A start puts no display driver in a Windows on a drive of this PC.
        display: DriverPackage::find(context)
            .filter(|_| !machine.starts_from_drive())
            .map(|package| package.id)
            .unwrap_or_default(),
    }
}

/// Notes what this start brought. A note that can't be written only costs the notice.
pub fn note(task: &Task) {
    let brought = now(task.context, &task.machine);
    if let Err(failure) = write_json(&file(task.context, &task.machine), &brought) {
        let _ = write_log(task.context, &format!("started on: could not write the note: {}", failure.0));
    }
}

/// Notes that the running machine has this build's guest files, keeping what the note says of the
/// drivers. A machine with no note gets one that names the build alone.
pub(crate) fn brought_tools(context: &Context, machine: &Machine) {
    let noted = StartedOn { app: VERSION.to_owned(), ..read(context, machine).unwrap_or_default() };
    if let Err(failure) = write_json(&file(context, machine), &noted) {
        let _ = write_log(context, &format!("started on: could not write the note: {}", failure.0));
    }
}

/// What the note says, if there is one to read.
pub fn read(context: &Context, machine: &Machine) -> Option<StartedOn> {
    serde_json::from_str(&fs::read_to_string(file(context, machine)).ok()?).ok()
}

/// What waits for a running machine's next start, in a sentence, or nothing. For a machine that is
/// running: one that is off gets it all at its start anyway.
pub fn waiting(context: &Context, machine: &Machine) -> Option<String> {
    if !machine.has_gpu() {
        return None;
    }
    said(&read(context, machine)?, &now(context, machine))
}

/// The sentence for what changed between a start and now. A part either side can't name is left out,
/// as there is nothing to compare.
pub fn said(then: &StartedOn, now: &StartedOn) -> Option<String> {
    let changed = |then: &str, now: &str| !then.is_empty() && !now.is_empty() && then != now;
    let mut new = Vec::new();
    if changed(&then.app, &now.app) {
        new.push(format!("the guest files of Guesthouse {} (it runs {}'s)", now.app, then.app));
    }
    if changed(&then.driver, &now.driver) {
        new.push(format!("graphics driver {} (it runs {})", now.driver, then.driver));
    }
    if changed(&then.display, &now.display) {
        new.push("a newer display driver".to_owned());
    }
    let list = match &new[..] {
        [] => return None,
        [one] => one.clone(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    };
    Some(format!("This machine's next start brings it {list}. Restart it when it suits you."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::Kind;
    use crate::testing::{Scratch, scratch_context};

    fn on(app: &str, driver: &str, display: &str) -> StartedOn {
        StartedOn { app: app.to_owned(), driver: driver.to_owned(), display: display.to_owned() }
    }

    #[test]
    fn nothing_new_says_nothing() {
        assert_eq!(said(&on("0.19.2", "620.10", "a"), &on("0.19.2", "620.10", "a")), None);
        // What one side can't name is not a change.
        assert_eq!(said(&on("0.19.2", "", "a"), &on("0.19.2", "620.10", "")), None);
    }

    #[test]
    fn each_new_part_is_named_with_what_the_machine_runs() {
        assert_eq!(
            said(&on("0.19.2", "620.10", "a"), &on("0.19.3", "620.10", "a")).unwrap(),
            "This machine's next start brings it the guest files of Guesthouse 0.19.3 (it runs 0.19.2's). \
             Restart it when it suits you."
        );
        assert_eq!(
            said(&on("0.19.2", "620.10", "a"), &on("0.19.3", "620.12", "b")).unwrap(),
            "This machine's next start brings it the guest files of Guesthouse 0.19.3 (it runs 0.19.2's), \
             graphics driver 620.12 (it runs 620.10) and a newer display driver. Restart it when it suits you."
        );
        assert_eq!(
            said(&on("0.19.2", "25.1", "a"), &on("0.19.2", "25.2", "b")).unwrap(),
            "This machine's next start brings it graphics driver 25.2 (it runs 25.1) and a newer display \
             driver. Restart it when it suits you."
        );
    }

    #[test]
    fn a_start_notes_what_it_brought_and_then_nothing_waits() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let disk = scratch.write("disk", "").display().to_string();
        let windows = Machine { kind: Kind::Windows, ..Machine::new("win", "Win", &disk, &disk) };
        windows.save(&context).unwrap();
        let host = crate::vm_host::stand_in::RecordingHost::default();
        note(&Task::new(&context, &host, "start", windows.clone()));
        let noted = read(&context, &windows).expect("the note");
        assert_eq!(noted, now(&context, &windows));
        assert_eq!(noted.app, VERSION);
        assert_eq!(waiting(&context, &windows), None);
    }

    #[test]
    fn a_machine_with_no_note_or_no_gpu_part_has_nothing_waiting() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let disk = scratch.write("disk", "").display().to_string();
        let windows = Machine { kind: Kind::Windows, ..Machine::new("win", "Win", &disk, &disk) };
        fs::create_dir_all(windows.folder(&context)).unwrap();
        assert_eq!(waiting(&context, &windows), None, "started before there were notes");
        // A note of an older build, and the notice is there, for a Windows machine only.
        let older = on("0.0.1", "", "");
        write_json(&file(&context, &windows), &older).unwrap();
        assert_eq!(read(&context, &windows), Some(older.clone()));
        assert!(waiting(&context, &windows).unwrap().contains(&format!("Guesthouse {VERSION}")));
        let plain = Machine { kind: Kind::Plain, ..windows.clone() };
        assert_eq!(waiting(&context, &plain), None);
        // A note of this build says nothing.
        write_json(&file(&context, &windows), &now(&context, &windows)).unwrap();
        assert_eq!(waiting(&context, &windows), None);
    }
}
