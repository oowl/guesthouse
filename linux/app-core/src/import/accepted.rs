//! Which files of an export become files of the new machine, and what each must be. This is every
//! file the app reads from a machine's folder, with what an import does with it. A name not here is
//! never written.
//!
//! Carried as they are, as only the guest or a program for this guest reads them:
//! - `disk.qcow2`, and the OpenCore image the settings name: qcow2s that stand alone, checked
//!   from their headers and by qemu-img.
//! - `disk.raw.packed` and `snapshots/TAG.raw.packed`, for a machine of the native backend: raw disks
//!   without their holes, written out again as `disk.raw` and `snapshots/TAG.raw`, and never read as
//!   anything else.
//! - `vars.fd`, `OVMF_CODE.fd` beside the OpenCore image, `snapshots/TAG.fd`: firmware, read by the
//!   guest's firmware in QEMU.
//! - `tpm/FILE` and `snapshots/TAG.tpm/FILE`: the TPM's state, read by swtpm. That runs outside the
//!   jail, as it does for every machine.
//! - `ssh/id` and `ssh/id.pub`: the key this PC's ssh logs in to an Ubuntu guest with.
//!
//! Carried once checked, and left out with a note if they fail:
//! - `guest.token`, `guest.token.next`: an agent token, as the app makes them.
//! - `windows-password`, `seed/desk-password`: one line, as an account's password must be.
//!
//! Made again here from what they hold:
//! - `display.json`, `gpu-identity.json`: read as the app's own notes and written out again.
//! - `snapshots/TAG.json`: a snapshot's name, when one of a raw disk was taken, and whether its disk was on NVMe or virtio and its card
//!   on virtio, written out again. Going back puts the disk and card where that disk's Windows boots
//!   and has a network.
//! - `snapshots/TAG.state/`: the same notes and marks as above, as the snapshot kept them, so going
//!   back says what that disk holds.
//! - `nvme-trial`, `nvme-refused`, `virtio-disk-trial`, `virtio-disk-refused`, `virtio-net-trial`,
//!   `virtio-net-refused`, `intel-device-off`: marks, made again empty. A refused mark says what the
//!   guest could not do, and a trial mark that a first start on the new place has not finished, so
//!   the next start here makes it a trial again.
//! - `machine.json`: from the settings, as [`super::machine_from`] takes them.
//! - `lean.json`: whether the machine is lean Windows, which only ever takes out apps on the app's
//!   own list. `lean-result.json`: which of those it took out, with every name not on the list
//!   dropped, and nothing the other PC's guest said. See [`crate::lean::remake_imported`].
//! - `throwaway-clean/`: from the notes above, if the settings make it a throwaway.
//!
//! Never carried:
//! - `remote-access.json`: Remote Desktop and SSH are opt-ins that reach this PC, and SSH sends
//!   your own keys into the guest. They are chosen here.
//! - `app-windows.json`: app windows opens a way into the guest and parks its windows, so it is chosen
//!   here.
//! - `remote-view.json`: viewing from other devices opens a port on this PC's network, which another
//!   machine here may have. It is turned on here, and given a port then.
//! - `plugins.json`: the plugins the machine agreed to, which are programs of this PC's own shelf, each
//!   agreed to by its folder's SHA-256 here. Each is added here.
//! - `scan-exclusions.json` and `scan-exclusions-look`: which folders Defender leaves out is set in
//!   the guest, whatever a file says. A Windows import is marked for its first start here to ask the
//!   guest, and its settings and `show` say what the guest answered.
//! - `amd-fallback`, `intel-software-desktop`: what the other PC's card did, learnt again here.
//! - `thumbnail.png`: a picture this PC's image loader would read. The next run makes one.
//! - `system-drive/`: what belongs to the Windows on a drive of the other PC, its agent's token with it.
//! - `gpu-cache/`: shaders compiled by the other PC's driver, which this PC's would load.
//! - `throwaway/` and `delete-when-stopped`: a run's own, and a choice made here.
//! - `guest.token.next.again`, `guest.token.lock` and `guest.token.refused`: the other PC's own
//!   bookkeeping of a token change. The import plans a change of its own.
//! - `recipe.json` and `recipe-result.json`: a recipe holds a script that Run Again would run in the
//!   guest as its administrator, which nobody here has read. What it installed is on the disk.
//! - `auto-snapshot.json`: which snapshot to offer after a failed start, and which changes a start
//!   has met, which this PC's starts find again. A snapshot that was automatic is kept as one of
//!   yours, so nothing deletes it by itself.
//! - Whatever an install, a report or a log left: `answer.iso`, `boot/`, the rest of `seed/`,
//!   `test-report/`, and the like.

