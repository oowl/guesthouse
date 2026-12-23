use super::super::{own_account, wide};
use super::*;
use guesthouse_basics::capped_line::read_capped_line;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};

const LONG: Duration = Duration::from_secs(10);

/// The other end of a pipe of the test's own, which has one instance and is the tester's.
pub(in crate::helper::windows) struct Server {
    pub path: String,
    pub owner: String,
    pub end: File,
}

impl Server {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = format!(r"\\.\pipe\GuesthouseTest-{}-{number}", std::process::id());
        let owner = own_account().unwrap();
        let (name, rules) = (wide(&path), wide(&format!("O:{owner}D:P(A;;GA;;;{owner})")));
        let mut descriptor = null_mut();
        // SAFETY: the texts end with a nul, the rules live until after the pipe is made, and its handle
        // is the file's to close.
        let end = unsafe {
            let made = ConvertStringSecurityDescriptorToSecurityDescriptorW(
                rules.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            );
            assert_ne!(made, 0, "{}", io::Error::last_os_error());
            let security = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let pipe = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                &security,
            );
            assert_ne!(pipe, INVALID_HANDLE_VALUE, "{}", io::Error::last_os_error());
            LocalFree(descriptor);
            File::from_raw_handle(pipe)
        };
        Server { path, owner, end }
    }

    pub fn client(&self) -> SessionPipe {
        SessionPipe::open(&self.path, &self.owner).expect("the test's own pipe")
    }

    /// Lets the client go that is there, and waits for the next.
    fn next_client(&self) {
        // SAFETY: the handle is open. One that has connected already is an error that is none.
        unsafe {
            DisconnectNamedPipe(self.end.as_raw_handle());
            ConnectNamedPipe(self.end.as_raw_handle(), null_mut());
        }
    }
}

#[test]
fn a_pipe_that_is_not_there_is_said_at_once() {
    let clock = Instant::now();
    assert!(SessionPipe::open_within(r"\\.\pipe\GuesthouseTest-none", "S-1-5-18", LONG).is_none());
    assert!(clock.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_pipe_of_another_owner_is_told_nothing() {
    let mut server = Server::new();
    // Windows' local service account, which nobody runs these tests as.
    assert!(SessionPipe::open(&server.path, "S-1-5-19").is_none());
    let mut said = Vec::new();
    server.end.read_to_end(&mut said).unwrap();
    assert_eq!(said, b"");
}

#[test]
fn a_line_goes_out_while_a_read_waits() {
    let mut server = Server::new();
    let pipe = Arc::new(server.client());
    let reading = pipe.clone();
    let reader = thread::spawn(move || {
        let mut buffer = [0; 100];
        let count = reading.read(&mut buffer).unwrap();
        (buffer[..count].to_vec(), reading.read(&mut buffer).unwrap())
    });
    thread::sleep(Duration::from_millis(200));
    assert!(pipe.send("hello first"));
    let mut said = [0; 12];
    server.end.read_exact(&mut said).unwrap();
    assert_eq!(&said, b"hello first\n");
    server.end.write_all(b"quit 1\n").unwrap();
    thread::sleep(Duration::from_millis(200));
    // The other end goes, which is the end of what there is to read.
    drop(server);
    assert_eq!(reader.join().unwrap(), (b"quit 1\n".to_vec(), 0));
    assert!(!pipe.send("anyone"));
}

/// Lines longer than the pipe holds, from two threads.
#[test]
fn long_lines_go_whole_and_do_not_mix() {
    let server = Server::new();
    let pipe = Arc::new(server.client());
    let senders: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|letter| {
            let (pipe, line) = (pipe.clone(), letter.repeat(200_000));
            thread::spawn(move || (0..3).all(|_| pipe.send(&line)))
        })
        .collect();
    let mut lines = BufReader::new(&server.end);
    for _ in 0..6 {
        let line = read_capped_line(&mut lines, 300_000).unwrap().unwrap();
        assert_eq!(line.len(), 200_000);
        assert!(line.bytes().all(|byte| byte == line.as_bytes()[0]));
    }
    assert!(senders.into_iter().all(|sender| sender.join().unwrap()));
}

#[test]
fn closing_ends_a_read_and_a_write_that_wait() {
    let server = Server::new();
    let pipe = Arc::new(server.client());
    let (reading, writing) = (pipe.clone(), pipe.clone());
    let reader = thread::spawn(move || reading.read(&mut [0; 10]).is_err());
    // Nobody reads this, and the pipe doesn't hold it.
    let writer = thread::spawn(move || writing.send(&"x".repeat(1 << 20)));
    thread::sleep(Duration::from_millis(300));
    assert!(!reader.is_finished() && !writer.is_finished());
    let clock = Instant::now();
    pipe.close();
    assert!(reader.join().unwrap());
    assert!(!writer.join().unwrap());
    assert!(clock.elapsed() < Duration::from_secs(5));
    pipe.close();
    assert!(!pipe.send("more"));
    assert!(pipe.read(&mut [0; 10]).is_err());
}

#[test]
fn a_busy_pipe_is_waited_for_and_no_longer_than_said() {
    let server = Server::new();
    let first = server.client();
    let clock = Instant::now();
    assert!(SessionPipe::open_within(&server.path, &server.owner, Duration::from_millis(400)).is_none());
    let took = clock.elapsed();
    assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(5), "{took:?}");

    let (path, owner) = (server.path.clone(), server.owner.clone());
    let second = thread::spawn(move || SessionPipe::open_within(&path, &owner, LONG).is_some());
    thread::sleep(Duration::from_millis(200));
    drop(first);
    server.next_client();
    assert!(second.join().unwrap());
}
