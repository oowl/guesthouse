//! Model tests, in the Windows app's style: an app with made-up machines in a scratch store, fed
//! `UiAction`s and messages, and what it would show (`view_model::build`) looked at. Jobs are held
//! (`Jobs::held`): a test sees what was asked, and runs them when it chooses (`run_jobs`), against
//! the scratch store only. Each area has its own file here.

mod all_machines;
mod backend;
mod devices;
mod dialogs;
mod display;
mod gpu_loss;
mod library;
mod network;
mod new_machine;
mod overview;
mod palette;
mod printers;
mod quiet;
mod settings;
mod shell;
mod start_drive;
mod storage;
mod updates;

use crate::app::{App, Message};
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::testing::{Scratch, scratch_context};
use guesthouse_ui::{AppModel, UiAction};
use std::sync::Arc;

/// An app with these machines, saved in the scratch store as well, so a job that reads one finds it.
pub fn app_with(scratch: &Scratch, machines: Vec<Machine>) -> App {
    let context = Arc::new(scratch_context(scratch));
    for machine in &machines {
        std::fs::create_dir_all(machine.folder(&context)).unwrap();
        machine.save(&context).unwrap();
    }
    App::for_tests(context, machines)
}

/// The made-up machines of the preview: a Windows, an Ubuntu and a plain machine.
pub fn machines(scratch: &Scratch) -> Vec<Machine> {
    use guesthouse_app_core::machine::Kind;
    let file = |name: String| scratch.path(&name).to_string_lossy().into_owned();
    let made = |id: &str, name: &str, kind: Kind| {
        let mut machine =
            Machine::new(id, name, &file(format!("disks/{id}.qcow2")), &file(format!("disks/{id}.vars")));
        machine.kind = kind;
        machine
    };
    vec![made("w11", "Windows 11", Kind::Windows), made("ubuntu", "Ubuntu", Kind::Linux)]
}

/// Does what the window would send, and gives what it would show next.
pub fn act(app: &mut App, action: UiAction) -> AppModel {
    app.update(Message::Ui(action));
    crate::view_model::build(app)
}

/// Runs the held jobs here, one after another, and feeds their answers back.
pub fn run_jobs(app: &mut App) {
    for job in app.jobs.take() {
        let answer = (job.run)(&app.context.clone());
        app.update(answer);
    }
}