use crate::disk_image::format::RAW_DISK_FILE;
use crate::disk_image::packed::PACKED_SUFFIX;
use crate::display::DisplayState;
use crate::failure::{Failure, Result};
use crate::firmware::MOST_SETTINGS_BYTES;
use crate::gpu_identity::IdentityState;
use crate::machine::Machine;
use crate::settings::write_json;
use crate::snapshots::raw::{DISK_SUFFIX, TAKEN};
use crate::vmm_backend::VmmBackend;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

/// More than any of the small files above holds.
pub(super) const MOST_SMALL_BYTES: u64 = 64 << 10;
const TOKEN_HEX_DIGITS: usize = 32;
const TOKENS: [&str; 2] = ["guest.token", "guest.token.next"];
const PASSWORDS: [&str; 2] = ["windows-password", "seed/desk-password"];
const MARKS: [&str; 7] = [
    "nvme-trial",
    "nvme-refused",
    "virtio-disk-trial",
    "virtio-disk-refused",
    "virtio-net-trial",
    "virtio-net-refused",
    "intel-device-off",
];
const DISPLAY_NOTE: &str = "display.json";
const LEAN_NOTES: [&str; 2] = [crate::lean::LEAN_FILE, crate::lean::RESULT_FILE];
const IDENTITY_NOTE: &str = "gpu-identity.json";
const SSH_KEYS: [&str; 2] = ["ssh/id", "ssh/id.pub"];
const OPENCORE_FIRMWARE: &str = "OVMF_CODE.fd";
const SNAPSHOT_NAME_LIMIT: usize = crate::snapshots::MAX_SNAPSHOT_NAME;
const SNAPSHOT_NOTES: &str = ".state";

/// What becomes of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Handling {
    /// Written as it is. A large one: a disk, firmware or the TPM.
    AsItIs,
    /// Written as it is, if it is no larger than firmware settings are.
    Settings,
    /// A raw disk without its holes, written as the disk it was, without `.packed` in its name.
    Packed,
    /// Written, and checked or made again once all are in: see [`finish`].
    Small,
}

/// Whether these settings are of a machine with raw disks.
pub(super) fn is_native(carried: &Machine) -> bool {
    carried.vmm_backend == VmmBackend::Native
        && carried.disk == RAW_DISK_FILE
        && !carried.macos()
        && !carried.android()
}

fn in_folder(path: &Path, folder: &str) -> Option<String> {
    let rest = path.strip_prefix(folder).ok()?;
    (rest.components().count() == 1).then(|| rest.to_string_lossy().into_owned())
}

/// Whether `name` can be the machine's OpenCore image or Android data disk: a disk image file, on a
/// machine that boots what it's given.
pub(super) fn is_extra_image(carried: &Machine, name: &str) -> bool {
    carried.kind == crate::machine::Kind::Plain
        && Path::new(name).extension().is_some_and(|extension| extension == "qcow2")
        && name != crate::library::DISK_FILE
}

