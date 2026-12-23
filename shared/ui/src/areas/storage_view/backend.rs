//! What runs a machine: QEMU, or Guesthouse's own VMM, which is an experiment and says so. A switch writes the
//! machine's disks again for the other one, so it is asked about first, and the ones from before are kept
//! until the user goes back to them or has the machine forget them.

use super::{ask, button, buttons, explained_row, with_why};
use crate::areas::PageCx;
use crate::areas::rows::{Explain, titled};
use crate::areas::storage::{BackendVm, StorageAction, StorageAsk};
use crate::components::{BtnKind, Section, setting_row, toggle_switch};
use crate::model::UiAction;
use gpui::{IntoElement, ParentElement};

pub(super) fn section(
    vm: &BackendVm,
    asking: Option<&StorageAsk>,
    explain: &Explain,
    cx: &PageCx,
) -> Section {
    let ask = UiAction::Storage(StorageAction::AskSwitchBackend);
    let switch = toggle_switch("st-backend", vm.native, vm.can_change, cx.p, cx.on(ask));
    let words = with_why(&vm.subtitle, vm.why_not.as_deref());
    let mut section = titled(cx, "Backend", "").child(explained_row(
        ["st-backend-row", "Native Backend (Experimental)", &words, NATIVE_TEXT],
        switch.into_any_element(),
        explain,
        cx,
    ));
    if let Some(StorageAsk::SwitchBackend { native, cost }) = asking {
        section = section.child(ask::switch_backend(*native, cost.as_deref(), cx));
    }
    let secondary = |id, label, enabled, action| button(cx, id, label, BtnKind::Secondary, enabled, action);
    if vm.can_leave_virtio {
        let leave = secondary("st-leave-virtio", "Move to NVMe", true, StorageAction::LeaveVirtio);
        section = section.child(setting_row("Windows' Disk", LEAVE_TEXT, leave, cx.p));
    }
    if let Some(kept) = &vm.kept {
        let end = buttons([
            secondary("st-old-disk-back", "Go Back", kept.can_change, StorageAction::AskPutOldDiskBack),
            secondary("st-old-disk-forget", "Forget", kept.can_change, StorageAction::AskForgetOldDisk),
        ]);
        section = section.child(setting_row("From Before the Switch", &kept.subtitle, end, cx.p));
    }
    match asking {
        Some(StorageAsk::PutOldDiskBack { body, .. }) => {
            section.child(ask::yes_no("Go Back to the Old Disk?", body, "Go Back", cx))
        }
        Some(StorageAsk::ForgetOldDisk { body, .. }) => {
            section.child(ask::yes_no("Forget the Old Disk?", body, "Forget", cx))
        }
        _ => section,
    }
}

const NATIVE_TEXT: &str = "Guesthouse's own VMM runs the machine in place of QEMU. It is new and has run on few \
                           PCs, so keep a copy of what matters in this machine. There, a machine on an NVIDIA \
                           card can't be paused, and none starts from a drive of this PC. The disk from before \
                           stays, so the machine can go back.";
const LEAVE_TEXT: &str = "The next start moves it from virtio to NVMe, which both backends have. Start the \
                          machine once after this, shut it down, and switch it then.";
