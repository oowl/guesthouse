//! `guesthouse-share` as the native backend starts it: a server on a socket beside the program that
//! brings the guest to it, and gone with that.
#![cfg(target_os = "linux")]

use guesthouse_app_core::testing::Scratch;
use guesthouse_jail::{Grant, Plan, Support};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const KEY: &str = "abc123";
const PATIENCE: Duration = Duration::from_secs(10);

struct Shared {
    folder: Scratch,
    socket: PathBuf,
    program: Child,
}

/// Shares a folder beside a program that runs until its input ends, and says what of the share's
/// settings it was left.
fn shared(access: &str) -> Shared {
    let folder = Scratch::new();
    fs::create_dir(folder.path("shared")).unwrap();
    fs::write(folder.path("shared/notes.txt"), "for the guest").unwrap();
    fs::write(folder.path("private.txt"), "not for the guest").unwrap();
    let socket = folder.path("share.sock");
    fs::write(&socket, "an earlier run's").unwrap();
    let mut program = Command::new(env!("CARGO_BIN_EXE_guesthouse-share"))
        .arg("--socket")
        .arg(&socket)
        .args(["--", "sh", "-c", "echo \"pid $$ key <$SHARE_KEY>\"; exec cat"])
        .env("SHARE", folder.path("shared"))
        .env("SHARE_KEY", KEY)
        .env("SHARE_ACCESS", access)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = [0; 64];
    let read = program.stdout.as_mut().unwrap().read(&mut said).unwrap();
    let said = String::from_utf8_lossy(&said[..read]).into_owned();
    assert_eq!(said.trim(), format!("pid {} key <>", program.id()), "it is the program, without the key");
    Shared { folder, socket, program }
}

fn asked(socket: &Path, request: &str) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(request.as_bytes())?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    Ok(String::from_utf8_lossy(&answer).into_owned())
}

fn get(socket: &Path, path: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nHost: 10.0.2.4\r\nConnection: close\r\n\r\n");
    asked(socket, &request).unwrap()
}

fn put(socket: &Path, name: &str) -> String {
    let request = format!(
        "PUT /{KEY}/{name} HTTP/1.1\r\nHost: 10.0.2.4\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwords"
    );
    asked(socket, &request).unwrap()
}

#[test]
fn the_folder_is_served_until_the_program_beside_it_ends() {
    let mut shared = shared("read-write");
    let answer = get(&shared.socket, &format!("/{KEY}/notes.txt"));
    assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("for the guest"), "{answer}");
    assert!(!get(&shared.socket, "/wrong/notes.txt").contains("for the guest"));
    assert!(!get(&shared.socket, &format!("/{KEY}/../private.txt")).contains("not for the guest"));
    let answer = put(&shared.socket, "from-the-guest.txt");
    assert!(answer.starts_with("HTTP/1.1 201"), "{answer}");
    assert_eq!(fs::read(shared.folder.path("shared/from-the-guest.txt")).unwrap(), b"words");

    shared.program.kill().unwrap();
    shared.program.wait().unwrap();
    wait_for_the_server_to_end(&shared.socket);
}

fn wait_for_the_server_to_end(socket: &Path) {
    let end = Instant::now() + PATIENCE;
    while UnixStream::connect(socket).is_ok() {
        assert!(Instant::now() < end, "the server outlived the program");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The net helper puts itself in a jail that lets it signal nothing outside, and the kernel holds the
/// signal of a parent's death to that too.
#[test]
fn the_server_ends_with_a_program_whose_jail_lets_it_signal_nobody() {
    if Support::probe().refusal().is_some() {
        eprintln!("no jail on this kernel");
        return;
    }
    let folder = Scratch::new();
    folder.write("shared/notes.txt", "for the guest");
    let socket = folder.path("share.sock");
    let mut plan = Plan::default();
    plan.grant(Grant::Run, "/usr");
    for libraries in ["/lib", "/lib64", "/bin", "/etc"].iter().filter(|path| Path::new(path).exists()) {
        plan.grant(Grant::Run, libraries);
    }
    let mut program = Command::new(env!("CARGO_BIN_EXE_guesthouse-share"))
        .arg("--socket")
        .arg(&socket)
        .args(["--", env!("CARGO_BIN_EXE_guesthouse-jail")])
        .args(plan.words())
        .args(["--", "/usr/bin/cat"])
        .env("SHARE", folder.path("shared"))
        .env("SHARE_KEY", KEY)
        .env("SHARE_ACCESS", "read-only")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    program.stdin.as_mut().unwrap().write_all(b"up").unwrap();
    program.stdout.as_mut().unwrap().read_exact(&mut [0; 2]).expect("the program runs in its jail");
    assert!(get(&socket, &format!("/{KEY}/notes.txt")).ends_with("for the guest"));
    program.kill().unwrap();
    program.wait().unwrap();
    wait_for_the_server_to_end(&socket);
}

#[test]
fn a_read_only_folder_stays_as_it_is() {
    let mut shared = shared("read-only");
    let answer = put(&shared.socket, "from-the-guest.txt");
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    assert_eq!(fs::read_dir(shared.folder.path("shared")).unwrap().count(), 1);
    shared.program.kill().unwrap();
    shared.program.wait().unwrap();
}

/// The server runs out of open files at one step of its setup after another, some of them after its socket
/// is there. Whichever it is, the program only runs beside a folder that is served.
#[test]
fn a_program_is_never_started_beside_a_server_that_did_not_finish_its_setup() {
    let mut refused = 0;
    let mut served = 0;
    for most_files in 4..=16 {
        let folder = Scratch::new();
        fs::create_dir(folder.path("shared")).unwrap();
        fs::write(folder.path("shared/notes.txt"), "for the guest").unwrap();
        let socket = folder.path("share.sock");
        let mut program = Command::new("sh")
            .args(["-c", "ulimit -S -n \"$1\"; shift; exec \"$@\"", "sh", &most_files.to_string()])
            .arg(env!("CARGO_BIN_EXE_guesthouse-share"))
            .arg("--socket")
            .arg(&socket)
            .args(["--", "sh", "-c", "echo started; exec cat"])
            .env("SHARE", folder.path("shared"))
            .env("SHARE_KEY", KEY)
            .env("SHARE_ACCESS", "read-write")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut said = [0; 64];
        if program.stdout.as_mut().unwrap().read(&mut said).unwrap() == 0 {
            assert!(!program.wait().unwrap().success());
            refused += 1;
            continue;
        }
        let answer = get(&socket, &format!("/{KEY}/notes.txt"));
        assert!(answer.ends_with("for the guest"), "with {most_files} files: {answer}");
        served += 1;
        program.kill().unwrap();
        program.wait().unwrap();
    }
    assert!(refused > 0 && served > 0, "{refused} refused, {served} served");
}

#[test]
fn a_folder_that_can_not_be_served_starts_nothing() {
    let folder = Scratch::new();
    let ran = Command::new(env!("CARGO_BIN_EXE_guesthouse-share"))
        .arg("--socket")
        .arg(folder.path("share.sock"))
        .args(["--", "echo", "started"])
        .env("SHARE", folder.path("no-such-folder"))
        .env("SHARE_KEY", KEY)
        .env("SHARE_ACCESS", "read-write")
        .output()
        .unwrap();
    assert!(!ran.status.success() && ran.stdout.is_empty());
    assert!(String::from_utf8_lossy(&ran.stderr).contains("not served"));
}
