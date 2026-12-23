//! Bug reports: what's gathered about one machine and this PC, made into one file the tester can send
//! to the developer with a click, or save. Both `guesthouse-report` and the app's dialog use this.
//!
//! - `collect` gathers each part from a list of its own, and never stops for one that can't be read.
//! - `scrub` and `trim` make each file fit to send, and `bundle` packs them with a manifest.
//! - `send` posts the bundle, and `issue_link` offers a GitHub issue with its ID afterwards.
//!
//! Nothing here sends anything unless the tester asks. From the guest, a report has its serial port's
//! output, what a running Windows guest's agent says of its own logs, display events, adapter, build
//! and crash dumps by name, each of which the tester can leave out, and whatever the app's log quotes
//! of the guest's answers to the app's own scripts. Never its memory, its disk or a dump.

pub mod bundle;
pub mod collect;
pub mod endpoint;
pub mod issue_link;
pub mod kind;
pub mod scrub;
pub mod send;
pub mod summary;
pub(crate) mod trim;

#[cfg(test)]
mod golden;

pub use bundle::{Bundle, Words, write_bundle};
pub use collect::{Collection, Request, chosen_machine, collect, latest_machine};
pub use kind::ProblemKind;
pub use scrub::Scrubber;

use crate::context::Context;
use crate::log::read_log;
use crate::machine::{sorted_names, valid_id};
use std::fs;
use std::path::PathBuf;

const REPORTS_FOLDER: &str = "reports";
/// Reports the app made and kept, newest first, so a tester can save one after sending it.
const KEPT_REPORTS: usize = 3;

/// Where the app writes the reports it makes, beside its log.
pub fn reports_folder(context: &Context) -> PathBuf {
    context.paths.state.join(REPORTS_FOLDER)
}

/// Gathers and writes a report in the app's own folder, and leaves only the newest few there.
pub fn write_in_reports_folder(
    context: &Context,
    collection: &Collection,
    words: &Words,
) -> crate::Result<Bundle> {
    let folder = reports_folder(context);
    crate::context::make_private_folder(&folder)?;
    let scrubber = scrubber_for(context, collection.machine.as_deref());
    let bundle = write_bundle(collection, words, &scrubber, &folder)?;
    let mut kept: Vec<PathBuf> = fs::read_dir(&folder)?.flatten().map(|entry| entry.path()).collect();
    // The names hold the time, so the newest sort last.
    kept.sort();
    let old = kept.len().saturating_sub(KEPT_REPORTS);
    for path in &kept[..old] {
        let _ = fs::remove_file(path);
    }
    Ok(bundle)
}

/// What to tell the tester before they send, if the report would be thin: no logs of the machine
/// running, or a machine that isn't running to ask. One message for both, and none for a machine that
/// couldn't be running for the problem they have. Sending anyway is always theirs to choose. The words
/// are every host's, from `guesthouse-report-core`.
pub fn before_sending(collection: &Collection, kind: ProblemKind) -> Option<String> {
    guesthouse_report_core::warning::before_sending(
        collection.machine.is_some(),
        collection.machine_running,
        collection.has_run_logs,
        kind,
    )
}

/// The drives this PC has now, but for their partitions, and those its machines are set to, plugged in or
/// not.
fn drive_names(context: &Context) -> Vec<String> {
    let is_partition =
        |name: &String| name.rsplit_once("-part").is_some_and(|(_, number)| number.parse::<u32>().is_ok());
    let here = sorted_names(&context.drive_ids).into_iter().filter(|name| !is_partition(name));
    let (machines, _) = crate::machine::load_all(context);
    let set = machines.iter().flat_map(crate::machine::Machine::every_drive).map(|drive| drive.id);
    here.chain(set).collect()
}

/// What takes this PC's names out of a report, its drives' too, and every machine's ID, with `about` as
/// `<machine>`.
pub fn scrubber_for(context: &Context, about: Option<&str>) -> Scrubber {
    let ids: Vec<String> =
        sorted_names(&context.paths.machines).into_iter().filter(|name| valid_id(name)).collect();
    let scrubber = Scrubber::for_this_pc(&context.paths.home)
        .with_machines(about, &ids)
        .with_drives(&drive_names(context));
    match about.and_then(|id| crate::machine::load(context, id).ok()) {
        Some(machine) => scrubber.with_guest_account(&machine.user),
        None => scrubber,
    }
}

