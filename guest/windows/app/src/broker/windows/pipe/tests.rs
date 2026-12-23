//! A client here is a file opened as a helper opens it, in this same process.

use super::super::super::lines::{Lines, NoLine};
use super::super::rendezvous::Names;
use super::super::who::{Token, account_name};
use super::*;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;

/// The session pipe's own rules with everyone in place of the signed-in users, as only SYSTEM can
/// make a pipe that is SYSTEM's.
const AS_A_USER: &str = "D:P(A;;0x12008b;;;WD)";
/// All that a helper may ask for: to read and write data and attributes, and to wait.
const HELPERS_ACCESS: u32 = 0x0012_0083;
/// Identification, so the service may learn who it is and not act as it.
const IDENTIFICATION: u32 = 0x0001_0000;
const LONG: Duration = Duration::from_secs(20);

fn soon() -> Instant {
    Instant::now() + LONG
}

fn open(name: &str, access: u32) -> Result<File> {
    let mut options = OpenOptions::new();
    options.access_mode(access).security_qos_flags(IDENTIFICATION);
    options.open(format!(r"\\.\pipe\{name}"))
}

fn connected() -> (Pipe, File) {
    let name = Names::new().unwrap().session;
    let pipe = Pipe::create(&name, AS_A_USER, true).unwrap();
    let client = open(&name, HELPERS_ACCESS).unwrap();
    assert!(pipe.wait_for_client(&Event::new().unwrap()).unwrap(), "one that came before the wait");
    (pipe, client)
}

#[test]
fn a_name_that_is_taken_is_not_shared() {
    let name = Names::new().unwrap().session;
    let _pipe = Pipe::create(&name, AS_A_USER, true).unwrap();
    assert!(Pipe::create(&name, AS_A_USER, true).is_err());
    assert!(Pipe::create(&name, AS_A_USER, false).is_err(), "a user has no right to an instance");
}

#[test]
fn a_client_gets_no_more_than_a_helper_needs() {
    let name = Names::new().unwrap().session;
    let _pipe = Pipe::create(&name, AS_A_USER, true).unwrap();
    const GENERIC_WRITE: u32 = 0x4000_0000;
    assert!(open(&name, HELPERS_ACCESS | GENERIC_WRITE).is_err(), "it has the right to append in it");
    assert!(open(&name, HELPERS_ACCESS).is_ok());
}

#[test]
fn a_line_goes_both_ways_and_says_whose_it_is() {
    let (pipe, mut client) = connected();
    client.write_all(b"hello first\r\ndone 1").unwrap();
    let mut lines = Lines::new(256);
    assert_eq!(lines.next(&pipe, Some(soon())).as_deref(), Ok("hello first"));

    let sid = Token::of_client(&pipe).unwrap().account().unwrap();
    assert!(sid.starts_with("S-1-5-"), "{sid}");
    assert_ne!(account_name(&sid), sid, "this test's account has a name");
    assert!(pipe.client_session().is_ok());

    // More than the pipe holds, so it goes out only as it is read.
    let long = "x".repeat(300_000);
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| pipe.send(&long, soon()));
        let mut read = vec![0; long.len() + 1];
        client.read_exact(&mut read).unwrap();
        assert!(read.starts_with(b"xxx") && read.ends_with(b"x\n"));
        assert_eq!(sent.join().unwrap(), Sent::Whole);
    });
    drop(client);
    assert_eq!(lines.next(&pipe, Some(soon())), Err(NoLine::Gone));
}

#[test]
fn a_read_ends_at_its_deadline() {
    let (pipe, _client) = connected();
    let since = Instant::now();
    let read = pipe.read(&mut [0; 16], Some(since + Duration::from_millis(100)));
    assert_eq!(read.unwrap_err().kind(), ErrorKind::TimedOut);
    assert!(since.elapsed() < LONG / 2);
    assert_eq!(pipe.send("late", Instant::now()), Sent::Late);
}

#[test]
fn a_close_on_another_thread_ends_a_read_and_a_wait() {
    let (pipe, _client) = connected();
    std::thread::scope(|scope| {
        let reading = scope.spawn(|| Lines::new(16).next(&pipe, None));
        std::thread::sleep(Duration::from_millis(100));
        pipe.close();
        assert_eq!(reading.join().unwrap(), Err(NoLine::Gone));
    });
    assert_eq!(pipe.send("quit 1", soon()), Sent::Gone);

    let waiting = Pipe::create(&Names::new().unwrap().session, AS_A_USER, true).unwrap();
    let stop = Event::new().unwrap();
    std::thread::scope(|scope| {
        let wait = scope.spawn(|| waiting.wait_for_client(&stop));
        std::thread::sleep(Duration::from_millis(100));
        stop.set();
        assert!(!wait.join().unwrap().unwrap());
    });
}

#[test]
fn a_client_has_its_answer_before_the_pipe_closes_or_is_cut_off() {
    let (pipe, mut client) = connected();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            assert_eq!(pipe.send("sessions", soon()), Sent::Whole);
            pipe.let_read(LONG);
        });
        std::thread::sleep(Duration::from_millis(100));
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"sessions\n");
    });

    // One that never reads.
    let (pipe, _client) = connected();
    assert_eq!(pipe.send("sessions", soon()), Sent::Whole);
    let since = Instant::now();
    pipe.let_read(Duration::from_millis(100));
    assert!(since.elapsed() < LONG / 2);
}
