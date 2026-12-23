// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Test stand-in for `guesthouse-vmm` and `guesthouse-kosm-helper`.
//!
//! - When invoked as `guesthouse-kosm-helper` (or with a helper subcommand such as
//!   `net-helper`, `audio-helper`, `fs-supervisor`, `usb-helper`, or `swtpm-jail`), it binds
//!   `--sock` (and `--mic-sock` when present) and sleeps until terminated. `swtpm-jail` also
//!   writes its argv lines to `fake-swtpm-jail.args`.
//! - Otherwise it acts as `guesthouse-vmm`: writes argv lines to `fake-vmm.args`, writes its PID
//!   to `--pid-file` (removing it on clean exits), connects to `--pvg-socket`, binds `--vmm-sock`
//!   speaking the native 1-line JSON RPC protocol, and honors disk-name quirks (`failstart`,
//!   `stubborn`, `askshelper`, `lockscreen`, `wakesfirst`, `deaf`, `selfexit`, `crash`).
#![allow(clippy::disallowed_methods)]

#[path = "../fake_parent/mod.rs"]
mod fake_parent;

use serde_json::{Value, json};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::exit;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

#[derive(Clone, Copy)]
struct Quirks {
    stubborn: bool,
    deaf: bool,
    first_press_ignored: bool,
}

static RUNNING: AtomicBool = AtomicBool::new(true);
static PRESSES: AtomicUsize = AtomicUsize::new(0);
static KEYS: AtomicUsize = AtomicUsize::new(0);
static PID_FILE: OnceLock<String> = OnceLock::new();

fn leave(code: i32) -> ! {
    if let Some(path) = PID_FILE.get() {
        let _ = std::fs::remove_file(path);
    }
    exit(code)
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1].clone())
}

fn run_helper(args: &[String]) -> ! {
    if args.first().is_some_and(|subcommand| subcommand == "swtpm-jail") {
        let _ = std::fs::write("fake-swtpm-jail.args", args.join("\n") + "\n");
    }
    let mut sockets = Vec::new();
    for flag in ["--sock", "--mic-sock"] {
        if let Some(path) = flag_value(args, flag) {
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).expect("helper socket");
            sockets.push((path, listener));
        }
    }
    let _hold = sockets;
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

pub fn main() {
    fake_parent::end_with_parent();
    let argv0 = std::env::args().next().unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let is_helper = argv0.ends_with("guesthouse-kosm-helper")
        || matches!(
            args.first().map(String::as_str),
            Some("net-helper" | "audio-helper" | "fs-supervisor" | "usb-helper" | "swtpm-jail")
        );
    if is_helper {
        run_helper(&args);
    }

    let _ = std::fs::write("fake-vmm.args", args.join("\n") + "\n");
    let disk = flag_value(&args, "--disk").unwrap_or_default();
    let has = |word: &str| disk.contains(word);

    if let Some(path) = flag_value(&args, "--pid-file") {
        let _ = std::fs::write(&path, format!("{}\n", std::process::id()));
        let _ = PID_FILE.set(path);
    }

    if has("failstart") {
        eprintln!("fake-vmm: could not open the disk image: Operation not permitted");
        eprintln!("a second line the agent must not use");
        leave(1);
    }

    let quirks = Quirks {
        stubborn: has("stubborn")
            || has("deaf")
            || has("askshelper")
            || (has("lockscreen") && !has("wakesfirst")),
        deaf: has("deaf"),
        first_press_ignored: has("wakesfirst"),
    };

    let mut held_pvg = Vec::new();
    for pair in args.windows(2).filter(|pair| pair[0] == "--pvg-socket") {
        let path = &pair[1];
        let stream = UnixStream::connect(path).unwrap_or_else(|error| {
            eprintln!("fake-vmm: cannot reach the graphics process at {path}: {error}");
            leave(1);
        });
        held_pvg.push(stream);
    }
    std::mem::forget(held_pvg);

    // A guest whose desktop only asks at the power button, and whose helper powers off.
    if has("askshelper") {
        serve_helper(|req| {
            if req["op"] == "power" && req["what"] == "off" {
                append_line("fake-vmm.asked", "off");
                thread::spawn(|| {
                    thread::sleep(Duration::from_millis(300));
                    leave(0);
                });
                return json!({"ok": true});
            }
            json!({"ok": true, "guest": "linux", "version": 7})
        });
    }

    // Windows with someone signed in behind its lock screen, and the helper it has had so far.
    if has("lockscreen") {
        serve_helper(|req| match req["op"].as_str() {
            Some("report") => {
                json!({"ok": true, "text": "guesthouse: locked\r\n", "sync_id": req["sync_id"]})
            }
            Some("hello") => {
                append_line("fake-vmm.hellos", if req["clock"] == true { "clock" } else { "plain" });
                json!({"ok": true, "guest": "windows", "version": 4, "clock_ms": 1})
            }
            _ => json!({"ok": false, "error": "Unknown operation"}),
        });
    }

    if let Some(vmm_sock) = flag_value(&args, "--vmm-sock") {
        let _ = std::fs::remove_file(&vmm_sock);
        let listener = UnixListener::bind(&vmm_sock).expect("vmm.sock");
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                thread::spawn(move || answer(stream, quirks));
            }
        });
    }

    if has("selfexit") {
        thread::sleep(Duration::from_secs(2));
        leave(0);
    }
    if has("crash") {
        thread::sleep(Duration::from_secs(2));
        leave(3);
    }
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

