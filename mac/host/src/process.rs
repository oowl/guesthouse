// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Finding a process again. A pid alone is not enough: after a restart of the Mac or a long
//! time the number may belong to something else. A process is named by its pid and the time it
//! started, which a recycled pid will not share.

use std::fs;
use std::io;
use std::mem;
use std::path::Path;

/// A process: its pid and the moment it started, as seconds and microseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pid {
    pub pid: i32,
    pub started: String,
}

/// The process's state value for a zombie: gone, only not yet collected by its parent.
const ZOMBIE: u32 = 5;

/// The process with this pid as it is now, or `None` when there is none (or it is a zombie).
pub fn identify(pid: i32) -> Option<Pid> {
    // SAFETY: `info` is plain old data and the call writes at most its size into it.
    let info = unsafe {
        let mut info: libc::proc_bsdinfo = mem::zeroed();
        let size = mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let got = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        );
        if got != size {
            return None;
        }
        info
    };
    if info.pbi_status == ZOMBIE {
        return None;
    }
    Some(Pid { pid, started: format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec) })
}

/// Whether the very process `pid` names is still there.
pub fn is_running(pid: &Pid) -> bool {
    identify(pid.pid).is_some_and(|now| now.started == pid.started)
}

/// Wait for a process inherited from a previous agent, without reaping it.
/// Check the start time *after* registration too, in case the pid was reused.
pub fn wait_for_exit(pid: &Pid) {
    use std::time::Duration;
    const RECHECK: Duration = Duration::from_secs(60);
    const RETRY: Duration = Duration::from_millis(500);
    if let Ok(watch) = crate::watch::Watch::exit(pid.pid) {
        while is_running(pid) && matches!(watch.wait(RECHECK), Ok(false)) {}
    }
    // NOTE_EXIT is one-shot. If the process is still visible, or kqueue
    // wasn't available, keep checking its identity as before.
    while is_running(pid) {
        std::thread::sleep(RETRY);
    }
}

/// Sends SIGTERM to the process, but only if it is still the one `pid` names.
pub fn terminate(pid: &Pid) -> bool {
    // SAFETY: kill has no memory effects.
    is_running(pid) && unsafe { libc::kill(pid.pid, libc::SIGTERM) } == 0
}

/// Saves `pid` as "PID STARTED" in `path`.
pub fn write_file(path: &Path, pid: &Pid) -> io::Result<()> {
    fs::write(path, format!("{} {}\n", pid.pid, pid.started))
}

/// Reads a file `write_file` made.
pub fn read_file(path: &Path) -> Option<Pid> {
    let text = fs::read_to_string(path).ok()?;
    let (pid, started) = text.trim().split_once(' ')?;
    Some(Pid { pid: pid.parse().ok()?, started: started.to_string() })
}

/// Removes `path` if it still names `pid`: by now it may name the next run's process.
pub(crate) fn remove_file_of(path: &Path, pid: &Pid) {
    if read_file(path).as_ref() == Some(pid) {
        let _ = fs::remove_file(path);
    }
}

/// The name of a signal a process can end by, as people look it up (`SIGKILL`).
pub fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGBUS => "SIGBUS",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGSYS => "SIGSYS",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        _ => return None,
    })
}

/// How a process ended, in words, `what` being its name ("QEMU"): "QEMU exited with status 3",
/// "QEMU was ended by signal 9 (SIGKILL)", "QEMU crashed (signal 11, SIGSEGV)". A signal the
/// process raises on itself when something is wrong in it counts as a crash.
pub fn how_ended(what: &str, status: &std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("{what} exited with status {code}"),
        (None, Some(signal)) => {
            let name = signal_name(signal).map(|name| format!(", {name}")).unwrap_or_default();
            let crash = matches!(
                signal,
                libc::SIGSEGV | libc::SIGBUS | libc::SIGABRT | libc::SIGILL | libc::SIGTRAP | libc::SIGFPE
            );
            if crash {
                format!("{what} crashed (signal {signal}{name})")
            } else {
                let name = signal_name(signal).map(|name| format!(" ({name})")).unwrap_or_default();
                format!("{what} was ended by signal {signal}{name}")
            }
        }
        (None, None) => format!("{what} ended"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn says_how_a_process_ended() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        let signal = |signal: i32| std::process::ExitStatus::from_raw(signal);
        assert_eq!(how_ended("QEMU", &exit(3)), "QEMU exited with status 3");
        assert_eq!(how_ended("QEMU", &signal(libc::SIGKILL)), "QEMU was ended by signal 9 (SIGKILL)");
        assert_eq!(how_ended("QEMU", &signal(libc::SIGTERM)), "QEMU was ended by signal 15 (SIGTERM)");
        assert_eq!(
            how_ended("The screen", &signal(libc::SIGSEGV)),
            "The screen crashed (signal 11, SIGSEGV)"
        );
        assert_eq!(how_ended("QEMU", &signal(libc::SIGABRT)), "QEMU crashed (signal 6, SIGABRT)");
        assert_eq!(signal_name(1000), None);
    }

    #[test]
    fn knows_itself_and_nothing_at_a_free_pid() {
        let me = identify(std::process::id() as i32).unwrap();
        assert!(is_running(&me));
        assert!(!is_running(&Pid { pid: me.pid, started: "1.000000".into() }));
        assert!(identify(i32::MAX).is_none());
    }

    #[test]
    fn a_child_is_seen_until_it_is_collected_and_a_stale_pid_file_does_not_match() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = identify(child.id() as i32).unwrap();
        assert!(is_running(&pid));
        let file = std::env::temp_dir().join(format!("gh-pid-{}", std::process::id()));
        write_file(&file, &pid).unwrap();
        assert_eq!(read_file(&file), Some(pid.clone()));
        let _ = fs::remove_file(&file);
        assert!(terminate(&pid));
        child.wait().unwrap();
        assert!(!is_running(&pid));
        assert!(!terminate(&pid));
    }

    #[test]
    fn a_broken_pid_file_reads_as_nothing() {
        let file = std::env::temp_dir().join(format!("gh-pid-bad-{}", std::process::id()));
        fs::write(&file, "not a pid").unwrap();
        assert_eq!(read_file(&file), None);
        let _ = fs::remove_file(&file);
        assert_eq!(read_file(&file), None);
    }
}
