//! The agent as the host meets it: the program itself on a port of this PC, with Windows PowerShell.
//! Only on Windows, where CI runs it; src/agent/tests.rs has what needs no Windows.
#![cfg(windows)]

use guesthouse_basics::text::base64_encode;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const PROGRAM: &str = "guesthouse-guest.exe";
/// PowerShell's first start on a busy PC.
const PATIENCE: Duration = Duration::from_secs(60);

/// A copy of the program running as the agent in a folder of the test's own.
struct Agent {
    folder: PathBuf,
    address: SocketAddr,
    process: Child,
}

impl Agent {
    fn start(more: &[&str]) -> Self {
        Self::start_as(PROGRAM, more)
    }

    fn start_as(name: &str, more: &[&str]) -> Self {
        let folder = folder();
        fs::copy(env!("CARGO_BIN_EXE_guesthouse-guest"), folder.join(name)).unwrap();
        fs::write(folder.join("token.txt"), format!("\u{feff}{TOKEN}\r\n")).unwrap();
        let port = free_port();
        let process = command(&folder, name, port).args(more).spawn().unwrap();
        let agent = Self { folder, address: (Ipv4Addr::LOCALHOST, port).into(), process };
        let until = Instant::now() + PATIENCE;
        while TcpStream::connect(agent.address).is_err() {
            assert!(Instant::now() < until, "it doesn't listen");
            sleep(Duration::from_millis(50));
        }
        agent
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream
    }

    /// The answer to a script. A connection that is reset has none.
    fn ask(&self, token: &str, script: &str) -> String {
        let mut stream = self.connect();
        let _ = stream.write_all(format!("{token} {}\n", base64_encode(script.as_bytes())).as_bytes());
        let mut said = Vec::new();
        let _ = stream.read_to_end(&mut said);
        String::from_utf8(said).unwrap()
    }

    fn code(&mut self, within: Duration) -> Option<i32> {
        ended(&mut self.process, within)
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        // Its PowerShell, which ends a moment later, has the folder open.
        for _ in 0..50 {
            if fs::remove_dir_all(&self.folder).is_ok() {
                break;
            }
            sleep(Duration::from_millis(100));
        }
    }
}

fn folder() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name =
        format!("guesthouse-agent-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let folder = std::env::temp_dir().join(name);
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port()
}

fn command(folder: &Path, name: &str, port: u16) -> Command {
    let mut command = Command::new(folder.join(name));
    command
        .args(["agent", "--any-machine", "--listen-address", "127.0.0.1", "--host-address", "127.0.0.1"])
        .args(["--port", &port.to_string(), "--token-file"])
        .arg(folder.join("token.txt"));
    command
}

fn ended(process: &mut Child, within: Duration) -> Option<i32> {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if let Some(status) = process.try_wait().unwrap() {
            return status.code();
        }
        sleep(Duration::from_millis(50));
    }
    None
}

#[test]
fn the_right_token_runs_a_script_and_a_wrong_one_nothing() {
    let agent = Agent::start(&[]);
    assert_eq!(agent.ask(TOKEN, "'é ✓'; Write-Host 'noise'; [Console]::Write('noise')"), "é ✓\r\n");
    let file = agent.folder.join("ran");
    let script = format!("Set-Content -LiteralPath '{}' 1; 'ran'", file.display());
    assert_eq!(agent.ask(&TOKEN.replace('f', "e"), &script), "");
    assert_eq!(agent.ask("", &script), "");
    assert!(!file.exists());
    assert_eq!(agent.ask(TOKEN, "'before'; throw 'broke'"), "ERROR: broke");
    let wide = agent.ask(TOKEN, "'x' * 300");
    assert_eq!(wide.lines().map(str::len).collect::<Vec<_>>(), [300], "text comes as it is");
}

#[test]
fn a_caller_that_is_not_the_host_gets_nothing() {
    let agent = Agent::start(&["--host-address", "127.0.0.2"]);
    assert_eq!(agent.ask(TOKEN, "'said'"), "");
}

#[test]
fn a_script_can_change_the_token() {
    let agent = Agent::start(&[]);
    let file = agent.folder.join("token.txt");
    let change = format!("Set-Content -LiteralPath '{}' -Value 'new'; 'changed'", file.display());
    assert_eq!(agent.ask(TOKEN, &change), "changed\r\n");
    assert_eq!(agent.ask("new", "'up'"), "up\r\n");
    assert_eq!(agent.ask(TOKEN, "'up'"), "");
}

#[test]
fn silent_callers_hold_up_nobody() {
    let agent = Agent::start(&[]);
    assert_eq!(agent.ask(TOKEN, "'here'"), "here\r\n");
    let _silent: Vec<TcpStream> = (0..3).map(|_| agent.connect()).collect();
    let begun = Instant::now();
    assert_eq!(agent.ask(TOKEN, "'here'"), "here\r\n");
    assert!(begun.elapsed() < Duration::from_secs(5), "{:?}", begun.elapsed());
}

