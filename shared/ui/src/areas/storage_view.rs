//! The Storage area, drawn: the sections it puts on a machine's page. The disk, the disc and the
//! copies are here; the snapshots are `storage_view/snapshots.rs`, the extra disks and this PC's
//! drives `storage_view/drives.rs`, the drive a machine starts from `storage_view/start_drive.rs`, what runs
//! it `storage_view/backend.rs`, and the questions all of them ask `storage_view/ask.rs`.

mod ask;
mod backend;
mod drives;
mod snapshots;
mod start_drive;

pub(crate) use ask::asked;

use super::placement::CardId;
use super::rows::{Explain, RowText, explanation, info_button, row, titled};
use super::storage::{CopiesVm, DiscVm, DiskVm, StorageAction, StorageArea, StorageAsk};
use super::{Cards, PageCx};
use crate::components::{BtnKind, Section, clickable_btn, section_block, setting_row, toggle_switch};
use crate::model::{TabId, UiAction};
use gpui::{AnyElement, Div, IntoElement, ParentElement, SharedString, Styled, div, px};

/// Adds the area's sections for `tab` to `out`, below the tab's own.
pub(crate) fn sections(tab: TabId, area: &StorageArea, cx: &PageCx, out: &mut Cards) {
    let asking = area.asking.as_ref();
    let explain = Explain { open: area.explained.as_deref(), action: &explain_action };
    out.put(tab, CardId::Disk, || {
        area.disk.as_ref().map(|disk| {
            let section = disk_section(disk, asking, cx);
            match &area.starts_from {
                Some(from) => start_drive::rows(section, from, asking, cx),
                None => section,
            }
        })
    });
    out.put(tab, CardId::Snapshots, || {
        area.snapshots.as_ref().map(|snaps| snapshots::section(snaps, asking, &explain, cx))
    });
    out.put(tab, CardId::VirtualDisks, || {
        area.extra_disks.as_ref().map(|disks| drives::virtual_disks(disks, asking, &explain, cx))
    });
    out.put(tab, CardId::HostDrives, || {
        area.drives.as_ref().map(|all| drives::host_drives(all, asking, &explain, cx))
    });
    out.put(tab, CardId::Disc, || area.disc.as_ref().map(|disc| disc_section(disc, cx)));
    out.put(tab, CardId::Backend, || {
        area.backend.as_ref().map(|vm| backend::section(vm, asking, &explain, cx))
    });
    out.put(tab, CardId::Copies, || {
        area.copies.as_ref().map(|copies| copies_section(copies, asking, &explain, cx))
    });
}

fn act(action: StorageAction) -> UiAction {
    UiAction::Storage(action)
}

fn explain_action(id: String) -> UiAction {
    act(StorageAction::Explain(id))
}

/// A button that sends `action`, greyed unless `enabled`.
fn button(
    cx: &PageCx,
    id: impl Into<SharedString>,
    label: &str,
    kind: BtnKind,
    enabled: bool,
    action: StorageAction,
) -> AnyElement {
    clickable_btn(id, label, kind, enabled, cx.p, cx.on(act(action))).into_any_element()
}

/// Buttons side by side, for a row's end.
fn buttons(items: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    div().flex().flex_wrap().items_center().justify_end().gap(px(6.0)).children(items).into_any_element()
}

/// `words`, and under them why something here can't be used now.
fn with_why(words: &str, why: Option<&str>) -> String {
    match why {
        Some(why) if words.is_empty() => why.to_owned(),
        Some(why) => format!("{words}\n{why}"),
        None => words.to_owned(),
    }
}

/// A section's title and note, and the longer explanation behind its `?` button.
struct Heading<'a> {
    /// The `?` button's id without its `-info`, which the host keeps the open one by.
    id: &'a str,
    title: &'a str,
    note: &'a str,
    info: &'a str,
}

/// A section whose title's line ends in its `?` and in `add`, the button that puts something more in
/// it. The explanation opens over its rows.
fn explained_section(heading: Heading, explain: &Explain, add: AnyElement, cx: &PageCx) -> Section {
    let Heading { id, title, note, info } = heading;
    let key = format!("{id}-info");
    let open = explain.open == Some(key.as_str());
    let end = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(info_button(cx, id, open, (explain.action)(key)))
        .child(add);
    titled(cx, title, note)
        .right(end)
        .children(open.then(|| section_block(cx.p).child(explanation(cx, info))))
}

