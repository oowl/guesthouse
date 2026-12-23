//! Moves a Windows machine's disk from NVMe to virtio, which is faster still. Windows only boots from a
//! disk whose driver is set to load at boot, and only putting the driver on a device sets that, so the
//! move takes three boots in one start, once per machine:
//!
//! 1. virtio-win's disk driver (viostor) goes into Windows' driver store through the agent;
//! 2. Windows starts again with a small empty scratch disk on virtio, puts the driver on it, and the
//!    guest's script clears the key Windows keeps a boot driver of an absent controller from loading by;
//! 3. Windows starts again with its own disk on virtio.
//!
//! The start on virtio is a trial, as for the NVMe move: if Windows doesn't come up, the machine goes
//! back to NVMe for good and the start goes on there, so the move can't leave a machine that won't
//! start. Only a machine already on NVMe moves, so a machine on SATA goes to NVMe first.
//!
//! Windows sets the driver up for the device it has met. QEMU's virtio disk and the native backend's have
//! different PCI IDs, so a Windows that starts from one doesn't start from the other. A machine that is to
//! change its backend goes back to NVMe first, on the backend it is on: see [`leave_virtio`].

use super::Task;
pub(super) const DRIVER_LICENCE: &str = "virtio-win_license.txt";
use crate::agent::guest_script;
use crate::context::Context;
use crate::failure::Result;
use crate::log::write_log;
use crate::machine::{Kind, Machine};
use crate::text::base64_encode;
use crate::vmm_backend::VmmBackend;
use std::fs;
use std::path::{Path, PathBuf};

const SCRIPT: &str = "virtio-disk.ps1";
/// The driver's files as the program folder keeps them, with virtio-win's licence.
const DRIVER_FILES: [&str; 4] = ["viostor.inf", "viostor.sys", "viostor.cat", DRIVER_LICENCE];
/// What the script says of a Windows with the driver in its store and on no device yet.
const STAGED: &str = "staged";
/// What it says once the driver loads at boot and nothing holds it back.
const READY: &str = "ready";
/// What it says of a Windows that doesn't have the driver, when it was sent none.
const NEEDED: &str = "needs the disk driver";
const LOOK_SECONDS: u64 = 30;
const STAGE_SECONDS: u64 = 120;
/// The script gives Windows a minute to put the driver on the scratch disk.
const READY_SECONDS: u64 = 90;
/// The scratch disk: empty, and only big enough for Windows to see a disk.
const SCRATCH_FILE: &str = "virtio-scratch.img";
const SCRATCH_BYTES: u64 = 1 << 20;
/// The machine is on virtio and hasn't started there yet.
const TRIAL_FILE: &str = "virtio-disk-trial";
/// The next start moves the disk back to NVMe, as the user asked.
const LEAVING_FILE: &str = "virtio-disk-leaving";
/// What the file that keeps a disk on NVMe begins with where the user asked for that, before the backend
/// whose virtio disk Windows knows.
const KEPT_OFF: &str = "The machine's disk is kept off virtio. Windows knows the virtio disk of ";
/// The machine stays on NVMe, and this says why.
const REFUSED_FILE: &str = "virtio-disk-refused";
/// What the trial file holds when the disk is on virtio for a Windows that may be from before the
/// move, as going back to a snapshot can leave it: see [`try_after_going_back`].
const UNSURE: &str = "unsure";
pub(super) const MOVING: &str = "Moving the disk to virtio";
pub(super) const BACK_ON_NVME: &str =
    "Windows did not start from the virtio disk, so this machine is back on NVMe.";

fn trial_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(TRIAL_FILE)
}

fn refused_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(REFUSED_FILE)
}

fn scratch_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(SCRATCH_FILE)
}

/// The two files that say where the disk stands in a move, for a snapshot to keep.
pub(crate) fn state_files(context: &Context, machine: &Machine) -> [PathBuf; 2] {
    [trial_file(context, machine), refused_file(context, machine)]
}