/// What becomes of the file at `path` in an export whose settings are `carried`, or `None` for one
/// that's never written.
pub(super) fn handling(path: &Path, carried: &Machine) -> Option<Handling> {
    let name = path.to_string_lossy();
    let opencore = Path::new(&carried.opencore);
    let opencore_firmware = opencore.parent().map(|folder| folder.join(OPENCORE_FIRMWARE));
    let native = is_native(carried);
    if native && name.strip_suffix(PACKED_SUFFIX) == Some(RAW_DISK_FILE) {
        return Some(Handling::Packed);
    }
    let extra = |named: &str| !named.is_empty() && is_extra_image(carried, named);
    if (name == crate::library::DISK_FILE && !native)
        || (extra(&carried.opencore) && (path == opencore || Some(path) == opencore_firmware.as_deref()))
        || (extra(&carried.android_data) && path == Path::new(&carried.android_data))
        || in_folder(path, "tpm").is_some()
    {
        return Some(Handling::AsItIs);
    }
    if name == crate::library::FIRMWARE_FILE {
        return Some(Handling::Settings);
    }
    if let Some(file) = in_folder(path, "snapshots") {
        let (tag, kind) = file.split_once('.')?;
        return match kind {
            "raw.packed" if native && super::is_snapshot_tag(tag) => Some(Handling::Packed),
            "fd" if super::is_snapshot_tag(tag) => Some(Handling::Settings),
            "json" if super::is_snapshot_tag(tag) => Some(Handling::Small),
            _ => None,
        };
    }
    if let Some(parent) = path.parent().and_then(|parent| parent.to_str()) {
        let in_snapshot_tpm = parent.strip_prefix("snapshots/").and_then(|tpm| tpm.strip_suffix(".tpm"));
        if in_snapshot_tpm.is_some_and(super::is_snapshot_tag) {
            return Some(Handling::AsItIs);
        }
        let in_snapshot_notes =
            parent.strip_prefix("snapshots/").and_then(|notes| notes.strip_suffix(SNAPSHOT_NOTES));
        let note = path.file_name().and_then(|note| note.to_str()).unwrap_or_default();
        if in_snapshot_notes.is_some_and(super::is_snapshot_tag) && is_guest_note(note) {
            return Some(Handling::Small);
        }
    }
    let small = TOKENS.iter().chain(&PASSWORDS).chain(&MARKS).chain(&SSH_KEYS).any(|known| *known == name)
        || [DISPLAY_NOTE, IDENTITY_NOTE].contains(&name.as_ref())
        || LEAN_NOTES.contains(&name.as_ref());
    small.then_some(Handling::Small)
}

/// The notes about the guest that a snapshot keeps, and the import makes again.
fn is_guest_note(name: &str) -> bool {
    MARKS.contains(&name) || [DISPLAY_NOTE, IDENTITY_NOTE].contains(&name)
}

/// The notes and marks in `folder` made again, or left out.
fn remake_notes(folder: &Path) -> Result<()> {
    for mark in MARKS {
        let path = folder.join(mark);
        if path.exists() {
            fs::write(path, "")?;
        }
    }
    remade::<DisplayState>(folder, DISPLAY_NOTE)?;
    remade::<IdentityState>(folder, IDENTITY_NOTE)
}

