// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a guest says on its serial port, in a file held to a size.
//!
//! The launcher reads the file while the guest runs, for what the guest says of its boot, its GPU or its
//! install. A guest can say as much as it likes and the run folder is in memory, so past the size the file
//! keeps its start, says that something was left out, and goes on with the newest. That is also how the
//! launcher keeps QEMU's.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Said where the middle was left out, in the words the launcher uses too.
const LEFT_OUT: &[u8] =
    b"\n[Guesthouse: this log reached its size, so what came between here and its start was left out.]\n";

/// A log no bigger than `most` bytes. It needs nothing but its open file, so it goes on in a sandbox.
pub struct CappedLog {
    file: File,
    size: u64,
    most: u64,
}

impl CappedLog {
    /// Starts the log at `path` anew, as what is there is from an earlier run and maybe another guest's.
    pub fn start(path: &Path, most: u64) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        // Opening a FIFO must not wait for a reader. Only truncate a
        // verified regular file, for which O_NONBLOCK has no effect.
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "console log must be a regular file"));
        }
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.set_len(0)?;
        Ok(Self { file, size: 0, most })
    }

    fn leave_out_the_middle(&mut self) -> io::Result<()> {
        let start = self.most / 2;
        self.file.set_len(start.min(self.size))?;
        self.size = start.min(self.size);
        if self.size + LEFT_OUT.len() as u64 <= self.most {
            self.file.write_all(LEFT_OUT)?;
            self.size += LEFT_OUT.len() as u64;
        }
        Ok(())
    }
}

impl Write for CappedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.size + bytes.len() as u64 > self.most {
            self.leave_out_the_middle()?;
        }
        let room = usize::try_from(self.most.saturating_sub(self.size)).unwrap_or(usize::MAX);
        let kept = &bytes[..bytes.len().min(room)];
        self.file.write_all(kept)?;
        self.size += kept.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn a_log_past_its_size_keeps_its_start_and_its_newest_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        fs::write(&path, "nvfwd-gpu off another guest's\n").unwrap();
        let most = 4096;
        let mut log = CappedLog::start(&path, most).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"", "nothing of an earlier run is read as this one's");
        log.write_all(b"first boot line\n").unwrap();
        for _ in 0..20 * most / 64 {
            log.write_all(&[b'x'; 64]).unwrap();
            assert!(fs::metadata(&path).unwrap().len() <= most);
        }
        log.write_all(b"\nthe newest line\n").unwrap();
        let kept = fs::read(&path).unwrap();
        assert!(kept.starts_with(b"first boot line\n"));
        assert!(kept.ends_with(b"\nthe newest line\n"));
        assert_eq!(kept.windows(LEFT_OUT.len()).filter(|part| *part == LEFT_OUT).count(), 1);
    }

    #[test]
    fn one_write_bigger_than_the_whole_size_still_fits() {
        let dir = tempfile::tempdir().unwrap();
        for most in [10, 500] {
            let path = dir.path().join("serial.log");
            CappedLog::start(&path, most).unwrap().write_all(&[b'y'; 9000]).unwrap();
            assert!(fs::metadata(&path).unwrap().len() <= most);
        }
    }
}
