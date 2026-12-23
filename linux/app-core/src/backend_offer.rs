//! What the app's page says of what runs a machine: whether it can go to the other backend now and what is in
//! the way, what a switch takes, and what is kept from before the last one. [`crate::backend_switch::switch`]
//! asks all of it again before it changes anything, so nothing here has to hold until then.

use crate::actions::{leave_virtio, virtio_disk_is_leaving};
use crate::backend_switch::{
    check_all_room, check_no_raw_snapshots, check_no_snapshots, check_off, check_to_native,
    first_start_is_due, rewrites, wanted,
};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::host::GIB;
use crate::machine::{Kind, Machine};
use crate::old_disk::{going_to, old_disk};
use crate::vmm_backend::{VmmBackend, find_native_vmm_binaries};

const FIRST_START_DUE: &str = "Windows' disk was moved to another controller, and it has not started from \
                               there yet. Start the machine once, shut it down, and switch it then.";
const THROWAWAY_ON_VIRTIO: &str = "Windows starts from a virtio disk here, which the other backend's is \
                                   another device to, and a throwaway's disk stays where it is. Turn Throwaway \
                                   off first.";

/// How a machine that is off stands to a switch to the backend it isn't on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Ready,
    /// Windows starts from a virtio disk, which the other backend's is another device to. [`leave_virtio_disk`]
    /// has the next start move it to NVMe, which both have.
    OnVirtio,
    /// The next start moves it.
    LeavingVirtio,
    Refused(String),
}

/// What is kept from before the last switch.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    /// What going back puts the machine on.
    pub backend: VmmBackend,
    pub disk: String,
    /// Every file that is kept, with what it takes in GiB.
    pub files: Vec<(String, f64)>,
    /// The extra disks the machine is without after going back.
    pub left: Vec<String>,
    /// The disk the machine has and the one it keeps, as forgetting wants them.
    pub asked: [String; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub standing: Standing,
    pub kept: Option<Kept>,
}

/// The backend the machine isn't on.
pub fn other(machine: &Machine) -> VmmBackend {
    if machine.vmm_backend == VmmBackend::Native { VmmBackend::Qemu } else { VmmBackend::Native }
}

/// None for a machine that only QEMU runs, and in a build without the native backend. One that is on it
/// already is always shown, so that it can go back.
pub fn offer(context: &Context, machine: &Machine) -> Option<Offer> {
    let is_native = machine.vmm_backend == VmmBackend::Native;
    let has_program = find_native_vmm_binaries(&context.paths).is_some();
    if !is_native && (machine.macos() || machine.android() || !has_program) {
        return None;
    }
    let standing = stands(context, machine).unwrap_or_else(|refused| Standing::Refused(refused.0));
    Some(Offer { standing, kept: kept(context, machine) })
}

/// Only what is looked at without a lock on a disk, as a start could find that one in its way.
fn stands(context: &Context, machine: &Machine) -> Result<Standing> {
    check_off(context, machine)?;
    let to = other(machine);
    if to == VmmBackend::Native {
        check_to_native(context, machine)?;
    }
    if first_start_is_due(context, machine) {
        return Err(Failure::new(FIRST_START_DUE));
    }
    if machine.kind == Kind::Windows && machine.virtio_disk {
        return match (machine.throwaway, virtio_disk_is_leaving(context, machine)) {
            (true, _) => Err(Failure::new(THROWAWAY_ON_VIRTIO)),
            (false, true) => Ok(Standing::LeavingVirtio),
            (false, false) => Ok(Standing::OnVirtio),
        };
    }
    check_no_snapshots(context, machine)?;
    if to == VmmBackend::Native {
        check_no_raw_snapshots(context, machine)?;
    }
    Ok(Standing::Ready)
}

fn kept(context: &Context, machine: &Machine) -> Option<Kept> {
    let old = old_disk(context, machine)?;
    // One that was cut short goes on to where it was going.
    let to = going_to(context, machine).unwrap_or_else(|| old.kept.clone());
    Some(Kept {
        backend: to.backend,
        files: old.files(context, machine),
        left: old.left_by_going_back(machine).into_iter().map(str::to_owned).collect(),
        asked: [machine.disk.clone(), old.kept.disk],
        disk: to.disk,
    })
}

/// What a switch to the backend the machine isn't on takes, for the question before it, or why there can't be
/// one now. It reads through the disks, which holds them for that long.
pub fn plan(context: &Context, machine: &Machine) -> Result<String> {
    match stands(context, machine)? {
        Standing::Ready => {}
        Standing::Refused(why) => return Err(Failure(why)),
        Standing::OnVirtio | Standing::LeavingVirtio => {
            return Err(Failure::new("Windows' disk has to leave virtio first."));
        }
    }
    let to = other(machine);
    let without = if to == VmmBackend::Native { check_to_native(context, machine)? } else { None };
    let bytes = check_all_room(&rewrites(machine, &wanted(machine, to)?)?)?;
    let mut words = format!(
        "Its disk is written again for the other backend, which takes up to {:.1} GiB and can take some \
         minutes. The one it has now stays, and the machine can go back to it.",
        bytes as f64 / GIB as f64
    );
    if machine.kind == Kind::Windows {
        words.push_str(
            " Windows sees a new network card there, so an address set by hand has to be set again.",
        );
    }
    if let Some(without) = without {
        words = format!("{words} {without}");
    }
    if to == VmmBackend::Native {
        words.push_str(" While it is on the native backend, an older Guesthouse can't open this machine.");
    }
    Ok(words)
}

/// Has the next start move Windows' disk from virtio to NVMe, for a switch after it.
pub fn leave_virtio_disk(context: &Context, machine: &Machine) -> Result<()> {
    check_off(context, machine)?;
    if machine.throwaway {
        return Err(Failure::new(THROWAWAY_ON_VIRTIO));
    }
    leave_virtio(context, machine)
}

#[cfg(test)]
#[path = "backend_offer_tests.rs"]
mod tests;
