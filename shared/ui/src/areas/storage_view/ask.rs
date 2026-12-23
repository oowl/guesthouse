//! The questions the Storage area asks, each in the section it is about, by the row it is about:
//! growing a disk, adding and removing one, adding a drive, the step that needs root, a snapshot's
//! name, going back and deleting, and a duplicate. One that only needs a yes is `rows.rs`'s
//! `question`; the others hold fields, switches or a list, in a frame that looks the same.

use super::drives::PARTITION_INDENT;
use super::{THROWAWAY_TEXT, act, button};
use crate::areas::PageCx;
use crate::areas::devices::QuestionVm;
use crate::areas::rows::question;
use crate::areas::storage::{
    OfferedDriveVm, SnapshotsVm, StartDriveVm, StorageAction, StorageAsk, StorageField,
};
use crate::components::{BtnKind, DivWhenExt, setting_row, toggle_switch};
use crate::text_input::TextFieldId;
use crate::view::reveal::Asked;
use gpui::{AnyElement, Div, FontWeight, IntoElement, ParentElement, Styled, div, px};
use std::mem::discriminant;

/// A size's field, and a name's.
const SIZE_FIELD: f32 = 110.0;
const NAME_FIELD: f32 = 240.0;

/// What a question's surface says of its answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    /// The answer can't be undone.
    Lasting,
}

/// What has happened to the question `before`, now that it is `now`. One that is typed in is the same
/// one, and one whose drives or cost have come is taller than it was.
pub(crate) fn asked(before: Option<&StorageAsk>, now: Option<&StorageAsk>) -> Asked {
    use StorageAsk::{
        AddDrive, DeleteSnapshot, Duplicate, GoBack, Grow, RemoveDisk, StartDrive, SwitchBackend,
    };
    let Some(now) = now else { return Asked::Nothing };
    let Some(before) = before else { return Asked::Opened };
    let another = match (before, now) {
        (Grow { path: a, .. }, Grow { path: b, .. }) => a != b,
        (RemoveDisk { path: a }, RemoveDisk { path: b }) => a != b,
        (GoBack { tag: a, .. }, GoBack { tag: b, .. }) => a != b,
        (DeleteSnapshot { tag: a, .. }, DeleteSnapshot { tag: b, .. }) => a != b,
        (AddDrive { offered: None }, AddDrive { offered: Some(_) })
        | (StartDrive { offered: None }, StartDrive { offered: Some(_) })
        | (SwitchBackend { cost: None, .. }, SwitchBackend { cost: Some(_), .. })
        | (Duplicate { cost: None, .. }, Duplicate { cost: Some(_), .. }) => return Asked::Grown,
        _ => discriminant(before) != discriminant(now),
    };
    if another { Asked::Opened } else { Asked::Nothing }
}

/// A question that holds more than its words: the title, what it means, `rows`, and its buttons.
fn frame(title: &str, body: &str, tone: Tone, cx: &PageCx) -> Div {
    let p = cx.p;
    let surface = cx.reveal.watch(div());
    surface
        .w_full()
        .my(px(8.0))
        .rounded(px(14.0))
        .bg(if tone == Tone::Lasting { p.red_bg } else { p.surface0 })
        .px(px(14.0))
        .py(px(12.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.to_owned()),
        )
        .when(!body.is_empty(), |d| {
            d.child(div().text_size(px(13.0)).text_color(p.subtext).child(body.to_owned()))
        })
}

/// The rows a question holds, kept together so that only their lines part them.
fn held(rows: impl IntoIterator<Item = Div>) -> Div {
    div().w_full().flex().flex_col().children(rows)
}

/// The question's buttons, at its right: Cancel, then the others.
fn answers(cx: &PageCx, others: impl IntoIterator<Item = AnyElement>) -> Div {
    let cancel = button(cx, "st-ask-cancel", "Cancel", BtnKind::Secondary, true, StorageAction::Cancel);
    div().w_full().flex().flex_wrap().justify_end().gap(px(8.0)).child(cancel).children(others)
}