/// The disk. It is the page's first row and the machine's one disk, so its section has no title.
fn disk_section(disk: &DiskVm, asking: Option<&StorageAsk>, cx: &PageCx) -> Section {
    let grow = disk.grow_shown.then(|| {
        button(cx, "st-grow-disk", "Grow", BtnKind::Secondary, disk.can_grow, StorageAction::AskGrowDisk)
    });
    let words = with_why(&disk.subtitle, disk.why_not.as_deref());
    let section = titled(cx, "", "").child(setting_row(&disk.title, &words, buttons(grow), cx.p));
    match asking {
        Some(StorageAsk::Grow { path: None, smallest, size }) => {
            section.child(ask::grow(None, *smallest, size, cx))
        }
        _ => section,
    }
}

fn disc_section(disc: &DiscVm, cx: &PageCx) -> Section {
    let choose = disc.choose_shown.then(|| {
        button(cx, "st-choose-iso", "Choose", BtnKind::Secondary, disc.can_choose, StorageAction::ChooseIso)
    });
    let eject =
        button(cx, "st-eject", &disc.eject_label, BtnKind::Secondary, disc.can_eject, StorageAction::Eject);
    let words = with_why(&disc.subtitle, disc.why_not.as_deref());
    let end = buttons(choose.into_iter().chain([eject]));
    titled(cx, "Disc", "").child(setting_row(&disc.title, &words, end, cx.p))
}

fn copies_section(copies: &CopiesVm, asking: Option<&StorageAsk>, explain: &Explain, cx: &PageCx) -> Section {
    let secondary =
        |id, label, action| button(cx, id, label, BtnKind::Secondary, copies.can, action).into_any_element();
    let mut section = titled(cx, "Copies", copies.why_not.as_deref().unwrap_or_default()).child(setting_row(
        "Duplicate",
        "A copy with a disk of its own",
        secondary("st-duplicate", "Duplicate…", StorageAction::Duplicate),
        cx.p,
    ));
    if let Some(StorageAsk::Duplicate { name, cost, throwaway, throwaway_locked, delete }) = asking {
        section =
            section.child(ask::duplicate(name, cost.as_deref(), *throwaway, *throwaway_locked, *delete, cx));
    }
    let throwaway = toggle_switch(
        "st-throwaway",
        copies.throwaway,
        copies.can,
        cx.p,
        cx.on(act(StorageAction::ToggleThrowaway)),
    );
    section = section.child(explained_row(
        ["st-throwaway-row", "Throwaway", "Starts clean every time", THROWAWAY_TEXT],
        throwaway.into_any_element(),
        explain,
        cx,
    ));
    if let Some(behind) = &copies.clean_state_behind {
        section = section.child(explained_row(
            ["st-clean", "Clean State", behind, REFRESH_TEXT],
            secondary("st-refresh-clean", "Refresh Clean State", StorageAction::RefreshCleanState),
            explain,
            cx,
        ));
    }
    section.child(explained_row(
        ["st-export-row", "Export", "One file, with its password inside", EXPORT_TEXT],
        secondary("st-export", "Export…", StorageAction::Export),
        explain,
        cx,
    ))
}

/// A row with its control and a longer explanation: its id, title, subtitle and explanation.
fn explained_row(
    [id, title, subtitle, info]: [&str; 4],
    end: AnyElement,
    explain: &Explain,
    cx: &PageCx,
) -> Div {
    row(cx, RowText { id, title, subtitle, info }, explain, Some(end), None)
}

const THROWAWAY_TEXT: &str = "Starts clean every time, and what it writes to its disk is gone when it shuts \
                              down. Its shared folder and host drives keep what is written to them.";
const EXPORT_TEXT: &str = "One file with its disk and settings, for Guesthouse on another computer. It holds \
                           the guest's password and agent token, so keep it as safe as the machine.";
const REFRESH_TEXT: &str = "Starts it once with its changes kept, so NVIDIA's driver in it is brought up to this \
                            PC's, shuts it down, and makes that its clean state. If that fails, the old one stays.";
