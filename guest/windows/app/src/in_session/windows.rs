//! `in-session` in a guest: the service's control pipe, the keys' files, and who listens on a port.

use super::{Verb, World};
use crate::broker::windows::rendezvous::control_pipe;
use crate::broker::{MOST_ANSWER, SYSTEM_SID};
use crate::helper::pipe_path;
use crate::helper::windows::pipe::SessionPipe;
use crate::viewer::windows::nonce;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, LocalFree, NO_ERROR, WAIT_TIMEOUT};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

/// Words or input it doesn't take.
const NOT_TAKEN: i32 = 64;
/// The longest input: a script of the host's.
const MOST_INPUT: usize = 8 << 20;
/// The rules of the keys' folder: SYSTEM and administrators, and nobody else.
const KEYS_RULES: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// How often the list of listeners is asked for with more room, as it can grow in between.
const TABLE_TRIES: u32 = 5;

/// Does what the words after `in-session` ask; the exit code.
pub fn run(args: &[String]) -> i32 {
    let mut guest = Guest { begun: Instant::now() };
    let Some(verb) = Verb::parse(args) else { return NOT_TAKEN };
    let input = if verb.takes_input() { read_input(io::stdin()) } else { Some(String::new()) };
    let Some(said) = input.and_then(|input| verb.perform(&input, &mut guest)) else { return NOT_TAKEN };
    let mut output = io::stdout();
    match output.write_all(said.as_bytes()).and_then(|()| output.flush()) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

fn read_input(input: impl Read) -> Option<String> {
    let mut bytes = Vec::new();
    input.take(MOST_INPUT as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MOST_INPUT { None } else { String::from_utf8(bytes).ok() }
}

struct Guest {
    begun: Instant,
}

impl World for Guest {
    /// The thread is left behind when the time is up, and ends with this program: whatever hangs on the
    /// pipe doesn't hold up the agent.
    fn ask(&mut self, line: &str, within: Duration) -> Option<String> {
        let (give, answer) = channel();
        let line = line.to_owned();
        thread::Builder::new().spawn(move || give.send(ask_service(&line, within))).ok()?;
        answer.recv_timeout(within).ok()?
    }

    fn new_key(&mut self) -> Option<String> {
        nonce()
    }

    fn keep_key(&mut self, name: &str, key: &str) -> Result<(), String> {
        keep(&keys_folder(), name, key).map_err(|why| why.to_string())
    }

    fn forget_key(&mut self, name: &str) {
        let _ = fs::remove_file(key_file(&keys_folder(), name));
    }

    fn script(&self, name: &str) -> String {
        let file = known_folder("ProgramFiles", r"C:\Program Files").join(format!("{name}.ps1"));
        file.to_string_lossy().into_owned()
    }

    fn listens(&mut self, process: u32, port: u16) -> bool {
        listeners().is_some_and(|all| all.contains(&(process, port)))
    }

    fn runs(&mut self, process: u32) -> bool {
        runs(process)
    }

    fn spent(&self) -> Duration {
        self.begun.elapsed()
    }

    fn pause(&mut self, time: Duration) {
        thread::sleep(time);
    }
}

/// Guesthouse's folder in one of Windows' own.
fn known_folder(variable: &str, usual: &str) -> PathBuf {
    std::env::var_os(variable).map_or_else(|| usual.into(), PathBuf::from).join("Guesthouse")
}

/// One request on the service's control pipe. The pipe is opened only when SYSTEM owns it, as a line may
/// have a key in it.
fn ask_service(line: &str, within: Duration) -> Option<String> {
    let pipe = SessionPipe::open_within(&pipe_path(&control_pipe()?)?, SYSTEM_SID, within)?;
    if !pipe.send(line) {
        return None;
    }
    let mut answer = Vec::new();
    let mut piece = vec![0; 64 << 10];
    loop {
        let read = pipe.read(&mut piece).ok()?;
        if read == 0 {
            break;
        }
        answer.extend_from_slice(&piece[..read]);
        if answer.len() > 2 * MOST_ANSWER {
            return None;
        }
    }
    let answer = String::from_utf8(answer).ok()?;
    let answer = answer.strip_suffix('\n').unwrap_or(&answer);
    (!answer.is_empty()).then(|| answer.to_owned())
}

fn keys_folder() -> PathBuf {
    known_folder("ProgramData", r"C:\ProgramData").join("keys")
}

fn key_file(folder: &Path, name: &str) -> PathBuf {
    folder.join(format!("{name}.key"))
}

/// Writes the key to a new file, which has the folder's rules, and leaves no part of one.
fn keep(folder: &Path, name: &str, key: &str) -> io::Result<()> {
    make_private(folder)?;
    let path = key_file(folder, name);
    match fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut file| file.write_all(key.as_bytes()));
    if written.is_err() {
        let _ = fs::remove_file(&path);
    }
    written
}

/// Makes the folder with its rules in one step, so there is no moment in which others may open it. One
/// that is there keeps its own.
fn make_private(folder: &Path) -> io::Result<()> {
    let (path, rules) = (wide(folder.as_os_str()), wide(OsStr::new(KEYS_RULES)));
    let mut descriptor = null_mut();
    // SAFETY: the text ends in a NUL. Windows allocates the descriptor, which is freed below.
    let is_read = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            rules.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    };
    if is_read == 0 {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: the path ends in a NUL, and the attributes and their descriptor outlive the call.
    let is_made = unsafe { CreateDirectoryW(path.as_ptr(), &attributes) };
    let made = if is_made == 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
    // SAFETY: Windows allocated it for us, and nothing uses it any more.
    unsafe { LocalFree(descriptor) };
    match made {
        Err(error) if error.kind() == ErrorKind::AlreadyExists && folder.is_dir() => Ok(()),
        other => other,
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// Each process that listens on a TCP port over IPv4, with the port. `None` when Windows gave no list.
fn listeners() -> Option<Vec<(u32, u16)>> {
    let mut size = 0;
    let mut table: Vec<u32> = Vec::new();
    for _ in 0..TABLE_TRIES {
        let room = if table.is_empty() { null_mut() } else { table.as_mut_ptr().cast() };
        // SAFETY: the table has room for the size given, and Windows says there what it needs.
        let said = unsafe {
            GetExtendedTcpTable(room, &mut size, 0, AF_INET.into(), TCP_TABLE_OWNER_PID_LISTENER, 0)
        };
        match said {
            NO_ERROR if !table.is_empty() => return Some(rows(&table)),
            NO_ERROR | ERROR_INSUFFICIENT_BUFFER => {
                // Some more than it needs now, as it may be longer at the next try.
                size += 1024;
                table = vec![0; size.div_ceil(4) as usize];
            }
            _ => return None,
        }
    }
    None
}

/// The table is the number of rows and then the rows, all of 32-bit numbers.
fn rows(table: &[u32]) -> Vec<(u32, u16)> {
    const ROW: usize = size_of::<MIB_TCPROW_OWNER_PID>() / 4;
    let count = table[0] as usize;
    let (rows, _) = table[1..].as_chunks::<ROW>();
    let rows = rows.iter().take(count).map(|row| {
        // SAFETY: a row is this many numbers of 32 bits, and any value is good for each of them.
        let row: MIB_TCPROW_OWNER_PID = unsafe { std::ptr::read_unaligned(row.as_ptr().cast()) };
        // The port is in the low half, in the network's order.
        (row.dwOwningPid, u16::from_be(row.dwLocalPort as u16))
    });
    rows.collect()
}

fn runs(process: u32) -> bool {
    // SAFETY: no pointer is given.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, process) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: the handle was just given to us, and nothing else closes it.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: the handle is open.
    unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};
    use std::process::{Command, Stdio};

    #[test]
    fn a_listener_is_known_by_its_process_and_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let own = std::process::id();
        assert!(listeners().unwrap().contains(&(own, port)));
        assert!(!listeners().unwrap().contains(&(own + 1, port)));
        drop(listener);
        assert!(!listeners().unwrap().contains(&(own, port)));
    }

    #[test]
    fn a_process_runs_until_it_ends() {
        let mut process = Command::new("cmd.exe").arg("/q").stdin(Stdio::piped()).spawn().unwrap();
        assert!(runs(process.id()));
        drop(process.stdin.take());
        process.wait().unwrap();
        assert!(!runs(process.id()), "its handle is still open here");
    }

    #[test]
    fn a_key_is_a_new_file_each_time() {
        let folder = std::env::temp_dir().join(format!("guesthouse-keys-{}", std::process::id()));
        keep(&folder, "files", "a longer one").unwrap();
        keep(&folder, "files", "key").unwrap();
        assert_eq!(fs::read_to_string(folder.join("files.key")).unwrap(), "key");
        fs::remove_dir_all(&folder).unwrap();
        assert!(keep(&folder.join("no parent"), "files", "key").is_err());
    }

    #[test]
    fn the_input_has_a_limit() {
        assert_eq!(read_input("é".as_bytes()).as_deref(), Some("é"));
        assert_eq!(read_input(io::repeat(b'a')), None);
        assert_eq!(read_input(&[0xff][..]), None);
    }
}