/// A row whose control is a one-line field.
fn field_row(
    title: &str,
    subtitle: &str,
    (id, field, width): (&'static str, StorageField, f32),
    value: &str,
    placeholder: &str,
    cx: &PageCx,
) -> Div {
    let input = cx.text_field(id, TextFieldId::Storage(field), value, placeholder);
    setting_row(title, subtitle, div().w(px(width)).child(input).into_any_element(), cx.p)
}

/// Grow the disk (`path` none) or an extra disk to a size typed in GiB.
pub(super) fn grow(path: Option<&str>, smallest: u32, size: &str, cx: &PageCx) -> Div {
    let (title, body) = match path {
        None => (
            "Grow the Disk?",
            "The guest will not use the new space until you extend its volume, which on Windows is in Disk \
             Management. The disk cannot shrink again.",
        ),
        Some(_) => (
            "Grow Virtual Disk?",
            "The guest will not use the new space until you extend its volume. The disk cannot shrink again.",
        ),
    };
    let ok = size.trim().parse::<u32>().is_ok_and(|gib| gib >= smallest);
    let field = ("st-grow-size", StorageField::GrowSize, SIZE_FIELD);
    let least = format!("In GiB, at least {smallest}");
    frame(title, body, Tone::Lasting, cx)
        .child(held([field_row("New Size", &least, field, size, &smallest.to_string(), cx)]))
        .child(answers(cx, [button(cx, "st-ask-grow", "Grow", BtnKind::Danger, ok, StorageAction::Confirm)]))
}

pub(super) fn add_disk(size: &str, folder: &str, cx: &PageCx) -> Div {
    let ok = size.trim().parse::<u32>().is_ok_and(|gib| gib >= 1);
    let secondary = |id, label, action| button(cx, id, label, BtnKind::Secondary, true, action);
    let choose = secondary("st-disk-folder", "Choose", StorageAction::ChooseDiskFolder);
    let field = ("st-disk-size", StorageField::DiskSize, SIZE_FIELD);
    frame("Add Virtual Disk", "", Tone::Plain, cx)
        .child(held([
            field_row("Size", "In GiB", field, size, "50", cx),
            setting_row("Folder", folder, choose, cx.p),
        ]))
        .child(answers(
            cx,
            [
                secondary("st-ask-attach", "Attach Existing…", StorageAction::AttachDisk),
                button(cx, "st-ask-create", "Create Disk", BtnKind::Primary, ok, StorageAction::CreateDisk),
            ],
        ))
}

pub(super) fn remove_disk(path: &str, cx: &PageCx) -> Div {
    let body = format!("Detach {path} from this machine, or delete its file too?");
    let answer =
        |id, label, kind, delete| button(cx, id, label, kind, true, StorageAction::RemoveDisk { delete });
    frame("Remove Virtual Disk?", &body, Tone::Lasting, cx).child(answers(
        cx,
        [
            answer("st-ask-detach", "Detach Only", BtnKind::Secondary, false),
            answer("st-ask-delete-file", "Delete File", BtnKind::Danger, true),
        ],
    ))
}

/// The drives of this PC, each with Add where it can be given.
pub(super) fn add_drive(offered: Option<&[OfferedDriveVm]>, cx: &PageCx) -> Div {
    let said = |words: &str| vec![setting_row(words, "", div().into_any_element(), cx.p)];
    let rows = match offered {
        None => said("Looking at this PC's drives"),
        Some([]) => said("No drive found"),
        Some(list) => {
            list.iter().enumerate().flat_map(|(n, drive)| offered_rows(n, drive, cx)).collect::<Vec<_>>()
        }
    };
    let body = "A whole drive, or one partition of it at a time. What this PC is using, and what another \
                machine has, can't be given.";
    frame("Add a Drive", body, Tone::Plain, cx).child(held(rows)).child(answers(cx, []))
}

/// A drive that can be given, and one row for each partition of it.
fn offered_rows(n: usize, drive: &OfferedDriveVm, cx: &PageCx) -> Vec<Div> {
    let add = |id, can, action| button(cx, id, "Add", BtnKind::Secondary, can, action);
    let whole = add(format!("st-pick-drive-{n}"), drive.can_pick, StorageAction::PickDrive(drive.id.clone()));
    let mut rows = vec![setting_row(&drive.title, &drive.subtitle, whole, cx.p)];
    rows.extend(drive.partitions.iter().enumerate().map(|(m, part)| {
        let action = StorageAction::PickPartition { drive: drive.id.clone(), partition: part.uuid.clone() };
        let pick = add(format!("st-pick-part-{n}-{m}"), part.can_pick, action);
        setting_row(&part.title, &part.subtitle, pick, cx.p).pl(px(PARTITION_INDENT))
    }));
    rows
}

/// The drives a machine can start from, each whole.
pub(super) fn start_drive(offered: Option<&[StartDriveVm]>, cx: &PageCx) -> Div {
    let said = |words: &str| vec![setting_row(words, "", div().into_any_element(), cx.p)];
    let rows = match offered {
        None => said("Looking at this PC's drives"),
        Some([]) => said("No drive found"),
        Some(list) => list.iter().enumerate().map(|(n, drive)| start_drive_row(n, drive, cx)).collect(),
    };
    let body = "A whole drive of this PC with a Windows on it, which the machine then starts from and writes \
                to. The disk image stays as it is, and the machine can go back to it.";
    frame("Start from a Drive", body, Tone::Plain, cx).child(held(rows)).child(answers(cx, []))
}

fn start_drive_row(n: usize, drive: &StartDriveVm, cx: &PageCx) -> Div {
    let (label, can, action) = if drive.needs_access {
        ("Give Access", true, StorageAction::GiveStartDriveAccess(drive.id.clone()))
    } else {
        ("Choose", drive.can_pick, StorageAction::PickStartDrive(drive.id.clone()))
    };
    let pick = button(cx, format!("st-pick-start-{n}"), label, BtnKind::Secondary, can, action);
    setting_row(&drive.title, &drive.subtitle, pick, cx.p)
}

/// The one step that needs root, with its command to copy.
pub(super) fn drive_access(body: &str, command: &str, cx: &PageCx) -> Div {
    step("One Step Needs Root", body, command, cx)
}

/// Something to do outside the app, with what to copy for it.
pub(super) fn step(title: &str, body: &str, copy: &str, cx: &PageCx) -> Div {
    let vm = QuestionVm {
        id: "st-access".to_owned(),
        title: title.to_owned(),
        body: body.to_owned(),
        block: Some(copy.to_owned()),
        confirm: None,
    };
    cx.reveal.watch(question(cx, &vm, act(StorageAction::Cancel), act(StorageAction::Cancel), None))
}

pub(super) fn take_snapshot(name: &str, snaps: &SnapshotsVm, cx: &PageCx) -> Div {
    let ok = snaps.can_take && !name.trim().is_empty();
    let field = ("st-snapshot-name", StorageField::SnapshotName, NAME_FIELD);
    frame("Take a Snapshot", &snaps.take_body, Tone::Plain, cx)
        .child(held([field_row("Name", "", field, name, "", cx)]))
        .child(answers(
            cx,
            [button(cx, "st-ask-take", "Take Snapshot", BtnKind::Primary, ok, StorageAction::Confirm)],
        ))
}

/// A question that only needs a yes, which can't be undone.
pub(super) fn yes_no(title: &str, body: &str, yes: &str, cx: &PageCx) -> Div {
    let vm = QuestionVm {
        id: "st-ask".to_owned(),
        title: title.to_owned(),
        body: body.to_owned(),
        block: None,
        confirm: Some((yes.to_owned(), true)),
    };
    cx.reveal.watch(question(cx, &vm, act(StorageAction::Confirm), act(StorageAction::Cancel), None))
}

/// Switch to the native backend, or to QEMU, once it is known what that takes.
pub(super) fn switch_backend(native: bool, cost: Option<&str>, cx: &PageCx) -> Div {
    let title = if native { "Switch to the Native Backend?" } else { "Switch to QEMU?" };
    let body = cost.unwrap_or("Looking at its disks");
    let ok = cost.is_some();
    frame(title, body, Tone::Plain, cx).child(answers(
        cx,
        [button(cx, "st-ask-switch", "Switch", BtnKind::Primary, ok, StorageAction::Confirm)],
    ))
}

pub(super) fn duplicate(
    name: &str,
    cost: Option<&str>,
    throwaway: bool,
    locked: bool,
    delete: bool,
    cx: &PageCx,
) -> Div {
    let body = cost.map_or_else(
        || "Working out what the copy costs".to_owned(),
        |cost| {
            format!(
                "{cost} The copy has its own network address. Its guest and this one each get a new agent token \
                 at their next start."
            )
        },
    );
    let switch =
        |id, on, enabled, action| toggle_switch(id, on, enabled, cx.p, cx.on(act(action))).into_any_element();
    let clean = switch("st-copy-throwaway", throwaway, !locked, StorageAction::ToggleCopyThrowaway);
    let gone = switch("st-copy-delete", delete, throwaway, StorageAction::ToggleCopyDelete);
    let ok = cost.is_some() && !name.trim().is_empty();
    let field = ("st-copy-name", StorageField::CopyName, NAME_FIELD);
    frame("Duplicate", &body, Tone::Plain, cx)
        .child(held([
            field_row("Name", "", field, name, "", cx),
            setting_row("Throwaway", THROWAWAY_TEXT, clean, cx.p),
            setting_row(
                "Delete It Once It Has Stopped",
                "After its first run, the whole copy goes, when the app or guesthouse-vm next looks.",
                gone,
                cx.p,
            ),
        ]))
        .child(answers(
            cx,
            [button(cx, "st-ask-duplicate", "Duplicate", BtnKind::Primary, ok, StorageAction::Confirm)],
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_in_a_question_does_not_open_it_again() {
        let add = |size: &str| StorageAsk::AddDisk { size: size.into(), folder: "/m".into() };
        assert_eq!(asked(None, Some(&add("40"))), Asked::Opened);
        assert_eq!(asked(Some(&add("40")), Some(&add("50"))), Asked::Nothing);
        assert_eq!(asked(Some(&add("40")), None), Asked::Nothing);
        let delete = |tag: &str| StorageAsk::DeleteSnapshot {
            tag: tag.into(),
            title: "Delete?".into(),
            body: String::new(),
        };
        assert_eq!(asked(Some(&add("40")), Some(&delete("a"))), Asked::Opened);
        assert_eq!(asked(Some(&delete("a")), Some(&delete("a"))), Asked::Nothing);
        assert_eq!(asked(Some(&delete("a")), Some(&delete("b"))), Asked::Opened);
        let drives = |offered| StorageAsk::AddDrive { offered };
        assert_eq!(asked(Some(&drives(None)), Some(&drives(Some(Vec::new())))), Asked::Grown);
        assert_eq!(asked(Some(&drives(Some(Vec::new()))), Some(&drives(Some(Vec::new())))), Asked::Nothing);
    }
}
