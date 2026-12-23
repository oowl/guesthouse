//! Writing a disk again in the other format, for a machine that goes from QEMU, which takes qcow2, to the
//! native backend, which takes raw disks, or back. The disk itself is only read. The new one is made under
//! the name it is given, which nothing has yet, so one that was cut short is never taken for a whole one.
//!
//! What a qcow2 is built on is written into the raw disk with it. Snapshots inside it are not, so whoever
//! calls this has made sure there are none.

use super::format::DiskFormat;
use super::whole::{folder_of, open_empty, sync_folder};
use super::{disk_info, limited_qemu_img, said_by};
use crate::failure::{Failure, Result};
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::path::Path;

/// How long qemu-img may read which parts of a disk are written, for the largest there are.
const MEASURE_SECONDS: u64 = 600;
/// How long it may write one again: some time for any, and more by what is to be written, on a drive slower
/// than any that is likely to hold a machine.
const LEAST_SECONDS: u64 = 120;
const SLOWEST_BYTES_A_SECOND: u64 = 2 << 20;

/// qemu-img's words for a disk to read. This app holds a raw one itself while it does, and qemu-img's own
/// locks would be refused, so it is told to take none. It takes them on a qcow2, which this app doesn't hold.
fn source(disk: &Path, format: DiskFormat) -> [OsString; 2] {
    match format {
        DiskFormat::Qcow2 => [format!("--source-format={}", format.word()).into(), disk.into()],
        DiskFormat::Raw => {
            // A comma ends a value there, and two of them are one in it.
            let mut words = OsString::from("driver=raw,file.driver=file,file.locking=off,file.filename=");
            words.push(doubled_commas(disk.as_os_str()));
            ["--image-opts".into(), words]
        }
    }
}

fn doubled_commas(name: &OsStr) -> OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let doubled = name.as_bytes().iter().flat_map(|byte| {
        let times = if *byte == b',' { 2 } else { 1 };
        std::iter::repeat_n(*byte, times)
    });
    OsString::from_vec(doubled.collect())
}

/// How many bytes writing the disk again takes at most: what the guest has written, as far as the drive
/// and qemu-img can tell it from what is empty.
pub(crate) fn needed_bytes(disk: &Path, format: DiskFormat) -> Result<u64> {
    let [kind, name] = source(disk, format);
    let mut measure = limited_qemu_img(MEASURE_SECONDS);
    measure.args(["measure", "--output=json", "-O", DiskFormat::Qcow2.word()]).args([&kind, &name]);
    let said = said_by(measure)?;
    let measured: Value = serde_json::from_slice(&said).map_err(|error| Failure(error.to_string()))?;
    measured["required"].as_u64().ok_or_else(|| Failure::new("qemu-img did not say how large the disk is."))
}

/// Writes `disk` again as `to`, a new file or an empty one the caller made, in the other format, and on the
/// drive before this returns. qemu-img writes to the file that is there.
pub(crate) fn convert(disk: &Path, format: DiskFormat, to: &Path) -> Result<()> {
    drop(open_empty(to)?);
    let made = write(disk, format, to);
    if made.is_err() {
        let _ = fs::remove_file(to);
    }
    made
}

