//! With cmd.exe or ping.exe in PowerShell's place where any program does, as they start at once.

use super::*;
use crate::helper::MOST_UNITS;
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

const LONG: Duration = Duration::from_secs(30);
/// ping's arguments for something that takes half a minute.
const SLOW: &str = "-n 30 127.0.0.1";

fn with(shell: &str) -> Arc<Programs> {
    Arc::new(Programs::with_shell(system_folder().join(shell)))
}

fn program(arguments: &str, input: &str) -> Program {
    Program { arguments: arguments.to_owned(), input: input.to_owned() }
}

/// Where answers go, and where they come out.
fn answers() -> (impl Fn(i32, &str) + Clone + Send + 'static, impl Fn() -> (i32, String)) {
    let (send, receive) = mpsc::channel();
    let answer = move |code: i32, said: &str| {
        let _ = send.send((code, said.to_owned()));
    };
    (answer, move || receive.recv_timeout(LONG).expect("an answer"))
}

/// A process that is held on to, so its number stays its own.
struct Held(OwnedHandle);

impl Held {
    fn of(number: i32) -> Self {
        // SAFETY: plain values; the handle is this one's to close.
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, number as u32);
            assert!(!process.is_null(), "{}", io::Error::last_os_error());
            Held(OwnedHandle::from_raw_handle(process))
        }
    }

    fn has_ended(&self, wait: Duration) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), wait.as_millis() as u32) == WAIT_OBJECT_0 }
    }
}

