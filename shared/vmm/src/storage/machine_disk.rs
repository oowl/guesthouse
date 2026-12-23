// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What serves each of a machine's disks on Linux: the image itself, a throwaway run's copy of it, or a
//! drive of the host's.

use std::fs::File;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use super::host_drive::take_handed;
use super::reflink::open_kept_throwaway;
use super::{
    BlockBackend, create_unlinked_delta, open_handed_drive, open_raw_backend, open_throwaway_backend,
};
use crate::machine::{DiskCowMode, DiskSpec, MachineConfig};

/// Opens `disk`, which the guest sees as `serial`. What it says of itself goes before what the machine's
/// options say for every disk.
pub fn open_machine_disk(
    cfg: &MachineConfig,
    disk: &DiskSpec,
    serial: String,
) -> Result<Arc<dyn BlockBackend>, String> {
    if let Some(handed) = disk.handed {
        return open_handed_drive(handed, serial.clone())
            .map_err(|e| format!("take the host drive {serial} at fd {}: {e}", handed.fd));
    }
    let path = &disk.path;
    let failed = |e| format!("open --disk {}: {e}", path.display());
    let (flush, nocache) = (disk.flush.unwrap_or(cfg.disk_flush), cfg.disk_nocache);
    let cow = disk.cow.unwrap_or(cfg.disk_cow);
    if disk.read_only || cow == DiskCowMode::Off {
        return open_raw_backend(path, serial, flush, nocache, disk.read_only)
            .map(|(backend, _)| backend)
            .map_err(failed);
    }
    match disk.scratch_fd {
        Some(fd) => open_kept_throwaway(path, || take_scratch(fd), cow, serial, flush, nocache),
        None => open_throwaway_backend(path, || scratch_beside(path), cow, serial, flush, nocache)
            .map(|(backend, _)| backend),
    }
    .map_err(failed)
}

/// Where a throwaway run on the image at `path` writes: a file in the same folder, so that it can share
/// the image's blocks and has the image's drive to grow on. The run folder is in memory.
fn scratch_beside(path: &Path) -> io::Result<File> {
    let dir = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    create_unlinked_delta(dir).map_err(|e| {
        let what = format!("the throwaway run's file can't be made in {}: {e}", dir.display());
        io::Error::new(e.kind(), what)
    })
}

