//! What a machine starts from, under its disk: the image, or a whole drive of this PC in its place.

use super::{ask, button, buttons, with_why};
use crate::areas::PageCx;
use crate::areas::storage::{StartsFromVm, StorageAction, StorageAsk};
use crate::components::{BtnKind, Section, setting_row};
use gpui::ParentElement;

/// Adds the row, and the open question about it, to the disk's section.
pub(super) fn rows(
    section: Section,
    from: &StartsFromVm,
    asking: Option<&StorageAsk>,
    cx: &PageCx,
) -> Section {
    let access = from.needs_access.as_ref().map(|id| {
        let action = StorageAction::GiveStartDriveAccess(id.clone());
        button(cx, "st-start-access", "Give Access", BtnKind::Secondary, true, action)
    });
    let choose = button(
        cx,
        "st-start-drive",
        "Choose Drive",
        BtnKind::Secondary,
        from.can_change,
        StorageAction::ChooseStartDrive,
    );
    let image = from.on_drive.then(|| {
        let action = StorageAction::UseDiskImage;
        button(cx, "st-start-image", "Use Disk Image", BtnKind::Secondary, from.can_change, action)
    });
    let words = with_why(&from.subtitle, from.why_not.as_deref());
    let end = buttons(access.into_iter().chain([choose]).chain(image));
    let section = section.child(setting_row("Starts From", &words, end, cx.p));
    match asking {
        Some(StorageAsk::StartDrive { offered }) => section.child(ask::start_drive(offered.as_deref(), cx)),
        Some(StorageAsk::StartDriveStep { title, body, copy }) => {
            section.child(ask::step(title, body, copy, cx))
        }
        _ => section,
    }
}
