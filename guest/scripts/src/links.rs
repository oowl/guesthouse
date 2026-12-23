//! helper-link.ps1 and the two scripts the host sends to ask a viewer's helper, over a stand-in for the
//! helper on a port of its own: what a caller learns, what it gives away, and when it stops waiting.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

const KEY: &str = "00112233445566778899aabbccddeeff";
const NONCE: &str = "0123456789abcdef0123456789abcdef";

/// HMAC-SHA256 in lower-case hex, as guest/windows/app/src/viewer.rs has it.
fn proof(key: &str, text: &str) -> String {
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(key.as_bytes());
    let hash = |pad: u8, text: &[u8]| {
        Sha256::new().chain_update(block.map(|byte| byte ^ pad)).chain_update(text).finalize()
    };
    hash(0x5c, &hash(0x36, text.as_bytes())).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What a caller sent, as far as it came.
#[derive(Debug, Default, PartialEq)]
struct Heard {
    /// Whether the caller's proof was right.
    proved: bool,
    request: String,
}

/// A helper with this key, which gives its answers one connection after the other. The answer goes out in
/// the same write as the proof, so a caller has to keep what follows a line.
#[allow(clippy::disallowed_methods)] // the lines are helper-link.ps1's, and a caller that never ends one fails the test
fn helper(key: &'static str, answers: &[&str]) -> (u16, Receiver<Heard>) {
    let answers: Vec<String> = answers.iter().map(|answer| (*answer).to_owned()).collect();
    serving(move |mut stream, heard, turn| {
        stream.write_all(format!("{NONCE}\r\n").as_bytes()).unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        let (theirs, given) = line.trim_end().split_once(' ').unwrap_or_default();
        heard.proved = given == proof(key, &format!("caller {NONCE} {theirs}"));
        let answer = answers.get(turn).cloned().unwrap_or_default();
        let ours = proof(key, &format!("helper {theirs} {NONCE}"));
        let _ = stream.write_all(format!("{ours}\n{answer}").as_bytes());
        let _ = lines.read_line(&mut heard.request);
    })
}

/// Serves each connection with `serve`, which is told how many came before.
fn serving(serve: impl Fn(TcpStream, &mut Heard, usize) + Send + 'static) -> (u16, Receiver<Heard>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tell, told) = channel();
    thread::spawn(move || {
        for (turn, stream) in listener.incoming().flatten().enumerate() {
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut heard = Heard::default();
            let connection = stream.try_clone().unwrap();
            serve(stream, &mut heard, turn);
            let is_wanted = tell.send(heard).is_ok();
            // On Windows a shell that another test starts now gets a copy of the connection, which breaks
            // off when that shell ends. So this ends it itself, and waits until the caller has it all.
            let _ = connection.shutdown(Shutdown::Write);
            let _ = std::io::copy(&mut &connection, &mut std::io::sink());
            if !is_wanted {
                return;
            }
        }
    });
    (port, told)
}

/// Connects with the key and says whether there is a link, and with one asks and says what came back.
fn asks(port: u16, milliseconds: u32, most: u32) -> Said {
    run(
        shell().unwrap(),
        &format!(
            "$ErrorActionPreference = 'Stop'\n[Console]::OutputEncoding = [Text.Encoding]::UTF8\n. {}
            $link = Connect-ViewerHelper {port} '{KEY}' {milliseconds}
            if (-not $link) {{ 'no link'; exit }}
            \"sent $(Send-HelperText $link \"get`n\")\"
            $rest = Read-HelperRest $link {most}
            if ($null -eq $rest) {{ \"nothing, connected $($link.Client.Connected)\" }} else {{ \"rest [$rest]\" }}
            $link.Client.Dispose()",
            quote(&guest_script("helper-link.ps1"))
        ),
    )
}

#[test]
fn both_ends_show_the_key_and_the_answer_comes_whole() {
    if shell().is_none() {
        return;
    }
    let long = "é".repeat(100_000);
    let (port, heard) = helper(KEY, &[&long, ""]);
    let said = asks(port, 10_000, 200_000);
    assert_eq!(said.lines(), ["sent True", &format!("rest [{long}]")], "{}", said.stderr);
    assert_eq!(heard.recv().unwrap(), Heard { proved: true, request: "get\n".into() });
    let said = asks(port, 10_000, 10);
    assert_eq!(said.lines(), ["sent True", "rest []"], "an empty answer is one{said}");
}

/// A program that took the port and has no key gets no request, only a proof that tells it nothing.
#[test]
fn a_program_without_the_key_gets_no_request() {
    if shell().is_none() {
        return;
    }
    let (port, heard) = helper("another key", &["fake"]);
    let said = asks(port, 10_000, 100);
    assert_eq!(said.lines(), ["no link"], "{said}");
    assert!(said.stderr.is_empty(), "{said}");
    assert_eq!(heard.recv().unwrap(), Heard::default());
}

#[test]
fn what_is_no_helper_is_left_at_once() {
    if shell().is_none() {
        return;
    }
    let upper = NONCE.to_uppercase();
    for line in
        [format!("{upper}\n"), format!("{NONCE}0\n"), format!("{NONCE}{}\n", " ".repeat(5000)), "\n".into()]
    {
        let (port, heard) = serving(move |mut stream, heard, _| {
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.read_to_string(&mut heard.request);
        });
        let said = asks(port, 10_000, 100);
        assert_eq!(said.lines(), ["no link"], "{said}");
        assert_eq!(heard.recv().unwrap(), Heard::default(), "nothing is sent to it");
    }
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
    let said = asks(closed, 10_000, 100);
    assert_eq!((said.lines(), said.stderr.is_empty()), (vec!["no link"], true), "{said}");
}

/// Bytes that keep coming don't make the wait longer, nor the answer larger than was allowed.
#[test]
fn a_slow_or_endless_answer_ends() {
    if shell().is_none() {
        return;
    }
    let (port, _heard) = serving(|mut stream, _, _| {
        while stream.write_all(b"0").is_ok() {
            thread::sleep(Duration::from_millis(100));
        }
    });
    let begun = Instant::now();
    assert_eq!(asks(port, 1500, 100).lines(), ["no link"]);
    assert!(begun.elapsed() < Duration::from_secs(12), "{:?}", begun.elapsed());
    let (port, _heard) = helper(KEY, &["x".repeat(101).as_str()]);
    let said = asks(port, 10_000, 100);
    assert_eq!(said.lines(), ["sent True", "nothing, connected False"], "{said}");
}

/// Runs one of the host's ask scripts among an older agent's names, in a guest with the real session.ps1
/// and helper-link.ps1, a key if any, and the helper on `port` in place of its own.
fn ask(script: &str, request: &str, key: Option<&str>, own_port: u16, port: u16, before: &str) -> Said {
    let guest = Scratch::new();
    let programs = guest.path("pf/Guesthouse");
    let keys = guest.path("pd/Guesthouse/keys");
    fs::create_dir_all(&programs).unwrap();
    fs::create_dir_all(&keys).unwrap();
    for name in ["session.ps1", "helper-link.ps1"] {
        fs::copy(guest_script(name), programs.join(name)).unwrap();
    }
    if let Some(key) = key {
        for name in ["clipboard.key", "window-size.key"] {
            fs::write(keys.join(name), format!("{key}\r\n")).unwrap();
        }
    }
    let text = fs::read_to_string(guest_script(script)).unwrap();
    let (at, of_ours) =
        (format!("Connect-ViewerHelper {own_port} "), format!("Connect-ViewerHelper {port} "));
    assert!(text.contains(&at), "{script}'s port");
    let text = text.replace(&at, &of_ours);
    let text = text.replace(r"'C:\Program Files\Guesthouse\", &format!("'{}/", programs.display()));
    let said = run(
        shell().unwrap(),
        &format!(
            "$env:ProgramFiles = {}\n$env:ProgramData = {}\n$client = 'the agent''s'\n$reader = $client\n{before}\n\
             $request = '{request}'\n{text}\nif ($client -ne 'the agent''s' -or $reader -ne $client) {{ 'changed' }}",
            quote(&guest.path("pf")),
            quote(&guest.path("pd"))
        ),
    );
    assert!(said.stderr.is_empty(), "{said}");
    said
}

#[test]
fn the_clipboard_is_asked_and_no_helper_is_no_answer() {
    if shell().is_none() {
        return;
    }
    let (port, heard) = helper(KEY, &["w7w=", ""]);
    let clipboard = |key| ask("clipboard-ask.ps1", "get", key, 8766, port, "");
    assert_eq!(clipboard(Some(KEY)).stdout.trim_end_matches(['\r', '\n']), "answer w7w=");
    assert_eq!(heard.recv().unwrap(), Heard { proved: true, request: "get\n".into() });
    assert_eq!(clipboard(Some(KEY)).stdout.trim_end_matches(['\r', '\n']), "answer ");
    assert_eq!(clipboard(None).stdout, "");
    assert_eq!(clipboard(Some("another key")).stdout, "");
}

/// In place of the class that gives the display driver a command: it says the command first.
const DRIVER: &str = "Add-Type -TypeDefinition 'namespace Guesthouse { public static class DisplayDriverCommandV1 { \
    public static string Send(string command) { System.Console.WriteLine(command); return \"sent\"; } } }'";

#[test]
fn a_size_windows_does_not_offer_goes_through_the_driver() {
    if shell().is_none() {
        return;
    }
    let size = |request: &str, answers: &[&str]| {
        let (port, heard) = helper(KEY, answers);
        let said = ask("window-size-ask.ps1", request, Some(KEY), 8768, port, DRIVER);
        let lines: Vec<String> =
            said.stdout.lines().map(|line| line.trim_end_matches('\r').to_owned()).collect();
        (lines, heard.try_iter().map(|heard| heard.request).collect::<Vec<_>>())
    };
    let hosts = "1920x1080x60,2560x1440x144";
    let request = format!("1700 900 144 {hosts}");
    let (said, heard) = size(&request, &["set 1700x900"]);
    assert_eq!((said, heard), (vec!["answer set 1700x900".into()], vec![format!("{request}\n")]));

    // With the size the screen has now as the one more.
    let list = format!("{hosts},1600x800x144,1700x900x144");
    let (said, heard) = size(&request, &[&format!("modes {list}"), "set 1700x900"]);
    assert_eq!(said, [format!("SETMODES {list}"), "answer set 1700x900".into()]);
    assert_eq!(heard, [format!("{request}\n"), format!("{request} listed\n")]);
    // The host knew no list.
    let (said, _) = size("1700 900 144 ", &["modes 1700x900x144", "not listed"]);
    assert_eq!(said, ["SETMODES 1700x900x144", "answer not listed"]);

    for list in [
        hosts.to_owned(),
        format!("{hosts},1700x900x144,1600x800x144,1500x700x144"),
        format!("{hosts},1700x900x144,{hosts}"),
        format!("{hosts},1700x900x144,1600x800"),
        format!("{hosts},1700x900x144,1x1x1"),
        format!("{hosts},1700x900x144, 1600x800x144"),
        format!("{hosts},1700x900x144,"),
        format!("{hosts},1700x900x144\nRELOAD_DRIVER"),
        format!("{hosts},1700x900x144,\u{0661}\u{0661}\u{0661}x\u{0661}\u{0661}\u{0661}x60"),
        String::new(),
    ] {
        let (said, _) = size(&request, &[&format!("modes {list}"), "set 1700x900"]);
        // A list with nothing in it is not even one: the helper's words are passed on.
        let why = if list.is_empty() {
            "answer modes"
        } else {
            "answer modes not given: the helper asked for others"
        };
        assert_eq!(said, [why], "{list}");
    }
}

/// Where the driver isn't there, as on this PC, the reason comes back and nothing is asked again.
#[test]
fn a_driver_that_can_not_be_told_says_why() {
    if shell().is_none() {
        return;
    }
    let (port, heard) = helper(KEY, &["modes 1700x900x144", "set 1700x900"]);
    let said = ask("window-size-ask.ps1", "1700 900 144 ", Some(KEY), 8768, port, "");
    assert!(said.last().starts_with("answer modes not given: "), "{said}");
    assert_eq!(heard.try_iter().count(), 1);
    let none = ask("window-size-ask.ps1", "1700 900 144 ", None, 8768, port, "");
    assert_eq!(none.stdout, "", "no key, no helper");
    let other = ask("window-size-ask.ps1", "1700 900 144 ", Some("another key"), 8768, port, "");
    assert_eq!(other.stdout.trim_end_matches(['\r', '\n']), "answer ");
}
