use super::door::{Door, End, LINE_TIME, Line, MOST_WAITING, has_token, read_line};
use super::shell::{Shell, answer_in};
use super::*;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{JoinHandle, sleep, spawn};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn parse(words: &[&str]) -> Result<Options, String> {
    Options::parse(&words.iter().map(|&word| word.to_owned()).collect::<Vec<_>>())
}

/// A folder of the test's own, gone with it.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name =
            format!("guesthouse-agent-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let folder = std::env::temp_dir().join(name);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn file(&self, name: &str, text: impl AsRef<[u8]>) -> PathBuf {
        let file = self.0.join(name);
        fs::write(&file, text).unwrap();
        file
    }

    fn token(&self) -> Token {
        Token::read(&self.file("token.txt", format!("{TOKEN}\r\n"))).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_controller_is_known_by_its_id() {
    assert!(is_serial_controller(r"PCI\VEN_1AF4&DEV_1003&SUBSYS_00031AF4&REV_00\3&13C0B0C5&0&28"));
    assert!(is_serial_controller(r"pci\ven_1af4&dev_1043&subsys_11001af4&rev_01\4&1"));
    assert!(!is_serial_controller(r"PCI\VEN_1AF4&DEV_1041&SUBSYS_11001AF4&REV_01\4&1"));
    assert!(!is_serial_controller(r"PCI\VEN_8086&DEV_1003&SUBSYS_00031AF4&REV_00\3"));
    assert!(!is_serial_controller(r"PCI\VEN_1AF4&DEV_1003"));
    assert!(!is_serial_controller(""));
}

#[test]
fn the_service_of_every_version_starts_it_with_one_word() {
    let options = parse(&["--restart-on-change"]).unwrap();
    assert_eq!(options, Options { restart_on_change: true, ..Options::default() });
    assert_eq!(options.token_file, Path::new(r"C:\ProgramData\Guesthouse\token.txt"));
    assert_eq!((options.port, options.any_machine), (8765, false));
    assert_eq!(options.listen_address.to_string(), "0.0.0.0");
    assert_eq!(options.host_address.to_string(), "10.0.2.2");
}

#[test]
fn each_option_is_taken_and_nothing_else() {
    let words = ["--any-machine", "--token-file", "t x", "--port", "99", "--listen-address", "127.0.0.1"];
    let options = parse(&[&words[..], &["--host-address", "127.0.0.2"]].concat()).unwrap();
    assert!(options.any_machine && !options.restart_on_change);
    assert_eq!((options.token_file.as_path(), options.port), (Path::new("t x"), 99));
    assert_eq!(options.listen_address.to_string(), "127.0.0.1");
    assert_eq!(options.host_address.to_string(), "127.0.0.2");
    for wrong in [
        &["--port"][..],
        &["--port", "many"],
        &["--port", "65536"],
        &["--token-file"],
        &["--host-address", "host"],
        &["--listen-address", ""],
        &["--restart"],
        &["agent"],
        &[""],
    ] {
        assert!(parse(wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_token_is_the_text_of_its_file() {
    let folder = Folder::new();
    let token = |text: &str| token_in(&folder.file("token.txt", text));
    assert_eq!(token("abc").as_deref(), Some("abc"));
    assert_eq!(token("\u{feff} a b \r\n").as_deref(), Some("a b"));
    for nothing in ["", "\r\n", "\u{feff}", "\u{feff}\r\n "] {
        assert_eq!(token(nothing), None, "{nothing:?}");
    }
    assert_eq!(token_in(&folder.file("token.txt", [0xff, 0xfe, b'a', 0])), None);
    assert!(Token::read(&folder.0.join("none")).is_none());
}

#[test]
fn a_new_token_counts_at_once_and_a_lost_one_goes_on() {
    let folder = Folder::new();
    let token = folder.token();
    assert_eq!(token.now(), TOKEN);
    folder.file("token.txt", "new\r\n");
    assert_eq!(token.now(), "new");
    for nothing in ["", "\r\n", "\u{feff}"] {
        folder.file("token.txt", nothing);
        assert_eq!(token.now(), "new");
    }
    fs::remove_file(folder.0.join("token.txt")).unwrap();
    assert_eq!(token.now(), "new");
}

#[test]
fn a_line_has_the_whole_token_and_a_space() {
    assert!(has_token(b"abc YQ==", "abc") && has_token(b"abc ", "abc") && has_token(b"a b YQ==", "a b"));
    for wrong in ["abd YQ==", "ab YQ==", "abcd YQ==", "ABC YQ==", "abc", "abcYQ==", "ab", "", " YQ=="] {
        assert!(!has_token(wrong.as_bytes(), "abc"), "{wrong}");
    }
    assert!(!has_token(b" YQ==", "") && !has_token(b"", ""));
}

/// Gives a byte at a time, as a slow caller sends them.
struct Slow<'a>(&'a [u8]);

impl Read for Slow<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let one = buffer.len().min(1);
        self.0.read(&mut buffer[..one])
    }
}

#[test]
fn a_line_is_read_however_it_comes() {
    let folder = Folder::new();
    let token = folder.token();
    let right = format!("{TOKEN} YQ==\r\nignored");
    let line = Some(Line { token: TOKEN.into(), script: b"YQ==\r".into() });
    assert_eq!(read_line(&mut right.as_bytes(), &token), line);
    assert_eq!(read_line(&mut Slow(right.as_bytes()), &token), line);
    let empty = read_line(&mut Slow(format!("{TOKEN} \n").as_bytes()), &token).unwrap();
    assert!(empty.script.is_empty());
    for wrong in [
        format!("{TOKEN} YQ=="),
        format!("{TOKEN}\n"),
        format!("{TOKEN}YQ==\n"),
        format!("{} YQ==\n", TOKEN.replace('f', "e")),
        "YQ==\n".into(),
        "\n".into(),
        String::new(),
    ] {
        assert_eq!(read_line(&mut wrong.as_bytes(), &token), None, "{wrong}");
        assert_eq!(read_line(&mut Slow(wrong.as_bytes()), &token), None, "{wrong}");
    }
}

#[test]
fn a_line_that_never_ends_is_given_up() {
    let folder = Folder::new();
    let token = folder.token();
    let start = format!("{TOKEN} ");
    assert_eq!(read_line(&mut start.as_bytes().chain(std::io::repeat(b'A')), &token), None);
    assert_eq!(read_line(&mut std::io::repeat(b'A'), &token), None);
}

#[test]
fn an_answer_is_told_from_noise() {
    let said = Some(Some("né".to_owned()));
    assert_eq!(answer_in(b"m4rk bsOp\n", "m4rk"), said);
    assert_eq!(answer_in(b"m4rk \n", "m4rk"), Some(Some(String::new())));
    // Cut by the end of the output, or with something else in it.
    assert_eq!(answer_in(b"m4rk bsOp", "m4rk"), None);
    assert_eq!(answer_in(b"m4rk bs noise\n", "m4rk"), Some(None));
    for noise in ["bsOp\n", "m4r bsOp\n", "m4rkbsOp\n", "xm4rk bsOp\n", " m4rk bsOp\n", "\n", ""] {
        assert_eq!(answer_in(noise.as_bytes(), "m4rk"), None, "{noise:?}");
    }
}

#[test]
fn another_file_of_the_program_is_seen() {
    let folder = Folder::new();
    let own = folder.file("guesthouse-agent-0123456789ab.exe", "own");
    let changed = |watched: &mut Watched| {
        watched.next_look = Instant::now();
        watched.has_changed()
    };
    let mut watched = Watched::new(&own);
    assert!(!changed(&mut watched));
    // The program is back beside the copy that did its work.
    let program = folder.file(crate::PROGRAM, "program");
    assert!(changed(&mut watched));
    let mut watched = Watched::new(&program);
    assert!(!changed(&mut watched));
    folder.file(crate::PROGRAM, "another");
    fs::File::options().write(true).open(&program).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    assert!(changed(&mut watched));
    let mut watched = Watched::new(&program);
    fs::rename(&program, folder.0.join("old.exe")).unwrap();
    assert!(changed(&mut watched));
}

/// An agent without its PowerShell on a port of its own: it says each script back, but for a few words.
struct Agent {
    address: SocketAddr,
    folder: Folder,
    is_other: Arc<AtomicBool>,
    serving: JoinHandle<End>,
}

impl Agent {
    fn start(host: IpAddr, line_time: Duration) -> Self {
        let folder = Folder::new();
        let listener = TcpListener::bind((HERE, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let door = Door::open(listener, host, folder.token(), line_time).unwrap();
        let is_other = Arc::new(AtomicBool::new(false));
        let (token_file, other) = (folder.0.join("token.txt"), Arc::clone(&is_other));
        let run = move |script: &str| match script {
            "exit" => None,
            "long" => Some("x".repeat(20 << 20)),
            "slow" => {
                sleep(Duration::from_millis(700));
                Some(script.to_owned())
            }
            "new token" => {
                fs::write(&token_file, "new").unwrap();
                Some("changed".into())
            }
            _ => Some(script.to_owned()),
        };
        let serving = spawn(move || door.serve(run, || other.load(Ordering::Relaxed)));
        Self { address, folder, is_other, serving }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream
    }

    fn send(&self, token: &str, script: &str) -> TcpStream {
        let mut stream = self.connect();
        writeln!(stream, "{token} {}", base64_encode(script.as_bytes())).unwrap();
        stream
    }

    fn ask(&self, token: &str, script: &str) -> String {
        rest(self.send(token, script))
    }
}

fn rest(mut stream: TcpStream) -> String {
    let mut said = String::new();
    stream.read_to_string(&mut said).unwrap();
    said
}

#[test]
fn a_request_with_the_token_is_answered_and_no_other() {
    let agent = Agent::start(HERE, LINE_TIME);
    assert_eq!(agent.ask(TOKEN, "é ✓"), "é ✓");
    assert_eq!(agent.ask("wrong", "a"), "");
    assert_eq!(agent.ask(&TOKEN.replace('f', "e"), &"a".repeat(3 << 20)), "", "read to its end");
    assert_eq!(agent.ask(TOKEN, "exit"), "");
    let mut stream = agent.connect();
    stream.write_all(format!("{TOKEN} not Base64\n").as_bytes()).unwrap();
    assert_eq!(rest(stream), "");
    let mut stream = agent.connect();
    stream.write_all(format!("{TOKEN} YQ==").as_bytes()).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    assert_eq!(rest(stream), "", "half a line is no request");
    let long = "ü".repeat(3 << 20);
    assert_eq!(agent.ask(TOKEN, &long), long);
}

#[test]
fn only_the_host_is_answered() {
    let agent = Agent::start(Ipv4Addr::new(127, 0, 0, 2).into(), LINE_TIME);
    let mut stream = agent.connect();
    let _ = writeln!(stream, "{TOKEN} YQ==");
    let mut said = Vec::new();
    let _ = stream.read_to_end(&mut said);
    assert!(said.is_empty());
}

#[test]
fn a_new_token_works_right_after_the_script_that_makes_it() {
    let agent = Agent::start(HERE, LINE_TIME);
    // The last one had the old token as it came, and has its turn after the change.
    let slow = agent.send(TOKEN, "slow");
    sleep(Duration::from_millis(100));
    let change = agent.send(TOKEN, "new token");
    sleep(Duration::from_millis(100));
    let late = agent.send(TOKEN, "late");
    assert_eq!((rest(slow), rest(change), rest(late)), ("slow".into(), "changed".into(), String::new()));
    assert_eq!(agent.ask("new", "a"), "a");
    assert_eq!(agent.ask(TOKEN, "a"), "");
    fs::remove_file(agent.folder.0.join("token.txt")).unwrap();
    assert_eq!(agent.ask("new", "a"), "a");
}

#[test]
fn silent_callers_hold_up_nobody_and_the_first_gives_way() {
    let agent = Agent::start(HERE, LINE_TIME);
    let mut silent: Vec<TcpStream> = (0..MOST_WAITING).map(|_| agent.connect()).collect();
    sleep(Duration::from_millis(200));
    let begun = Instant::now();
    assert_eq!(agent.ask(TOKEN, "a"), "a");
    assert_eq!(rest(silent.remove(0)), "", "one too many, so the first was closed");
    assert!(begun.elapsed() < Duration::from_secs(2));
    // The others still have their time.
    let mut second = silent.remove(0);
    writeln!(second, "{TOKEN} YQ==").unwrap();
    assert_eq!(rest(second), "a");
}

#[test]
fn a_line_that_trickles_has_no_more_time_than_another() {
    let agent = Agent::start(HERE, Duration::from_millis(500));
    let mut stream = agent.connect();
    let begun = Instant::now();
    let mut writer = stream.try_clone().unwrap();
    let trickle = spawn(move || {
        while begun.elapsed() < Duration::from_secs(5) && writer.write_all(b"a").is_ok() {
            sleep(Duration::from_millis(50));
        }
    });
    let mut said = Vec::new();
    let _ = stream.read_to_end(&mut said);
    assert!(said.is_empty() && begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
    trickle.join().unwrap();
}

#[test]
fn a_caller_that_goes_or_does_not_read_holds_up_nobody() {
    let agent = Agent::start(HERE, LINE_TIME);
    drop(agent.send(TOKEN, "slow"));
    let unread = agent.send(TOKEN, "long");
    let begun = Instant::now();
    assert_eq!(agent.ask(TOKEN, "a"), "a");
    assert!(begun.elapsed() < Duration::from_secs(5));
    assert_eq!(rest(unread).len(), 20 << 20);
}

#[test]
fn it_ends_for_a_new_program_only_when_nobody_is_there() {
    let agent = Agent::start(HERE, LINE_TIME);
    let mut waiting = agent.connect();
    let slow = agent.send(TOKEN, "slow");
    let unread = agent.send(TOKEN, "long");
    sleep(Duration::from_millis(100));
    agent.is_other.store(true, Ordering::Relaxed);
    assert_eq!(rest(slow), "slow");
    writeln!(waiting, "{TOKEN} YQ==").unwrap();
    assert_eq!(rest(waiting), "a");
    sleep(Duration::from_millis(500));
    assert!(!agent.serving.is_finished(), "an answer is still on its way");
    assert_eq!(rest(unread).len(), 20 << 20);
    assert_eq!(agent.serving.join().unwrap(), End::Changed);
}

/// The agent's PowerShell with the shell there is, or `None` where there is none.
fn shell(folder: &Folder) -> Option<Shell> {
    let name = std::env::var("GUESTHOUSE_GUEST_SHELL").ok().filter(|name| !name.is_empty());
    let program = PathBuf::from(name.unwrap_or_else(|| "pwsh".into()));
    let mut shell = Shell::new(program.clone(), folder.0.clone(), || Some("m4rk".into()));
    if shell.run("'here'").is_none() {
        eprintln!("skipped: {} does not run here", program.display());
        return None;
    }
    Some(shell)
}

#[test]
fn scripts_share_a_powershell_and_nothing_of_their_own() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let mut said = |script: &str| shell.run(script).expect("an answer").replace("\r\n", "\n");
    let process = said("$PID");
    assert!(process.trim().parse::<u32>().is_ok(), "{process:?}");
    assert_eq!(said("$PID"), process);
    assert_eq!(said("'é ✓'"), "é ✓\n");
    assert_eq!(said(""), "");
    assert_eq!(said("Write-Host 'noise'; [Console]::Write('more noise'); 'said'"), "said\n");
    assert_eq!(
        said("function Mine { 'mine' }; $mine = 1; $global:kept = 2; $script:too = 3; Mine"),
        "mine\n"
    );
    assert_eq!(
        said("\"$([bool](Get-Command Mine -ErrorAction SilentlyContinue)) $mine $kept $too\""),
        "False  2 3\n"
    );
    assert_eq!(said("'before'; throw 'broke'; 'after'"), "ERROR: broke");
    assert!(said("'before'; if (").starts_with("ERROR: "));
    let error = said("'before'; Write-Error 'told'; 'after'");
    assert!(error.starts_with("before\n") && error.contains("told") && error.ends_with("after\n"), "{error}");
    said("$ErrorActionPreference = 'Stop'; $global:ErrorActionPreference = 'Stop'");
    assert_eq!(said("\"$ErrorActionPreference $ProgressPreference\""), "Continue SilentlyContinue\n");
    // Windows PowerShell wraps plain text there too, and pwsh only what it lays out.
    let wide = said("[pscustomobject]@{ First = 1; Second = 'x' * 300 }");
    assert_eq!(wide.lines().map(|line| line.chars().count()).max(), Some(220));
    assert_eq!(said("'a'; return; 'b'"), "a\n");
    assert_eq!(said("'a'; break; 'b'"), "a\n");
    assert_eq!(said("[Console]::In.ReadLine(); 'went on'"), "went on\n");
    // The temp folder may be given by its short name, and PowerShell says the long one.
    let place = said("(Get-Location).Path");
    assert_eq!(fs::canonicalize(place.trim_end()).unwrap(), fs::canonicalize(&folder.0).unwrap());
    let long = "é".repeat(2 << 20);
    assert_eq!(said(&format!("'{long}'.Length")), format!("{}\n", 2 << 20));
    assert_eq!(said("$PID"), process, "all in one process");
}

#[test]
fn output_without_end_is_ended() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let said = shell.run("$long = 'x' * 219; while ($true) { ,$long * 1000 }").unwrap();
    assert_eq!(said, "ERROR: it wrote more than 64 Mi letters");
    assert_eq!(shell.run("'next'").unwrap().trim_end(), "next");
}

#[test]
fn a_powershell_that_ends_makes_room_for_another() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let first = shell.run("$PID").unwrap();
    assert_eq!(shell.run("'lost'; exit"), None);
    let second = shell.run("$PID").unwrap();
    assert_ne!(first, second);
    assert_eq!(shell.run("Stop-Process -Id $PID -Force; Start-Sleep 60"), None);
    let third = shell.run("$PID").unwrap();
    assert_ne!(second, third);
}

/// Something it started has its output open after its end, and writes there.
#[cfg(unix)]
#[test]
fn a_program_left_running_holds_up_nothing() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let start = "[void][Diagnostics.Process]::Start([Diagnostics.ProcessStartInfo]::new('/bin/sh', \
                 '-c \"for i in 1 2 3 4 5 6 7 8; do printf noise; sleep 1; done\"'))";
    assert_eq!(shell.run(&format!("{start}; 'started'")).unwrap().trim_end(), "started");
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(shell.run("'next'").unwrap().trim_end(), "next");
    let begun = Instant::now();
    assert_eq!(shell.run("exit"), None);
    assert!(begun.elapsed() < Duration::from_secs(4), "{:?}", begun.elapsed());
    assert_eq!(shell.run("'next'").unwrap().trim_end(), "next");
}