fn write(disk: &Path, format: DiskFormat, to: &Path) -> Result<()> {
    let [kind, name] = source(disk, format);
    let wanted = format.other();
    // What it has to write says how long it can take, and there is room for that much.
    let seconds = LEAST_SECONDS + needed_bytes(disk, format)? / SLOWEST_BYTES_A_SECOND;
    let mut writing = limited_qemu_img(seconds);
    writing.args(["convert", "-O", wanted.word()]).args([&kind, &name]).arg(to);
    said_by(writing)?;
    fs::set_permissions(to, fs::metadata(disk)?.permissions())?;
    let size = |disk: &Path, format| -> Result<Option<u64>> {
        if format == DiskFormat::Raw {
            return Ok(Some(fs::metadata(disk)?.len()));
        }
        Ok(disk_info(&disk.to_string_lossy(), format)?["virtual-size"].as_u64())
    };
    if size(disk, format)? != size(to, wanted)? {
        return Err(Failure(format!("{} did not become as large as {}.", to.display(), disk.display())));
    }
    File::open(to)?.sync_all()?;
    Ok(sync_folder(folder_of(to))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_image::hold::{hold, tests::RawDiskUser};
    use crate::disk_image::whole::{make_empty, taken_bytes, tests::sparse};
    use crate::testing::Scratch;

    const MIB: u64 = 1 << 20;

    #[test]
    fn a_disk_is_the_same_after_a_round_trip_and_keeps_its_holes() {
        let scratch = Scratch::new();
        // A name qemu-img would read as more than a name.
        let raw = scratch.path("a disk,file.locking=on,x.raw");
        sparse(&raw, 128, 5);
        let held = hold(&raw).unwrap();
        assert!(needed_bytes(&raw, DiskFormat::Raw).unwrap() < 2 * MIB, "what it holds, not how long it is");
        let (qcow2, back) = (scratch.path("disk.qcow2"), scratch.path("back.raw"));
        convert(&raw, DiskFormat::Raw, &qcow2).unwrap();
        drop(held);
        assert!(needed_bytes(&qcow2, DiskFormat::Qcow2).unwrap() < 2 * MIB);
        convert(&qcow2, DiskFormat::Qcow2, &back).unwrap();
        assert_eq!(fs::read(&back).unwrap(), fs::read(&raw).unwrap());
        let taken = taken_bytes(&back).unwrap();
        assert!(taken < 8 * MIB, "{taken}");
        assert!(convert(&raw, DiskFormat::Raw, &back).unwrap_err().0.contains("already there"));
        assert_eq!(fs::read(&back).unwrap(), fs::read(&raw).unwrap());
    }

    #[test]
    fn a_qcow2_a_vm_has_is_not_written_again() {
        let scratch = Scratch::new();
        let (disk, to) = (scratch.path("disk.qcow2"), scratch.path("disk.raw"));
        make_empty(&disk, DiskFormat::Qcow2, 64 * MIB).unwrap();
        let vm = RawDiskUser::of_qcow2(&disk);
        assert!(convert(&disk, DiskFormat::Qcow2, &to).unwrap_err().0.contains("lock"));
        assert!(!to.exists(), "nothing of it is left");
        drop(vm);
        convert(&disk, DiskFormat::Qcow2, &to).unwrap();
        assert_eq!(fs::metadata(&to).unwrap().len(), 64 * MIB);
    }

    fn runs_on(disk: &Path) -> bool {
        let name = disk.as_os_str().as_encoded_bytes();
        let all = fs::read_dir("/proc").unwrap().flatten();
        let mut said = all.filter_map(|process| fs::read(process.path().join("cmdline")).ok());
        said.any(|words| words.starts_with(b"qemu-img") && words.windows(name.len()).any(|part| part == name))
    }

    fn within_ten_seconds(what: impl Fn() -> bool) -> bool {
        (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            what()
        })
    }

    /// A process can only be killed from another, so this test runs itself again as the one that is.
    #[test]
    fn qemu_img_ends_with_the_process_that_started_it_even_if_that_is_killed() {
        const SELF: &str = "disk_image::convert::tests::qemu_img_ends_with_the_process_that_started_it_even_if_that_is_killed";
        const DISK: &str = "GUESTHOUSE_TEST_DISK";
        if let Some(disk) = std::env::var_os(DISK) {
            let mut busy = limited_qemu_img(60);
            let _ = said_by({
                busy.args(["bench", "-f", "raw", "-c", "2000000000"]).arg(disk);
                busy
            });
            return;
        }
        let scratch = Scratch::new();
        let disk = scratch.path("disk.raw");
        sparse(&disk, 16, 1);
        let mut again = std::process::Command::new(std::env::current_exe().unwrap());
        again.args(["--exact", SELF]).env(DISK, &disk).stdout(std::process::Stdio::null());
        let mut started = again.spawn().unwrap();
        assert!(within_ten_seconds(|| runs_on(&disk)), "it is at work");
        started.kill().unwrap();
        started.wait().unwrap();
        assert!(within_ten_seconds(|| !runs_on(&disk)), "it went with it");
    }
}