/// The link to a new issue for a sent report, with the app's own log, scrubbed, for its excerpt.
pub fn new_issue_link(context: &Context, report_id: &str, bundle: &Bundle, description: &str) -> String {
    let scrubber = scrubber_for(context, bundle.machine.as_deref());
    let log = scrubber.scrub(&read_log(context));
    let description = scrubber.scrub_machines(description);
    issue_link::issue_link(report_id, &bundle.summary, &description, &issue_link::failure_excerpt(&log))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::write_log;
    use crate::testing::{Scratch, scratch_context};

    /// Two machines, named by their users, as the store has them.
    fn store_with_machines(scratch: &Scratch) -> Context {
        let context = scratch_context(scratch);
        for id in ["quillons-games", "work-box"] {
            fs::create_dir_all(context.paths.machines.join(id)).unwrap();
        }
        context
    }

    #[test]
    fn a_thin_report_says_so_once_and_not_for_a_machine_that_cant_run() {
        let thin = Collection { machine: Some("w11".into()), ..Collection::default() };
        let both = before_sending(&thin, ProblemKind::WrongPicture).unwrap();
        assert!(both.contains("no logs of the machine running") && both.contains("inside the guest"));
        let no_logs = before_sending(&thin, ProblemKind::WontStart).unwrap();
        assert!(!no_logs.contains("inside the guest"), "a machine that won't start can't be running");
        let logged = Collection { has_run_logs: true, ..thin.clone() };
        assert_eq!(before_sending(&logged, ProblemKind::WontStart), None);
        assert_eq!(before_sending(&logged, ProblemKind::InstallFailed), None);
        assert!(before_sending(&logged, ProblemKind::Slow).unwrap().contains("isn't running"));
        let running = Collection { machine_running: true, ..logged };
        assert_eq!(before_sending(&running, ProblemKind::Slow), None);
        assert_eq!(
            before_sending(&Collection::default(), ProblemKind::Slow),
            None,
            "no machine, nothing to say"
        );
    }

    #[test]
    fn no_drives_name_reaches_a_report_plugged_in_or_only_set() {
        use crate::host_drives::system_drive::tests::{DRIVE, chosen, pc_with_windows};
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let unplugged = crate::machine::Drive::new("usb-Quillons_Stick_77");
        let machine = crate::machine::Machine {
            system_drive: chosen(),
            drives: vec![unplugged],
            ..crate::machine::Machine::new("w11", "W11", "/d.qcow2", "/v.fd")
        };
        machine.save(&context).unwrap();
        let said = format!("the drive {DRIVE} is mounted at {DRIVE}-part2, usb-Quillons_Stick_77 is missing");
        for about in [Some("w11"), None] {
            assert_eq!(
                scrubber_for(&context, about).scrub(&said),
                "the drive <drive> is mounted at <drive>-part2, <drive> is missing"
            );
        }
    }

    #[test]
    fn no_machines_id_reaches_the_bundle_or_the_issue() {
        let scratch = Scratch::new();
        let context = store_with_machines(&scratch);
        let disk = context.paths.machines.join("quillons-games/disk.qcow2");
        write_log(&context, &format!("start opened {}", disk.display())).unwrap();
        write_log(&context, "app: quillons-games did not start, as work-box has the card").unwrap();
        let mut collection = Collection { machine: Some("quillons-games".into()), ..Collection::default() };
        collection.add("app/guesthouse.log", crate::log::read_log(&context));
        let words = Words { description: "quillons-games went black".into(), contact: String::new() };
        let bundle = write_in_reports_folder(&context, &collection, &words).unwrap();
        let unpacked = scratch.path("unpacked");
        fs::create_dir_all(&unpacked).unwrap();
        let tar =
            std::process::Command::new("tar").arg("-xzf").arg(&bundle.path).arg("-C").arg(&unpacked).status();
        assert!(tar.unwrap().success());
        let all = std::process::Command::new("grep").args(["-r", "-h", ""]).arg(&unpacked).output().unwrap();
        let all = String::from_utf8_lossy(&all.stdout);
        assert!(!all.contains("quillons-games") && !all.contains("work-box"), "{all}");
        assert!(all.contains("machines/<machine>/disk.qcow2"), "{all}");
        assert!(all.contains("<machine> did not start, as <machine-2> has the card"));
        assert!(all.contains("<machine> went black"));

        let link = new_issue_link(&context, "0123456789", &bundle, &words.description);
        assert!(!link.contains("quillons") && !link.contains("work-box"), "{link}");
        assert!(link.contains("%3Cmachine%3E%20did%20not%20start%2C%20as%20%3Cmachine-2%3E"), "{link}");
        assert!(link.contains("%3Cmachine%3E%20went%20black"));
    }
}
