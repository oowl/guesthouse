use super::pipe::tests::Server;
use super::*;
use crate::broker::{decode, encode};
use guesthouse_basics::capped_line::read_capped_line;
use std::io::{BufReader, Read, Write};

#[test]
fn a_session_has_one_of_an_account() {
    let name = format!("test-{}", std::process::id());
    let first = one_a_session(&name).unwrap().expect("nobody has it");
    assert_eq!(one_a_session(&name), Ok(None));
    let other = one_a_session(&format!("{name}-other")).unwrap().expect("another name is free");
    // SAFETY: both are open, and closed once.
    unsafe {
        CloseHandle(first);
        CloseHandle(other);
    }
    let again = one_a_session(&name).unwrap().expect("free again once it is closed");
    // SAFETY: as above.
    unsafe { CloseHandle(again) };
}

#[test]
fn words_after_the_name_are_refused() {
    assert_eq!(run(&["now".to_owned()]), 64);
}

#[test]
fn the_account_is_a_sid() {
    assert!(own_account().unwrap().starts_with("S-1-5-"));
}

/// The service's end, with what it says and hears.
struct Service<'a>(BufReader<&'a std::fs::File>);

impl Service<'_> {
    fn says(&mut self, line: &str) {
        self.0.get_mut().write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    /// The next answer's ID, code and output.
    fn hears(&mut self) -> (String, i32, String) {
        let line = read_capped_line(&mut self.0, 1 << 20).unwrap().unwrap();
        let words: Vec<&str> = line.split(' ').collect();
        let ["done", id, code, output] = words[..] else { panic!("{line}") };
        (id.to_owned(), code.parse().unwrap(), decode(output).unwrap())
    }
}

#[test]
fn the_services_lines_are_done_until_it_quits() {
    let server = Server::new();
    let pipe = Arc::new(server.client());
    let programs = Arc::new(Programs::new());
    let serving = thread::spawn(move || serve(&pipe, &programs) == Ended::Quit);
    let mut service = Service(BufReader::new(&server.end));
    let script = |script: &str| encode(&format!("-NoProfile -NonInteractive -Command \"{script}\""));
    let heard = |id: &str, code, said: &str| (id.to_owned(), code, said.to_owned());

    service.says("no answer to this?");
    assert_eq!(service.hears(), heard("answer", -1, "not understood"));
    service.says("alone");
    service.says(&format!("run 7 60000 {} -\r", script("'one'; exit 5")));
    assert_eq!(service.hears(), heard("7", 5, "one\r\n"));

    // A long one doesn't hold up the next, and what was started is ended by its name.
    service.says(&format!("run 8 4000 {} -", script("Start-Sleep 60")));
    service.says(&format!("start 9 slow {} {}", script("Start-Sleep 60"), encode("a key")));
    let (id, number, said) = service.hears();
    assert_eq!((id.as_str(), said.as_str()), ("9", "started"));
    assert!(number > 0);
    service.says("stop 10 slow 0");
    assert_eq!(service.hears(), heard("10", 0, "stopped"));
    service.says("stop 11 slow 0");
    assert_eq!(service.hears(), heard("11", 0, "not running"));
    assert_eq!(service.hears(), heard("8", -1, ""));

    service.says("quit 12");
    assert_eq!(service.hears(), heard("12", 0, "quitting"));
    assert!(serving.join().unwrap());
    let mut rest = Vec::new();
    service.0.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"");
}

#[test]
fn a_service_that_goes_is_looked_for_again() {
    let server = Server::new();
    let pipe = Arc::new(server.client());
    let other = pipe.clone();
    let programs = Arc::new(Programs::new());
    let serving = thread::spawn(move || serve(&pipe, &programs) == Ended::Gone);
    drop(server);
    assert!(serving.join().unwrap());
    assert!(!other.send("done 1 0 "), "an answer that came too late has nowhere to go");
}