#[test]
fn a_run_gives_the_exit_code_and_both_outputs() {
    let (code, said) = with("cmd.exe").run(&program(r#"/c "echo one& echo two>&2& exit 3""#, ""), LONG);
    assert_eq!((code, said.as_str()), (3, "one\r\ntwo\r\n"));
    let (code, said) = with("cmd.exe").run(&program(r#"/c "exit 0""#, ""), LONG);
    assert_eq!((code, said.as_str()), (0, ""));
}

#[test]
fn the_input_reaches_the_program_and_ends() {
    let reads = r#"/v:on /c "set /p line=& echo got !line!""#;
    let (_, said) = with("cmd.exe").run(&program(reads, "the key"), LONG);
    assert_eq!(said, "got the key\r\n");
    // With nothing to read there is no waiting for it.
    let clock = Instant::now();
    with("cmd.exe").run(&program(reads, ""), LONG);
    assert!(clock.elapsed() < Duration::from_secs(20));
}

/// More of both than a pipe holds, so neither may wait for the other.
#[test]
fn much_goes_in_and_out_at_once() {
    let line = format!("{}\r\n", "x".repeat(78));
    let (code, said) = with("findstr.exe").run(&program("x", &line.repeat(20_000)), LONG);
    assert_eq!(code, 0);
    assert_eq!(said.len(), MOST_UNITS);
    assert!(said.starts_with(&line));
}

#[test]
fn a_run_is_ended_at_its_time() {
    let clock = Instant::now();
    let arguments = format!(r#"/c "echo early& ping {SLOW} >nul""#);
    let (code, said) = with("cmd.exe").run(&program(&arguments, ""), Duration::from_millis(1500));
    let took = clock.elapsed();
    assert_eq!((code, said.as_str()), (-1, "early\r\n"), "with what it had written by then");
    assert!(took >= Duration::from_millis(1500) && took < Duration::from_secs(10), "{took:?}");
}

/// The one left running has the output open for half a minute.
#[test]
fn what_a_run_leaves_running_does_not_hold_it_up() {
    let clock = Instant::now();
    let arguments = format!(r#"/c "echo done& start /b ping {SLOW}""#);
    let (code, said) = with("cmd.exe").run(&program(&arguments, ""), LONG);
    assert_eq!(code, 0);
    assert!(said.starts_with("done\r\n"), "{said}");
    assert!(clock.elapsed() < Duration::from_secs(15), "{:?}", clock.elapsed());
}

#[test]
fn a_program_that_is_not_there_is_said_in_a_sentence() {
    let programs = with("no-such-program.exe");
    let (code, said) = programs.run(&program("", ""), LONG);
    assert_eq!(code, -1);
    assert!(!said.is_empty() && !said.contains("os error"), "{said}");
    let (answer, next) = answers();
    programs.start("files", program("", ""), answer.clone());
    assert_eq!(next(), (-1, said));
    programs.stop("files", Duration::ZERO, answer);
    assert_eq!(next(), (0, "not running".to_owned()));
}

#[test]
fn a_name_is_one_programs_at_a_time() {
    let programs = with("ping.exe");
    let (answer, next) = answers();
    let start = |name: &str| {
        programs.start(name, program(SLOW, "a key"), answer.clone());
        let (number, said) = next();
        assert_eq!(said, "started");
        Held::of(number)
    };
    let (first, other) = (start("files"), start("clipboard"));
    let second = start("files");
    assert!(first.has_ended(Duration::ZERO), "the one before is gone when the next has started");
    assert!(!second.has_ended(Duration::ZERO) && !other.has_ended(Duration::ZERO));
    programs.stop("files", Duration::from_millis(200), answer.clone());
    assert_eq!(next(), (0, "stopped".to_owned()));
    assert!(second.has_ended(Duration::ZERO) && !other.has_ended(Duration::ZERO));
    programs.stop("files", Duration::from_secs(20), answer.clone());
    assert_eq!(next(), (0, "not running".to_owned()));
    programs.end_all();
    assert!(other.has_ended(Duration::ZERO));
}

/// As a caller sends whose start took too long.
#[test]
fn a_stop_right_behind_a_start_ends_what_that_starts() {
    let programs = with("ping.exe");
    let (answer, next) = answers();
    for _ in 0..5 {
        programs.start("files", program(SLOW, ""), answer.clone());
        programs.stop("files", Duration::ZERO, answer.clone());
        assert_eq!(next().1, "started");
        assert_eq!(next().1, "stopped");
    }
}

#[test]
fn one_that_ended_by_itself_is_not_running() {
    let programs = with("cmd.exe");
    let (answer, next) = answers();
    programs.start("files", program(r#"/c "set /p line=""#, ""), answer.clone());
    assert!(Held::of(next().0).has_ended(LONG));
    programs.stop("files", Duration::ZERO, answer);
    assert_eq!(next().1, "not running");
}

/// As when the helper ends, however it does: Windows closes its handles then.
#[test]
fn what_was_started_ends_with_the_job() {
    let programs = with("ping.exe");
    let (answer, next) = answers();
    programs.start("files", program(SLOW, ""), answer);
    let started = Held::of(next().0);
    assert!(!started.has_ended(Duration::from_millis(200)));
    drop(programs);
    assert!(started.has_ended(Duration::from_secs(10)));
}

#[test]
fn text_goes_between_code_pages() {
    assert_eq!(to_ansi("a key"), b"a key");
    assert_eq!(to_ansi(""), b"");
    assert_eq!(from_console(b"plain\r\n"), "plain\r\n");
    assert_eq!(from_console(b""), "");
}

/// PowerShell itself, whose errors come as XML and whose output is in the console's code page.
#[test]
fn powershells_errors_come_as_text() {
    let script =
        "-NoProfile -NonInteractive -Command \"[string][char]0xE9; Write-Error 'no such thing'; exit 4\"";
    let (code, said) = Programs::new().run(&program(script, ""), Duration::from_secs(60));
    assert_eq!(code, 4, "{said}");
    assert!(said.starts_with("é\r\n"), "{said}");
    // PowerShell breaks its errors into lines wherever they fit its console.
    let words: String = said.split_whitespace().collect();
    assert!(words.contains("nosuchthing") && !words.contains("CLIXML"), "{said}");
}
