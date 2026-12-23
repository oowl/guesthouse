//! Going back to a raw disk's snapshot, cut short at every point.

use super::super::raw::tests::{live_on, native, time_of};
use super::*;
use crate::actions::run_task;
use crate::cut::run_cut_at;
use crate::disk_image::whole::tests::both_kinds_of_drive;
use crate::machine::sorted_names;
use crate::snapshots::{go_back, make_snapshot};
use crate::testing::{Scratch, scratch_context};
use crate::vm_host::stand_in::RecordingHost;

const MOST_POINTS: usize = 40;

#[test]
fn going_back_cut_short_anywhere_leaves_one_whole_disk_and_the_next_task_finishes_it() {
    for (scratch, _) in both_kinds_of_drive() {
        let context = scratch_context(&scratch);
        let machine = native(&context);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
        let tag = make_snapshot(&mut task, "One", false).unwrap();
        let (mut whole, mut old, mut finished) = (false, 0, 0);
        for points in 0..MOST_POINTS {
            live_on(&context, &machine, 2);
            let mut task = Task::new(&context, &host, "go_back", machine.clone());
            let done = run_cut_at(points, || go_back(&mut task, &tag));
            whole = done.is_some();
            let (byte, _) = time_of(&context, &machine);
            assert!(byte == 1 || byte == 2, "cut at {points}");
            // Any task finishes it first. Growing is refused at this size, which changes nothing.
            let mark = mark_file(&context, &machine).exists();
            let _ = run_task(&context, &host, "grow", "raw", &["0".into()]);
            let (byte, same) = time_of(&context, &machine);
            assert!(same, "the disk, the firmware settings and the TPM are of one time, cut at {points}");
            assert_eq!(byte, if mark || whole { 1 } else { 2 }, "cut at {points}");
            assert!(!mark_file(&context, &machine).exists());
            assert!(!sorted_names(&machine.folder(&context)).iter().any(|name| name.ends_with(COPY_SUFFIX)));
            old += usize::from(byte == 2);
            finished += usize::from(mark);
            if whole {
                break;
            }
        }
        assert!(whole && old > 0 && finished > 3, "{old} {finished}");
        let left = sorted_names(&machine.folder(&context));
        let unfinished = [".new", ".old", ".going-back"];
        assert!(!left.iter().any(|name| unfinished.iter().any(|end| name.ends_with(end))), "{left:?}");
        assert_eq!(super::super::list_snapshots(&context, &machine).len(), 1, "the snapshot is only read");
    }
}

/// The copy is gone, by hand or with its drive, so nothing can finish it and nothing had changed.
#[test]
fn one_that_can_not_be_finished_is_said_once_and_holds_nothing_up() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let tag = make_snapshot(&mut task, "One", false).unwrap();
    live_on(&context, &machine, 2);
    let copy = own_files::begin(&context, &machine, Path::new(&machine.disk), COPY_SUFFIX).unwrap();
    copy.give_up();
    let mark = Mark { tag: tag.clone(), copy: copy.file, old: FileId::of(Path::new(&machine.disk)).unwrap() };
    fs::write(mark_file(&context, &machine), serde_json::to_vec(&mark).unwrap()).unwrap();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    assert!(finish_cut_short(&mut task).unwrap_err().0.contains("the machine is as it was"));
    assert_eq!(time_of(&context, &machine), (2, true));
    finish_cut_short(&mut task).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert_eq!(time_of(&context, &machine), (1, true));
}

/// The disk is the snapshot's already, or some other by now, and nothing says that the rest is too.
#[test]
fn one_nobody_can_tell_the_end_of_holds_every_task_up_but_going_back_again() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let [tag, other] = ["One", "Two"].map(|name| make_snapshot(&mut task, name, false).unwrap());
    let refused = || {
        let mut start = Task::new(&context, &host, "start", machine.clone());
        let said = finish_cut_short(&mut start).unwrap_err().0;
        assert!(said.contains("can't be told") && mark_file(&context, &machine).exists(), "{said}");
    };
    // Cut right after the disk was replaced, and the snapshot is gone since.
    let cut_after_the_disk = || {
        for points in 0..MOST_POINTS {
            live_on(&context, &machine, 2);
            let mut back = Task::new(&context, &host, GO_BACK_TASK, machine.clone());
            assert!(run_cut_at(points, || go_back(&mut back, &tag)).is_none());
            if time_of(&context, &machine) == (1, false) {
                return;
            }
        }
    };
    cut_after_the_disk();
    let kept = snapshot_file(&context, &machine, &tag, ".fd");
    fs::rename(&kept, scratch.path("away.fd")).unwrap();
    refused();
    refused();
    // Any snapshot does.
    run_task(&context, &host, GO_BACK_TASK, "raw", std::slice::from_ref(&other)).unwrap();
    assert_eq!(time_of(&context, &machine), (1, true));
    assert!(!mark_file(&context, &machine).exists());
    // The disk was put back from somewhere else, so it is neither.
    fs::rename(scratch.path("away.fd"), &kept).unwrap();
    cut_after_the_disk();
    let copy = scratch.path("backup.raw");
    fs::copy(&machine.disk, &copy).unwrap();
    fs::rename(copy, &machine.disk).unwrap();
    refused();
    fs::write(mark_file(&context, &machine), "{").unwrap();
    refused();
    let restarted = run_task(&context, &host, "restart", "raw", &[]).unwrap_err().0;
    assert!(restarted.contains("can't be told") && host.plans.lock().unwrap().is_empty(), "{restarted}");
}

/// Somebody put a disk of their own where the machine's was, and the copy that was to take its place is ready.
#[test]
fn a_disk_put_there_since_a_cut_is_not_replaced_and_the_mark_stays() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let tag = make_snapshot(&mut task, "One", false).unwrap();
    live_on(&context, &machine, 2);
    let ready = |points: &usize| {
        let mut back = Task::new(&context, &host, GO_BACK_TASK, machine.clone());
        run_cut_at(*points, || go_back(&mut back, &tag)).is_none() && mark_file(&context, &machine).exists()
    };
    (0..MOST_POINTS).find(ready).unwrap();
    assert_eq!(time_of(&context, &machine), (2, true), "nothing was replaced yet");
    let kept = scratch.path("away.raw");
    fs::rename(&machine.disk, &kept).unwrap();
    fs::write(&machine.disk, "somebody's").unwrap();
    for action in ["start", "grow"] {
        let said = run_task(&context, &host, action, "raw", &["1".into()]).unwrap_err().0;
        assert!(said.contains("can't be told") && said.contains("going-back.json"), "{said}");
    }
    assert_eq!(fs::read(&machine.disk).unwrap(), b"somebody's");
    // With the machine's own there again, it is finished.
    fs::rename(&kept, &machine.disk).unwrap();
    let _ = run_task(&context, &host, "grow", "raw", &["0".into()]);
    assert_eq!(time_of(&context, &machine), (1, true));
}