/// The scratch disk a start gives Windows, while the move waits for Windows to put the driver on it.
pub(crate) fn scratch_disk(context: &Context, machine: &Machine) -> Option<String> {
    let file = scratch_file(context, machine);
    (machine.kind == Kind::Windows && file.is_file()).then(|| file.display().to_string())
}

/// Whether this machine is one to move: a Windows guest on NVMe whose own first start there is behind
/// it, and not one that went back. A machine on a drive of this PC never is.
fn due(context: &Context, machine: &Machine) -> bool {
    machine.kind == Kind::Windows
        && machine.nvme
        && !machine.virtio_disk
        && !machine.installing
        && !machine.throwaway
        && !super::nvme_move::on_trial(context, machine)
        && !refused_file(context, machine).exists()
}

fn leaving_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(LEAVING_FILE)
}

fn kept_off(backend: VmmBackend) -> String {
    let native = backend == VmmBackend::Native;
    format!("{KEPT_OFF}{}\n", if native { VmmBackend::Native } else { VmmBackend::Qemu }.as_str())
}

/// Whether the next start is to move the machine's disk back to NVMe.
pub(crate) fn is_leaving(context: &Context, machine: &Machine) -> bool {
    machine.kind == Kind::Windows
        && machine.virtio_disk
        && !machine.installing
        && !machine.throwaway
        && !on_trial(context, machine)
        && leaving_file(context, machine).exists()
}

/// Has the machine's next start move its disk from virtio back to NVMe, which either backend starts it
/// from, and no start move it to virtio again. Windows is readied for that as for the move from SATA: see
/// [`super::nvme_move`].
pub(crate) fn leave_virtio(context: &Context, machine: &Machine) -> Result<()> {
    if machine.virtio_disk {
        return Ok(fs::write(leaving_file(context, machine), "")?);
    }
    let refused = refused_file(context, machine);
    if !refused.exists() {
        fs::write(refused, kept_off(machine.vmm_backend))?;
    }
    Ok(())
}

/// Lets the starts move the disk to virtio again. One Windows didn't start from there stays on NVMe.
pub(crate) fn allow_virtio(context: &Context, machine: &Machine) -> Result<()> {
    let _ = fs::remove_file(leaving_file(context, machine));
    let refused = refused_file(context, machine);
    if fs::read_to_string(&refused).is_ok_and(|why| why.starts_with(KEPT_OFF)) {
        fs::remove_file(refused)?;
    }
    Ok(())
}

/// Windows is ready for NVMe, and no start moves the disk to virtio again.
pub(super) fn keep_off_virtio(context: &Context, machine: &Machine) -> Result<()> {
    Ok(fs::write(refused_file(context, machine), kept_off(machine.vmm_backend))?)
}

/// The machine's settings have the disk on NVMe, so what the user asked for is done.
pub(super) fn has_left(context: &Context, machine: &Machine) {
    let _ = fs::remove_file(leaving_file(context, machine));
}

/// The machine goes to `backend`. A Windows kept on NVMe that knows that one's virtio disk can use it there.
pub(crate) fn backend_changes(context: &Context, machine: &Machine, backend: VmmBackend) -> Result<()> {
    let refused = refused_file(context, machine);
    if fs::read_to_string(&refused).is_ok_and(|why| why == kept_off(backend)) {
        fs::remove_file(refused)?;
    }
    Ok(())
}

/// Whether this start is the machine's first on virtio since it moved there.
pub(super) fn on_trial(context: &Context, machine: &Machine) -> bool {
    machine.virtio_disk && trial_file(context, machine).is_file()
}

/// Puts the disk's next start on virtio on trial, for a Windows that may be from before the move. If it
/// doesn't come up there, the disk goes back to NVMe as any trial's does, but nothing keeps it there:
/// that Windows is one from before the move, and the start moves it again.
pub(crate) fn try_after_going_back(context: &Context, machine: &Machine) -> Result<()> {
    fs::write(trial_file(context, machine), UNSURE)?;
    Ok(())
}

