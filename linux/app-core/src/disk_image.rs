//! What qemu-img says about a disk.

pub mod backing;
pub(crate) mod convert;
pub mod format;
pub mod header;
pub(crate) mod hold;
pub(crate) mod packed;
pub(crate) mod whole;

use self::format::DiskFormat;
use self::hold::hold;
use crate::failure::{Failure, Result};
use crate::host::GIB;
use crate::machine::Machine;
use serde_json::Value;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

const QEMU_IMG_INFO_SECONDS: &str = "30";

const QEMU_IMG_MEMORY: &str = "--as=2147483648";
const ENDS_WITH_ITS_PARENT: [&str; 3] = ["setpriv", "--pdeathsig", "KILL"];
/// How `timeout` ends where the time was up.
const TIMED_OUT: i32 = 124;

const DATA_ELSEWHERE: &str = "it keeps its data in another file, which a machine's disk can't";
/// What isn't done to a disk that [`backing::check_before_use`] refuses to have grown.
pub(crate) const NOT_LARGER: &str = "The VM did not get a larger disk";

/// Whether this is a qcow2 that names a file for its data. qemu-img would open that one too, and any file
/// of this user's can be named: a disk that was raw before has the header its guest wrote.
pub(crate) fn names_data_file(path: &str, format: DiskFormat) -> bool {
    format == DiskFormat::Qcow2 && header::named(path.as_ref()).is_ok_and(|named| named.data_file)
}

/// What qemu-img says about a disk of this format. `-U` reads it even while the VM has it open.
pub fn disk_info(path: &str, format: DiskFormat) -> Result<Value> {
    if names_data_file(path, format) {
        return Err(Failure(format!("Could not read the disk: {DATA_ELSEWHERE}")));
    }
    info(path.as_ref(), format.word()).map_err(|reason| Failure(format!("Could not read the disk: {reason}")))
}

/// Read as `format`, and never as whatever the file looks like. Says why not if it can't be read.
fn info(path: &OsStr, format: &str) -> std::result::Result<Value, String> {
    let mut command = Command::new("timeout");
    command.args([QEMU_IMG_INFO_SECONDS, "qemu-img", "info", "-U", "--output=json", "-f", format]);
    let result = command.arg(path).output().map_err(|error| error.to_string())?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).trim().to_owned());
    }
    serde_json::from_slice(&result.stdout).map_err(|error| error.to_string())
}

/// Whether this PC has a `setpriv` that can do that. All it does is run without it if not.
fn can_be_bound() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(|| {
        let [program, words @ ..] = ENDS_WITH_ITS_PARENT;
        let tried = Command::new(program).args(words).arg("true").output();
        tried.is_ok_and(|done| done.status.success())
    })
}

/// qemu-img for a disk that a guest or another PC can have written the header of: one made to trip it up could
/// otherwise take all of this PC's memory or never end.
pub(crate) fn limited_qemu_img(seconds: u64) -> Command {
    // Ended with this process, however that ends: it would go on writing for as long as the disk takes, and
    // keep the disk from the VM all that time. `timeout` is ended with its parent, and qemu-img with that one.
    let bound: &[&str] = if can_be_bound() { &ENDS_WITH_ITS_PARENT } else { &[] };
    let seconds = seconds.to_string();
    // In this process's group, as whoever ends a task ends that.
    let words = [bound, &["timeout", "--foreground", &seconds], bound, &["prlimit", QEMU_IMG_MEMORY, "--"]];
    let mut words = words.concat().into_iter().chain(["qemu-img"]);
    let mut command = Command::new(words.next().unwrap_or_default());
    command.args(words);
    // Each of its threads would set much of that aside for itself.
    command.env("MALLOC_ARENA_MAX", "2");
    command
}

/// What such a run said, or why it failed.
pub(crate) fn said_by(mut command: Command) -> Result<Vec<u8>> {
    let done = command.output()?;
    if done.status.code() == Some(TIMED_OUT) {
        return Err(Failure::new("qemu-img took too long over the disk, and was stopped."));
    }
    if !done.status.success() {
        let said = String::from_utf8_lossy(&done.stderr);
        return Err(Failure(format!("qemu-img refused: {}", said.trim())));
    }
    Ok(done.stdout)
}

/// Runs qemu-img with these words and then these files, and gives what it says. An error is why not.
pub(crate) fn qemu_img(words: &[&str], files: &[&OsStr]) -> Result<Vec<u8>> {
    let mut command = Command::new("qemu-img");
    command.args(words).args(files);
    said_by(command)
}

/// The disk's size as the guest sees it. A raw file is as long as that, whoever has it open.
pub fn disk_size_gib(path: &str, format: DiskFormat) -> Result<f64> {
    if format == DiskFormat::Raw
        && let Ok(found) = std::fs::metadata(path)
        && found.is_file()
    {
        return Ok(found.len() as f64 / GIB as f64);
    }
    let size = disk_info(path, format)?["virtual-size"].as_f64().unwrap_or(0.0);
    Ok(size / GIB as f64)
}

/// Makes `disk`, one of the machine's, `gib` large, which is more than it is now. What is added to a raw one
/// is a hole, and the guest sees it as empty.
pub(crate) fn lengthen(machine: &Machine, disk: &str, gib: u32) -> Result<()> {
    if DiskFormat::of(machine, disk) == DiskFormat::Qcow2 {
        let size = format!("{gib}G");
        return qemu_img(&["resize", "-q", "-f", "qcow2"], &[disk.as_ref(), size.as_ref()]).map(drop);
    }
    let path = Path::new(disk);
    let held = hold(path).map_err(|why| why.failure(path, "it is in use by a running VM."))?;
    let file = held.open_to_write(path)?;
    let bytes = u64::from(gib) * GIB;
    // Asked again now that nobody else can change it: a shorter file would lose what is past its end.
    if bytes <= file.metadata()?.len() {
        return Err(Failure::new("it is as large already."));
    }
    file.set_len(bytes)?;
    Ok(file.sync_all()?)
}
