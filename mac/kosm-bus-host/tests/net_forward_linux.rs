// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Whose a TCP forward of `net-helper` is, and for how long.

// Only a debug build runs without its jail, which keeps the helper's open files from the test.
#![cfg(all(target_os = "linux", debug_assertions))]

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct Helper(Child, PathBuf);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = fs::remove_dir_all(&self.1);
    }
}

/// The thread that serves a forward ends before its process does, and may end by a panic.
#[test]
fn a_net_helper_keeps_its_tcp_forwards_until_the_process_is_gone() {
    let folder = std::env::temp_dir().join(format!("gh_net_forward_{}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let port = TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let child = Command::new(env!("CARGO_BIN_EXE_guesthouse-kosm-helper"))
        .args(["net-helper", "--require-sandbox", "0", "--hostfwd", &format!("tcp:{port}:8765"), "--socket"])
        .arg(folder.join("net-sup.sock"))
        .env("GUESTHOUSE_JAIL", "off")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut helper = Helper(child, folder);

    let listener = format!("0100007F:{port:04X} 00000000:0000 0A ");
    let held = || {
        let table = fs::read_to_string("/proc/net/tcp").unwrap();
        let line = table.lines().find(|line| line.contains(&listener))?;
        let socket = format!("socket:[{}]", line.split_whitespace().nth(9)?);
        let files = fs::read_dir(format!("/proc/{pid}/fd")).ok()?.flatten();
        Some(
            files
                .filter(|file| fs::read_link(file.path()).is_ok_and(|to| to.as_os_str() == &*socket))
                .count(),
        )
    };
    // One for the thread and one for the process.
    let end = Instant::now() + Duration::from_secs(5);
    while held() != Some(2) {
        assert!(Instant::now() < end, "{:?} descriptors", held());
        thread::sleep(Duration::from_millis(5));
    }

    // SAFETY: a signal to the test's own child, which has not been waited for.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    helper.0.wait().unwrap();
    TcpListener::bind(("127.0.0.1", port)).expect("the port is free with the process gone");
}