/// What of the move a start will find to do, if anything, for a snapshot to be made first.
pub(crate) fn pending(context: &Context, machine: &Machine) -> Option<&'static str> {
    if on_trial(context, machine) {
        return Some("trial");
    }
    let ready = has_driver(&context.paths.virtio_drivers()) && guest_script(context, SCRIPT).is_ok();
    (due(context, machine) && ready).then_some("move")
}

fn has_driver(folder: &Path) -> bool {
    DRIVER_FILES.iter().all(|name| folder.join(name).is_file())
}

/// Takes the move a step on if this machine is one to move, and says whether the VM has to start again
/// for the next step: with the scratch disk, or with its own disk on virtio. A start calls this again
/// after the VM with the scratch disk is up. Anything that goes wrong is logged, the machine stays on
/// NVMe, and the next start tries again.
pub(super) fn ready_windows(task: &mut Task) -> Result<bool> {
    let folder = task.context.paths.virtio_drivers();
    if !due(task.context, &task.machine) || !has_driver(&folder) {
        return Ok(false);
    }
    let script = match guest_script(task.context, SCRIPT) {
        Ok(script) => script,
        Err(failure) => {
            write_log(task.context, &format!("virtio disk: {}", failure.0))?;
            return Ok(false);
        }
    };
    let scratch = scratch_file(task.context, &task.machine);
    let had_scratch = scratch.is_file();
    let _ = fs::remove_file(&scratch);
    let mut said = if had_scratch { READY.to_owned() } else { task.ask_guest(&script, LOOK_SECONDS) };
    if said.trim() == NEEDED {
        let mut files = String::from("$driverFiles = @{\n");
        for name in DRIVER_FILES {
            files += &format!("    '{name}' = '{}'\n", base64_encode(&fs::read(folder.join(name))?));
        }
        said = task.ask_guest(&format!("{files}}}\n{script}"), STAGE_SECONDS);
    }
    match said.trim() {
        STAGED => {
            let file = fs::File::create(&scratch)?;
            file.set_len(SCRATCH_BYTES)?;
            write_log(
                task.context,
                "virtio disk: the driver is in Windows, so the VM starts again with a scratch disk for it",
            )?;
            Ok(true)
        }
        READY => {
            let said = task.ask_guest(&format!("$readyBoot = $true\n{script}"), READY_SECONDS);
            if said.trim() != READY {
                write_log(task.context, &format!("virtio disk: Windows was not readied: {}", said.trim()))?;
                return Ok(false);
            }
            fs::write(trial_file(task.context, &task.machine), "")?;
            task.machine.virtio_disk = true;
            task.machine.save_disk_place(task.context)?;
            write_log(
                task.context,
                "virtio disk: the driver loads at boot, so the VM starts again with the disk on virtio",
            )?;
            Ok(true)
        }
        other => {
            write_log(task.context, &format!("virtio disk: Windows was not readied: {other}"))?;
            Ok(false)
        }
    }
}

/// Windows has come up on virtio, so the machine stays there.
pub(super) fn passed(task: &Task) {
    if on_trial(task.context, &task.machine) {
        let _ = fs::remove_file(trial_file(task.context, &task.machine));
        let _ = write_log(task.context, "virtio disk: Windows started from the virtio disk");
    }
}

/// Windows didn't come up on its first start on virtio, for `why`. The machine goes back to NVMe and
/// stays there, unless the trial was of a Windows that may be from before the move.
pub(super) fn give_up(task: &mut Task, why: &str) -> Result<()> {
    let trial = trial_file(task.context, &task.machine);
    let unsure = fs::read_to_string(&trial).is_ok_and(|held| held == UNSURE);
    task.machine.virtio_disk = false;
    task.machine.save_disk_place(task.context)?;
    let _ = fs::remove_file(trial);
    if !unsure {
        fs::write(refused_file(task.context, &task.machine), format!("{why}\n"))?;
    }
    write_log(
        task.context,
        &format!("virtio disk: back on NVMe, as Windows did not start from virtio: {why}"),
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "virtio_disk_tests.rs"]
mod tests;