fn is_token(text: &str) -> bool {
    let token = text.trim();
    token.len() == TOKEN_HEX_DIGITS && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Leaves out `file` if it's there and `fails`, saying so once in `notes`.
fn keep_if(
    folder: &Path,
    file: &str,
    fails: impl Fn(&str) -> bool,
    note: &str,
    notes: &mut Vec<String>,
) -> Result<()> {
    let path = folder.join(file);
    let Ok(text) = fs::read_to_string(&path) else {
        if path.exists() {
            fs::remove_file(&path)?;
            notes.push(note.to_owned());
        }
        return Ok(());
    };
    if fails(&text) {
        fs::remove_file(&path)?;
        if !notes.iter().any(|said| said == note) {
            notes.push(note.to_owned());
        }
    }
    Ok(())
}

/// A note the app keeps, read as its own type and written out again, or left out.
fn remade<T: serde::de::DeserializeOwned + serde::Serialize + std::any::Any>(
    folder: &Path,
    file: &str,
) -> Result<()> {
    let path = folder.join(file);
    let Ok(text) = fs::read_to_string(&path) else { return Ok(()) };
    match serde_json::from_str::<T>(&text) {
        Ok(note) => write_json(&path, &note),
        Err(_) => Ok(fs::remove_file(&path)?),
    }
}

/// Leaves out the disk of a snapshot whose other files the export doesn't have. No list would show it, so
/// nobody could delete it, and the machine would have a snapshot that keeps it from being switched.
fn drop_half_snapshots(snapshots: &Path, firmware: bool, notes: &mut Vec<String>) -> Result<()> {
    for name in crate::machine::sorted_names(snapshots) {
        let Some(tag) = name.strip_suffix(DISK_SUFFIX) else { continue };
        let has = |suffix: &str| snapshots.join(format!("{tag}{suffix}")).is_file();
        if !has(".json") || (firmware && !has(".fd")) {
            fs::remove_file(snapshots.join(&name))?;
            notes.push("A snapshot in the export was not whole, so it was left out.".to_owned());
        }
    }
    Ok(())
}

/// Checks or makes again each small file, once all are written. `firmware` is whether the machine has
/// settings of its own for it, which each snapshot then has too.
pub(super) fn finish(folder: &Path, firmware: bool, notes: &mut Vec<String>) -> Result<()> {
    const BAD_TOKEN: &str =
        "The agent's token in the export wasn't one, so the app can't reach the guest's agent.";
    const BAD_PASSWORD: &str = "The account's password in the export wasn't one, so it was left out.";
    for file in TOKENS {
        keep_if(folder, file, |text| !is_token(text), BAD_TOKEN, notes)?;
    }
    for file in PASSWORDS {
        let wrong =
            |text: &str| crate::account::password_problem(text.strip_suffix('\n').unwrap_or(text)).is_some();
        keep_if(folder, file, wrong, BAD_PASSWORD, notes)?;
    }
    remake_notes(folder)?;
    crate::lean::remake_imported(folder)?;
    let snapshots = folder.join("snapshots");
    drop_half_snapshots(&snapshots, firmware, notes)?;
    for entry in fs::read_dir(&snapshots).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() && path.to_string_lossy().ends_with(SNAPSHOT_NOTES) {
            remake_notes(&path)?;
        }
        if path.extension().is_some_and(|kind| kind == "json") {
            let said: Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap_or_default()).unwrap_or_default();
            let name: String =
                said["name"].as_str().unwrap_or_default().chars().take(SNAPSHOT_NAME_LIMIT).collect();
            let name = if name.trim().is_empty() { "Snapshot".to_owned() } else { name };
            let mut kept = json!({ "name": name });
            for place in ["nvme", "virtio_disk", "virtio_net"] {
                if let Some(on) = said[place].as_bool() {
                    kept[place] = on.into();
                }
            }
            if let Some(taken) = said[TAKEN].as_i64() {
                kept[TAKEN] = taken.into();
            }
            fs::write(&path, guesthouse_basics::json_text::compact(&kept))?;
        }
    }
    Ok(())
}

/// Refuses a file that's too big to be what it says, before any of it is written.
pub(super) fn small_enough(path: &Path, handling: Handling, size: u64) -> Result<()> {
    let most = match handling {
        Handling::Small => MOST_SMALL_BYTES,
        Handling::Settings => MOST_SETTINGS_BYTES,
        Handling::AsItIs | Handling::Packed => return Ok(()),
    };
    if size > most {
        return Err(Failure(format!("{} in the export is far bigger than it can be.", path.display())));
    }
    Ok(())
}
