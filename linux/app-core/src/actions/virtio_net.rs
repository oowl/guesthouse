//! Moves a Windows machine's network card from the e1000e QEMU imitates to a virtio card, which is many
//! times faster: the e1000e holds a download to a few hundred Mbit/s on a line that has more. Windows has
//! no driver for a virtio card, so a start first puts virtio-win's (NetKVM) into Windows' driver store
//! through the agent, and then goes on in a new VM with the virtio card in the e1000e's place, with the
//! same MAC address. The private link stays on its own e1000e, so the agent never waits for this driver.
//!
//! The first start on the virtio card is a trial: the guest is asked for the card's address. A card that
//! gets none sends the machine back to the e1000e for good, and the start goes on in a new VM there, so
//! the move can't leave a machine without its network. As for the NVMe move, two files in the machine's
//! folder keep this if the app stops halfway: one while the trial is due, and one that says why a
//! machine stays on the e1000e.
//!
//! The move is QEMU's alone. `guesthouse-vmm` has the virtio card and no e1000e: it starts no Windows that
//! hasn't moved (see [`card_problem`](crate::native_vmm::card_problem)), and has no card a machine could go
//! back to. So a start there moves no machine, and a trial that is due waits for the next start on QEMU.

use super::Task;
use super::virtio_disk::DRIVER_LICENCE;
use crate::agent::guest_script;
use crate::context::Context;
use crate::failure::Result;
use crate::log::write_log;
use crate::machine::{Kind, Machine};
use crate::text::base64_encode;
use crate::vmm_backend::VmmBackend;
use std::fs;
use std::path::{Path, PathBuf};

const SCRIPT: &str = "virtio-net.ps1";
/// The driver's files as the program folder keeps them, with virtio-win's licence.
const DRIVER_FILES: [&str; 5] = ["netkvm.inf", "netkvm.sys", "netkvm.cat", "netkvmp.exe", DRIVER_LICENCE];
/// What the script says once the driver is in Windows' driver store.
const STAGED: &str = "staged";
/// What it says of a Windows that doesn't have it, when it was sent none.
const NEEDED: &str = "needs the network driver";
/// What it says of a virtio card with an address, before the address.
const UP: &str = "virtio up ";
const LOOK_SECONDS: u64 = 30;
const STAGE_SECONDS: u64 = 120;
/// The script gives DHCP half a minute.
const CHECK_SECONDS: u64 = 60;
/// The machine is on the virtio card and hasn't started there yet.
const TRIAL_FILE: &str = "virtio-net-trial";
/// The machine stays on the e1000e, and this says why.
const REFUSED_FILE: &str = "virtio-net-refused";
pub(super) const MOVING: &str = "Moving the network card to virtio";
pub(super) const BACK_ON_E1000E: &str =
    "Windows got no network on the virtio card, so this machine is back on its Intel card.";

fn trial_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(TRIAL_FILE)
}

fn refused_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(REFUSED_FILE)
}

/// The two files that say where the card stands in a move, for a snapshot to keep.
pub(crate) fn state_files(context: &Context, machine: &Machine) -> [PathBuf; 2] {
    [trial_file(context, machine), refused_file(context, machine)]
}

/// Whether this machine is one to move: a Windows guest still on the e1000e, and not one that went back.
fn due(context: &Context, machine: &Machine) -> bool {
    machine.kind == Kind::Windows
        && !machine.virtio_net
        && !machine.installing
        && !machine.throwaway
        && !VmmBackend::starts_native(machine.vmm_backend)
        && !refused_file(context, machine).exists()
}

/// Whether this start is the machine's first on the virtio card since it moved there.
fn on_trial(context: &Context, machine: &Machine) -> bool {
    machine.kind == Kind::Windows
        && machine.virtio_net
        && !VmmBackend::starts_native(machine.vmm_backend)
        && trial_file(context, machine).is_file()
}

/// Whether `folder` has every one of the driver's files.
fn has_driver(folder: &Path) -> bool {
    DRIVER_FILES.iter().all(|name| folder.join(name).is_file())
}

/// Puts the driver in Windows if this machine is one to move and this program folder has it, and says
/// whether the machine is now on the virtio card. The VM then has to start again, as the card is only
/// chosen when it starts. Anything that goes wrong is logged, the machine keeps its e1000e, and the next
/// start tries again.
pub(super) fn ready_windows(task: &mut Task) -> Result<bool> {
    let folder = task.context.paths.virtio_drivers();
    if !due(task.context, &task.machine) || !has_driver(&folder) {
        return Ok(false);
    }
    let script = match guest_script(task.context, SCRIPT) {
        Ok(script) => script,
        Err(failure) => {
            write_log(task.context, &format!("virtio net: {}", failure.0))?;
            return Ok(false);
        }
    };
    let mut said = task.ask_guest(&script, LOOK_SECONDS);
    if said.trim() == NEEDED {
        let mut files = String::from("$driverFiles = @{\n");
        for name in DRIVER_FILES {
            files += &format!("    '{name}' = '{}'\n", base64_encode(&fs::read(folder.join(name))?));
        }
        said = task.ask_guest(&format!("{files}}}\n{script}"), STAGE_SECONDS);
    }
    if said.trim() != STAGED {
        write_log(task.context, &format!("virtio net: Windows was not readied: {}", said.trim()))?;
        return Ok(false);
    }
    fs::write(trial_file(task.context, &task.machine), "")?;
    task.machine.virtio_net = true;
    task.machine.save_disk_place(task.context)?;
    write_log(
        task.context,
        "virtio net: the driver is in Windows, so the VM starts again with a virtio card",
    )?;
    Ok(true)
}

/// On the first start on the virtio card, asks Windows for the card's address. Says whether the machine
/// went back to the e1000e, which the VM then has to start again with.
pub(super) fn went_back(task: &mut Task) -> Result<bool> {
    if !on_trial(task.context, &task.machine) {
        return Ok(false);
    }
    let script = guest_script(task.context, SCRIPT)?;
    let said = task.ask_guest(&format!("$checkCard = $true\n{script}"), CHECK_SECONDS);
    let said = said.trim();
    if said.starts_with(UP) {
        let _ = fs::remove_file(trial_file(task.context, &task.machine));
        write_log(
            task.context,
            &format!("virtio net: Windows is on the network through the virtio card: {said}"),
        )?;
        return Ok(false);
    }
    let why = if said.is_empty() { "the guest didn't answer" } else { said };
    task.machine.virtio_net = false;
    task.machine.save_disk_place(task.context)?;
    let _ = fs::remove_file(trial_file(task.context, &task.machine));
    fs::write(refused_file(task.context, &task.machine), format!("{why}\n"))?;
    write_log(task.context, &format!("virtio net: back on the e1000e: {why}"))?;
    Ok(true)
}

#[cfg(test)]
#[path = "virtio_net_tests.rs"]
mod tests;