#[test]
fn a_long_script_comes_whole() {
    let agent = Agent::start(&[]);
    let long = "é".repeat(3 << 19);
    let script = format!("$text = '{long}'; \"$($text.Length) $($text[-1] -ceq [char]0xe9)\"");
    assert_eq!(agent.ask(TOKEN, &script), format!("{} True\r\n", 3 << 19));
}

#[test]
fn one_powershell_runs_the_scripts_until_one_ends_it() {
    let agent = Agent::start(&[]);
    let first = agent.ask(TOKEN, "$PID");
    assert!(first.trim().parse::<u32>().is_ok(), "{first:?}");
    assert_eq!(agent.ask(TOKEN, "$PID"), first);
    assert_eq!(agent.ask(TOKEN, "'lost'; exit"), "");
    let second = agent.ask(TOKEN, "$PID");
    assert!(second != first && second.trim().parse::<u32>().is_ok(), "{second:?}");
}

/// A connection the agent has closed is over, also with a program still running that was started while it
/// was open.
#[test]
fn a_program_left_running_holds_no_connection() {
    let agent = Agent::start(&[]);
    let begun = Instant::now();
    let script = "$null = Start-Process ping.exe '-n 30 127.0.0.1' -NoNewWindow; 'started'";
    assert_eq!(agent.ask(TOKEN, script), "started\r\n");
    assert_eq!(agent.ask(TOKEN, "exit"), "");
    assert_eq!(agent.ask(TOKEN, "'next'"), "next\r\n");
    assert!(begun.elapsed() < Duration::from_secs(25), "{:?}", begun.elapsed());
}

/// As guest-tools.ps1 changes the program: a running file can be renamed and not written to.
fn change_program(agent: &Agent) {
    let program = agent.folder.join(PROGRAM);
    fs::rename(&program, agent.folder.join("old.exe")).unwrap();
    let mut bytes = fs::read(env!("CARGO_BIN_EXE_guesthouse-guest")).unwrap();
    bytes.push(0);
    fs::write(&program, bytes).unwrap();
}

#[test]
fn it_ends_for_a_new_program_and_takes_its_powershell_along() {
    let mut agent = Agent::start(&["--restart-on-change"]);
    let process = agent.ask(TOKEN, "$PID");
    assert_eq!(agent.code(Duration::from_secs(3)), None);
    change_program(&agent);
    assert_eq!(agent.code(Duration::from_secs(20)), Some(0));
    let look = format!("[bool](Get-Process -Id {} -ErrorAction SilentlyContinue)", process.trim());
    let said = Command::new("powershell.exe").args(["-NoProfile", "-Command", &look]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&said.stdout).trim(), "False");
}

#[test]
fn without_the_word_it_goes_on_with_a_new_program_there() {
    let mut agent = Agent::start(&[]);
    change_program(&agent);
    assert_eq!(agent.code(Duration::from_secs(4)), None);
    assert_eq!(agent.ask(TOKEN, "'here'"), "here\r\n");
}

#[test]
fn the_services_copy_gives_way_once_the_program_is_there() {
    let mut agent = Agent::start_as("guesthouse-agent-0123456789ab.exe", &["--restart-on-change"]);
    assert_eq!(agent.ask(TOKEN, "'here'"), "here\r\n");
    assert_eq!(agent.code(Duration::from_secs(3)), None);
    fs::copy(env!("CARGO_BIN_EXE_guesthouse-guest"), agent.folder.join(PROGRAM)).unwrap();
    assert_eq!(agent.code(Duration::from_secs(20)), Some(0));
}

#[test]
fn it_does_not_start_without_what_it_needs() {
    let folder = folder();
    fs::copy(env!("CARGO_BIN_EXE_guesthouse-guest"), folder.join(PROGRAM)).unwrap();
    let code = |command: &mut Command| ended(&mut command.spawn().unwrap(), PATIENCE);
    fs::write(folder.join("token.txt"), "\r\n").unwrap();
    assert_eq!(code(&mut command(&folder, PROGRAM, free_port())), Some(2));
    fs::write(folder.join("token.txt"), TOKEN).unwrap();
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    assert_eq!(code(&mut command(&folder, PROGRAM, taken.local_addr().unwrap().port())), Some(1));
    assert_eq!(code(command(&folder, PROGRAM, free_port()).arg("--no-such-word")), Some(64));
    let _ = fs::remove_dir_all(&folder);
}

#[test]
fn half_a_line_is_no_request() {
    let agent = Agent::start(&[]);
    let mut stream = agent.connect();
    stream.write_all(format!("{TOKEN} {}", base64_encode(b"'said'")).as_bytes()).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut said = Vec::new();
    let _ = stream.read_to_end(&mut said);
    assert!(said.is_empty());
}
