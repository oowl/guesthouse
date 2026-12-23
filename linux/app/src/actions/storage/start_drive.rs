//! Starting a machine from a whole drive of this PC, and what the user has to do for it outside the app.
//! Every check is `app-core`'s, made on a job's thread as `guesthouse-vm set NAME system-drive` makes it.

use super::{StorageMsg, ask};
use crate::app::{App, Message};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::host_drives::system_drive::{Standing, find, offer as standings};
use guesthouse_app_core::machine::{Machine, load};
use guesthouse_app_core::system_drive::{first_steps, use_drive};
use guesthouse_ui::areas::storage::{StartDriveVm, StorageAsk};

/// What a drive's row says when only the udev rule is missing.
pub const NO_ACCESS: &str = "This user can't read and write it.";

/// Asks which drive, and reads which there are.
pub(super) fn offer(app: &mut App, machine: &Machine) {
    ask(app, &machine.id, StorageAsk::StartDrive { offered: None });
    let machine = machine.clone();
    app.jobs.spawn(format!("list start drives {}", machine.id), move |context| {
        Message::Storage(StorageMsg::StartOffered(machine.id.clone(), list(context, &machine)))
    });
}

fn list(context: &Context, machine: &Machine) -> Vec<StartDriveVm> {
    standings(context, machine)
        .into_iter()
        .map(|(drive, standing)| {
            let mut lines = vec![drive.id.clone()];
            match &standing {
                Standing::Fits => {}
                Standing::NeedsAccess => lines.push(NO_ACCESS.to_owned()),
                Standing::Refused(why) => lines.push(why.clone()),
            }
            StartDriveVm {
                title: drive.title(),
                id: drive.id,
                subtitle: lines.join("\n"),
                can_pick: standing == Standing::Fits,
                needs_access: standing == Standing::NeedsAccess,
            }
        })
        .collect()
}

pub(super) fn offered(app: &mut App, id: &str, list: Vec<StartDriveVm>) {
    if let Some((about, StorageAsk::StartDrive { offered })) = app.areas.storage.asking.as_mut()
        && about == id
    {
        *offered = Some(list);
    }
}

pub(super) fn pick(app: &mut App, id: &str, drive: String) {
    app.areas.storage.asking = None;
    app.writes += 1;
    let id = id.to_owned();
    app.jobs.spawn(format!("start from drive {id}"), move |context| {
        let set = choose(context, &id, &drive).map_err(|failure| failure.0);
        Message::Storage(StorageMsg::StartsFromDrive(id, set))
    });
}

fn choose(
    context: &Context,
    id: &str,
    drive: &str,
) -> guesthouse_app_core::Result<(Box<Machine>, StorageAsk)> {
    let mut machine = load(context, id)?;
    use_drive(context, &mut machine, drive)?;
    let token = std::fs::read_to_string(machine.token_file(context))?;
    let first = StorageAsk::StartDriveStep {
        title: "Before Its First Start".to_owned(),
        body: first_steps(context),
        copy: token.trim().to_owned(),
    };
    Ok((Box::new(machine), first))
}

/// The answer to a pick: the machine as saved, and what to do in that Windows first.
pub(super) fn set(app: &mut App, id: &str, set: Result<(Box<Machine>, StorageAsk), String>) {
    let (saved, first) = match set {
        Ok((machine, first)) => (Ok(machine), Some(first)),
        Err(problem) => (Err(problem), None),
    };
    app.update(Message::Saved(id.to_owned(), saved));
    if let Some(first) = first {
        ask(app, id, first);
    }
}

pub(super) fn give_access(app: &mut App, id: &str, drive: String) {
    let id = id.to_owned();
    app.jobs.spawn(format!("start drive access {id}"), move |context| {
        let step = find(context, &drive).and_then(|host| {
            let command = host.access_command()?;
            let body = format!(
                "This user can't open {}. Run this once in a terminal, then choose the drive again, or start \
                 the machine if it is chosen. It gives the drive to your user alone, until the rule is taken \
                 out, which uninstall.sh offers. After this, every program of yours can read and write the \
                 drive, not only the VM.",
                host.title()
            );
            Ok(StorageAsk::StartDriveStep { title: "One Step Needs Root".to_owned(), body, copy: command })
        });
        Message::Storage(StorageMsg::StartAccess(id, step.map_err(|failure| failure.0)))
    });
}

pub(super) fn step(app: &mut App, id: &str, step: Result<StorageAsk, String>) {
    match step {
        Ok(step) => ask(app, id, step),
        Err(problem) => app.problem(problem),
    }
}
