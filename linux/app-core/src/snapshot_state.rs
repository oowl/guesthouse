//! What a snapshot keeps beside the disk: the machine's own notes about its guest. Which vendor ID the
//! VM shows, what the display driver is doing and where the disk sits all describe what is inside
//! Windows (and whether an Intel guest's render device was switched off in it), so after going back to a disk from before a change they must say what that disk holds. A
//! machine left showing a vendor ID whose driver package the old disk never had starts with no GPU.
//! A throwaway's disk is its clean state, so its clean notes are the ones kept and put back.

use crate::actions::{
    nvme_state_files, try_virtio_disk_after_going_back, virtio_disk_state_files, virtio_net_state_files,
};
use crate::context::Context;
use crate::display;
use crate::failure::Result;
use crate::gpu_identity;
use crate::intel_desktop;
use crate::machine::Machine;
use crate::recipe;
use crate::throwaway;
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// The notes as they describe the disk. A throwaway's are the clean ones, as its disk is the clean
/// state and the notes beside its settings are what its last run left.
fn files(context: &Context, machine: &Machine) -> Vec<PathBuf> {
    let [trial, refused] = nvme_state_files(context, machine);
    let [card_trial, card_refused] = virtio_net_state_files(context, machine);
    let [virtio_trial, virtio_refused] = virtio_disk_state_files(context, machine);
    let notes = [
        gpu_identity::state_file(context, machine),
        display::state_file(context, machine),
        trial,
        refused,
        card_trial,
        card_refused,
        virtio_trial,
        virtio_refused,
        intel_desktop::device_off_file(context, machine),
        machine.folder(context).join(recipe::OUTCOME_FILE),
        machine.folder(context).join(crate::lean::RESULT_FILE),
        machine.folder(context).join(crate::scan_exclusions::EXCLUSIONS_FILE),
        crate::guest_driver_store::record_file(context, machine),
    ];
    let clean = throwaway::clean_folder(context, machine);
    if !(machine.throwaway && clean.is_dir()) {
        return notes.into();
    }
    notes.iter().map(|note| clean.join(name_of(note))).collect()
}

fn name_of(path: &Path) -> &OsStr {
    path.file_name().unwrap_or_default()
}

/// The names of the notes that exist.
pub(crate) fn names(context: &Context, machine: &Machine) -> Vec<String> {
    let there = files(context, machine).into_iter().filter(|file| file.is_file());
    there.map(|file| name_of(&file).to_string_lossy().into_owned()).collect()
}

/// Copies the notes that exist into `folder`. A note that is not there is left out, and going back
/// then removes it.
pub fn keep(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    fs::create_dir_all(folder)?;
    for file in files(context, machine).iter().filter(|file| file.is_file()) {
        fs::copy(file, folder.join(name_of(file)))?;
    }
    Ok(())
}

/// Puts the notes back as `folder` has them. A snapshot from before they were kept has no folder, and
/// the notes stay as they are, but for the version of NVIDIA's driver in the guest: that one goes, so
/// the next start asks the guest instead of believing it of an older disk.
pub fn restore(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    if !folder.is_dir() {
        let _ = fs::remove_file(crate::guest_driver_store::record_file(context, machine));
        return Ok(());
    }
    for file in files(context, machine) {
        let kept = folder.join(name_of(&file));
        if kept.is_file() {
            fs::copy(kept, &file)?;
        } else if file.is_file() {
            fs::remove_file(&file)?;
        }
    }
    Ok(())
}

/// Puts the disk and a Windows machine's network card back where they were when the snapshot was
/// taken, as the note beside it says: Windows boots only from the controller its disk was readied for
/// and has drivers only for the cards it has met. A disk from before the move to NVMe has Windows' key
/// that keeps its driver from loading, one from before the move to virtio has no driver for it, and one
/// from after that move boots only from virtio.
///
/// A note from before the app wrote where the disk and card were says only whether the disk was on
/// NVMe. The card goes back to Intel's, which every Windows has a driver for, and the next start moves
/// it to virtio again if it was there. A disk on virtio now stays there if the note has it on NVMe and
/// the snapshot's notes don't have it kept off virtio, but on trial: a Windows that doesn't come up
/// there is from before the move, and the start goes on with the disk on NVMe and moves it again.
pub fn restore_disk_place(context: &Context, machine: &mut Machine, saved: PathBuf) -> Result<()> {
    let text = fs::read_to_string(saved).unwrap_or_default();
    let Ok(saved) = serde_json::from_str::<Value>(&text) else { return Ok(()) };
    let was = (machine.nvme, machine.virtio_disk, machine.virtio_net);
    if let Some(nvme) = saved["nvme"].as_bool() {
        machine.nvme = nvme;
    }
    match saved["virtio_disk"].as_bool() {
        Some(virtio_disk) => machine.virtio_disk = virtio_disk,
        None => {
            // The snapshot's own notes are back in place by now.
            let [trial, refused] = virtio_disk_state_files(context, machine);
            machine.virtio_disk &= saved["nvme"] == true && !refused.exists();
            if machine.virtio_disk && !trial.exists() {
                try_virtio_disk_after_going_back(context, machine)?;
            }
        }
    }
    if machine.kind == crate::machine::Kind::Windows {
        machine.virtio_net = saved["virtio_net"].as_bool().unwrap_or(false);
    }
    let now = (machine.nvme, machine.virtio_disk, machine.virtio_net);
    if now == was { Ok(()) } else { machine.save_disk_place(context) }
}

#[cfg(test)]
#[path = "snapshot_state_tests.rs"]
mod tests;
