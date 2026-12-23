//! The logs the service and the broker keep.

use std::fs::{File, OpenOptions};
use std::io::{Read, Result, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// What tells Windows PowerShell that a file is UTF-8.
const MARK: &[u8] = b"\xEF\xBB\xBF";
/// A log past this is cut to its newer half before the next line.
const MOST_LOG: u64 = 256 * 1024;

/// Adds a line to a log, whose folder is made if it is missing. A line that can't be written is
/// dropped, as nothing should fail for want of its log.
pub fn append_log(file: &Path, line: &str) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = append(file, line);
}

fn append(file: &Path, line: &str) -> Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let size = std::fs::metadata(file).map_or(0, |about| about.len());
    if size > MOST_LOG {
        let newer = newer_part(file, size)?;
        std::fs::write(file, [MARK, &newer].concat())?;
    }
    let mut log = OpenOptions::new().create(true).append(true).open(file)?;
    let mark = if log.metadata()?.len() == 0 { MARK } else { b"" };
    // In one write, so a reader or another process finds no half of a line.
    log.write_all(&[mark, line.as_bytes(), b"\r\n"].concat())
}

/// The last half of the most a log may be, from the start of a letter.
fn newer_part(file: &Path, size: u64) -> Result<Vec<u8>> {
    let mut log = File::open(file)?;
    log.seek(SeekFrom::Start(size - MOST_LOG / 2))?;
    let mut newer = Vec::new();
    log.take(MOST_LOG / 2).read_to_end(&mut newer)?;
    // What follows a letter's first byte in UTF-8 is 10xxxxxx, three of them at most.
    let whole = newer.iter().take(3).take_while(|&&byte| byte & 0xC0 == 0x80).count();
    newer.drain(..whole);
    Ok(newer)
}