/// The file the launcher left open. It is written over, so one that somebody could still have a use for is not
/// taken. One that isn't empty is from an earlier VMM of the same run.
fn take_scratch(fd: RawFd) -> io::Result<File> {
    let file = File::from(take_handed(fd)?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("scratch_fd {fd} is not a file with no name"),
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::fd::IntoRawFd;
    use std::path::PathBuf;

    use super::*;
    use crate::storage::BlockFlushMode;

    const SIZE: usize = 256 * 1024;

    fn written(cfg: &MachineConfig, disk: &DiskSpec, byte: u8) -> Arc<dyn BlockBackend> {
        let backend = open_machine_disk(cfg, disk, "disk".into()).unwrap();
        let data = [byte; 4096];
        // SAFETY: data remains readable through the synchronous transfer.
        unsafe { backend.writev(8192, &[(data.as_ptr(), data.len())]) }.unwrap();
        backend.flush().unwrap();
        backend
    }

    fn image(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, vec![0x11; SIZE]).unwrap();
        path
    }

    #[test]
    fn a_throwaway_loses_its_own_disk_and_keeps_what_is_written_to_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let (system, extra) = (image(&dir, "system.raw"), image(&dir, "extra.raw"));
        for cow in [DiskCowMode::Auto, DiskCowMode::Overlay] {
            let cfg = MachineConfig::default();
            let throwaway = DiskSpec {
                cow: Some(cow),
                flush: Some(BlockFlushMode::None),
                ..DiskSpec::from_path(system.clone())
            };
            assert!(!written(&cfg, &throwaway, 0xaa).writeback());
            assert_eq!(fs::read(&system).unwrap(), vec![0x11; SIZE], "{cow:?}");
            assert!(written(&cfg, &DiskSpec::from_path(extra.clone()), 0xbb).writeback());
            assert_eq!(fs::read(&extra).unwrap()[8192..8192 + 4096], [0xbb; 4096]);
        }
    }

    #[test]
    fn a_disk_can_be_kept_out_of_the_machines_throwaway_mode() {
        let dir = tempfile::tempdir().unwrap();
        let extra = image(&dir, "extra.raw");
        let cfg = MachineConfig { disk_cow: DiskCowMode::Overlay, ..MachineConfig::default() };
        written(&cfg, &DiskSpec::from_path(extra.clone()), 0xcc);
        assert_eq!(fs::read(&extra).unwrap(), vec![0x11; SIZE]);
        let kept = DiskSpec { cow: Some(DiskCowMode::Off), ..DiskSpec::from_path(extra.clone()) };
        written(&cfg, &kept, 0xcc);
        assert_eq!(fs::read(&extra).unwrap()[8192..8192 + 4096], [0xcc; 4096]);
    }

    /// The run folder is small and in memory, and a guest can write as much as its disk holds.
    #[test]
    fn what_a_throwaway_writes_goes_beside_its_disk_and_not_into_the_run_folder() {
        let dir = tempfile::tempdir().unwrap();
        let system = image(&dir, "system.raw");
        let cfg = MachineConfig { run_dir: "/no/such/run/folder".into(), ..MachineConfig::default() };
        let throwaway = DiskSpec { cow: Some(DiskCowMode::Overlay), ..DiskSpec::from_path(system.clone()) };
        let _running = written(&cfg, &throwaway, 0xaa);
        let names: Vec<_> =
            fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["system.raw"], "with no name, not even while it runs");
    }

    #[test]
    fn a_run_goes_on_in_the_next_vmm_with_what_it_wrote_in_the_last() {
        const CLUSTER: usize = crate::storage::COW_CLUSTER_SIZE;
        // More clusters than one byte of each stripe of the map has room for, and one that isn't whole.
        const DISK: usize = 300 * CLUSTER + 512;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("system.raw");
        fs::write(&path, vec![0x11; DISK]).unwrap();
        let cfg = MachineConfig::default();
        for cow in [DiskCowMode::Auto, DiskCowMode::Overlay] {
            let scratch = scratch_beside(&path).unwrap();
            let open = |disk: &Path, scratch: &File| {
                let fd = Some(scratch.try_clone().unwrap().into_raw_fd());
                let flush = Some(BlockFlushMode::None);
                let spec =
                    DiskSpec { cow: Some(cow), flush, scratch_fd: fd, ..DiskSpec::from_path(disk.into()) };
                open_machine_disk(&cfg, &spec, "disk".into())
            };
            let mut wanted = vec![0x11; DISK];
            for run in 0..3_usize {
                let vmm = open(&path, &scratch).unwrap();
                let mut found = vec![0; DISK];
                // SAFETY: found remains writable through the synchronous transfer.
                unsafe { vmm.readv(0, &mut [(found.as_mut_ptr(), DISK)]) }.unwrap();
                assert!(found == wanted, "{cow:?}, VMM {run}");
                for cluster in [run, 64 + run, 290 + run] {
                    let at = cluster * CLUSTER + 512;
                    let data = [0xa0 + run as u8; 1024];
                    // SAFETY: data remains readable through the synchronous transfer.
                    unsafe { vmm.writev(at as u64, &[(data.as_ptr(), data.len())]) }.unwrap();
                    wanted[at..at + data.len()].copy_from_slice(&data);
                }
                vmm.write_zeroes(((10 + run) * CLUSTER) as u64, CLUSTER as u64, true).unwrap();
                wanted[(10 + run) * CLUSTER..(11 + run) * CLUSTER].fill(0);
            }
            assert!(fs::read(&path).unwrap().iter().all(|byte| *byte == 0x11), "{cow:?}");

            let other = dir.path().join("other.raw");
            fs::write(&other, vec![0x22; DISK / 2]).unwrap();
            assert!(open(&other, &scratch).is_err(), "{cow:?}: the run's file is of another disk");
        }
    }

    #[test]
    fn a_scratch_file_handed_over_open_takes_the_writes_and_a_file_with_a_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let system = image(&dir, "system.raw");
        let spec = |fd| DiskSpec {
            cow: Some(DiskCowMode::Overlay),
            scratch_fd: Some(fd),
            ..DiskSpec::from_path(system.clone())
        };
        let scratch = scratch_beside(&system).unwrap();
        let seen = scratch.try_clone().unwrap();
        written(&MachineConfig::default(), &spec(scratch.into_raw_fd()), 0xaa);
        assert!(seen.metadata().unwrap().len() >= SIZE as u64);
        assert_eq!(fs::read(&system).unwrap(), vec![0x11; SIZE]);

        let named = dir.path().join("someone's");
        fs::write(&named, "words").unwrap();
        let file = File::options().read(true).write(true).open(&named).unwrap();
        let cfg = MachineConfig::default();
        let refused = open_machine_disk(&cfg, &spec(file.into_raw_fd()), "disk".into());
        assert!(refused.err().unwrap().contains("no name"));
        assert_eq!(fs::read(&named).unwrap(), b"words");
    }
}