/// The guest's helper on `agent.sock`, for one client after the other.
fn serve_helper(answer: impl Fn(&Value) -> Value + Send + 'static) {
    let _ = std::fs::remove_file("agent.sock");
    let listener = UnixListener::bind("agent.sock").expect("agent.sock");
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            while let Some(line) = read_line_dropping_fds(&stream) {
                let req: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                if writeln!(stream, "{}", answer(&req)).is_err() {
                    break;
                }
            }
        }
    });
}

/// Reads a single JSON line from `stream`, closing any attached `SCM_RIGHTS` file descriptors.
fn read_line_dropping_fds(stream: &UnixStream) -> Option<String> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let mut ctrl = [0u64; 16];
    loop {
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        // SAFETY: zeroed msghdr populated with live stack buffers.
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &raw mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = ctrl.as_mut_ptr().cast();
        hdr.msg_controllen = std::mem::size_of_val(&ctrl) as _;
        // SAFETY: `stream` is a live UnixStream socket fd.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut hdr, 0) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        // SAFETY: iterate control messages returned by recvmsg and close any received fds.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&raw const hdr);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    let len = (*cmsg).cmsg_len as usize;
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    if len > hdr_len {
                        let count = (len - hdr_len) / std::mem::size_of::<libc::c_int>();
                        for i in 0..count {
                            let fd = std::ptr::read_unaligned(data_ptr.cast::<libc::c_int>().add(i));
                            libc::close(fd);
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&raw const hdr, cmsg);
            }
        }
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n as usize]);
        if data.contains(&b'\n') {
            break;
        }
    }
    if data.is_empty() { None } else { String::from_utf8(data).ok() }
}

fn answer(mut stream: UnixStream, quirks: Quirks) {
    let mut guest_opening = false;
    while let Some(line) = read_line_dropping_fds(&stream) {
        let req: Value = serde_json::from_str(line.trim()).unwrap_or_default();
        let op = req["op"].as_str().unwrap_or("");
        let reply = match op {
            "status" => json!({"ok": true, "running": RUNNING.load(Ordering::SeqCst)}),
            "stop" => {
                RUNNING.store(false, Ordering::SeqCst);
                json!({"ok": true})
            }
            "cont" => {
                RUNNING.store(true, Ordering::SeqCst);
                json!({"ok": true})
            }
            // As the guest's own restart does: it leaves, and says so by its status and last line.
            "reset" => {
                append_line("fake-vmm.resets", "reset");
                let _ = writeln!(stream, r#"{{"ok":true}}"#);
                let _ = stream.flush();
                println!("guesthouse-vmm: the guest restarts");
                leave(75);
            }
            "send_key" => {
                append_line("fake-vmm.keys", "send_key");
                KEYS.fetch_add(1, Ordering::SeqCst);
                json!({"ok": true})
            }
            "blockstats" => {
                let read: u64 = if KEYS.load(Ordering::SeqCst) == 0 { 1_500_000 } else { 642_000_000 };
                json!({"ok": true, "hd_wr_bytes": 0, "cd_rd_bytes": read})
            }
            "audio_mixer" => {
                let level = req["level"].as_u64().unwrap_or(100);
                let muted = req["muted"].as_bool().unwrap_or(false);
                json!({"ok": true, "level": level, "muted": muted})
            }
            "disc_change" => {
                append_line("fake-vmm.disc", line.trim());
                let force = req["force"].as_bool().unwrap_or(false);
                let locked = Path::new("tray-locked").exists();
                let is_eject = !req["use_fd"].as_bool().unwrap_or(false) && req["path"].is_null();
                if is_eject && Path::new("disc-error").exists() {
                    json!({"ok": false, "error": "tray failed"})
                } else if !force && locked {
                    json!({"ok": false, "locked": true})
                } else {
                    if is_eject {
                        let _ = std::fs::remove_file("fake-vmm.drive");
                    } else {
                        let _ = std::fs::write("fake-vmm.drive", "");
                    }
                    json!({"ok": true})
                }
            }
            "disc_eject" => {
                append_line("fake-vmm.disc", line.trim());
                if Path::new("guest-ejects").exists() {
                    guest_opening = true;
                }
                if guest_opening {
                    let _ = std::fs::remove_file("tray-locked");
                    let _ = std::fs::remove_file("fake-vmm.drive");
                    json!({"ok": true})
                } else if Path::new("tray-locked").exists() {
                    json!({"ok": false, "locked": true})
                } else {
                    let _ = std::fs::remove_file("fake-vmm.drive");
                    json!({"ok": true})
                }
            }
            "powerdown" => {
                let press = PRESSES.fetch_add(1, Ordering::SeqCst);
                append_line("fake-vmm.presses", "powerdown");
                let _ = writeln!(stream, r#"{{"ok":true}}"#);
                let _ = stream.flush();
                let ignored = quirks.stubborn || (quirks.first_press_ignored && press == 0);
                if !ignored {
                    thread::sleep(Duration::from_millis(500));
                    leave(0);
                }
                continue;
            }
            "quit" => {
                let _ = writeln!(stream, r#"{{"ok":true}}"#);
                let _ = stream.flush();
                if !quirks.deaf {
                    leave(0);
                }
                continue;
            }
            _ => json!({"ok": true}),
        };
        if writeln!(stream, "{reply}").is_err() {
            break;
        }
        let _ = stream.flush();
    }
}

fn append_line(name: &str, line: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(name) {
        let _ = writeln!(file, "{line}");
    }
}
