//! The agent in a guest: whether it may run here at all, and what it runs with.

use super::door::{Door, End, LINE_TIME};
use super::shell::Shell;
use super::{Options, Token, Watched};
use crate::controller;
use crate::viewer::windows::nonce;
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

/// How the agent ends. The service, which starts it again, tells them apart.
const PROGRAM_CHANGED: i32 = 0;
const CANT_LISTEN: i32 = 1;
const NO_TOKEN: i32 = 2;
const NO_CONTROLLER: i32 = 3;

/// One look at Windows' list of devices can fail, early in a start for one.
const CONTROLLER_LOOKS: u32 = 5;
const BETWEEN_LOOKS: Duration = Duration::from_secs(2);

/// Runs the agent until its program is another; the exit code. On a PC that starts the same Windows
/// nothing of ours may listen, so the controller comes first. The port comes last, as to the hand-over
/// an agent that listens is one that works.
pub fn run(options: &Options) -> i32 {
    if !options.any_machine && !has_controller() {
        eprintln!("this is no VM of Guesthouse's: its serial controller is not there");
        return NO_CONTROLLER;
    }
    let Some(token) = Token::read(&options.token_file) else {
        eprintln!("there is no token in {}", options.token_file.display());
        return NO_TOKEN;
    };
    let Ok(own) = std::env::current_exe() else {
        eprintln!("the file of this program was not found");
        return CANT_LISTEN;
    };
    let mut watched = options.restart_on_change.then(|| Watched::new(&own));
    let door = TcpListener::bind((options.listen_address, options.port))
        .and_then(|listener| Door::open(listener, options.host_address, token, LINE_TIME));
    let door = match door {
        Ok(door) => door,
        Err(why) => {
            eprintln!("the agent can't listen on port {}: {why}", options.port);
            return CANT_LISTEN;
        }
    };
    let folder = own.parent().unwrap_or(Path::new(r"C:\")).to_owned();
    let mut shell = Shell::new(powershell(), folder, nonce);
    let end = door.serve(|script| shell.run(script), || watched.as_mut().is_some_and(Watched::has_changed));
    shell.end();
    match end {
        End::Changed => PROGRAM_CHANGED,
        End::NoListener => CANT_LISTEN,
    }
}

fn has_controller() -> bool {
    (0..CONTROLLER_LOOKS).any(|look| {
        if look > 0 {
            thread::sleep(BETWEEN_LOOKS);
        }
        controller::here() == Some(true)
    })
}

/// Windows' own PowerShell by its whole path: SYSTEM is not to run what somebody put in the way of a
/// search.
fn powershell() -> PathBuf {
    let windows = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// Keeps a connection from the programs that are started while it is open. Windows gives an accepted one
/// to all of them, and they would hold it open after the agent has closed it.
pub fn keep_from_children(stream: &TcpStream) {
    // SAFETY: the socket is open for as long as the stream is borrowed.
    unsafe { SetHandleInformation(stream.as_raw_socket() as _, HANDLE_FLAG_INHERIT, 0) };
}
