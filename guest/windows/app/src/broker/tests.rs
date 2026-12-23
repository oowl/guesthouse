use super::limits::{Allowance, Places};
use super::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

mod hub;
mod lines;
mod turns;

const SCRIPT: &str = "LU5vUHJvZmlsZQ==";

fn request(verb: &str, target: &str, command: &str, wait: i32, within: i32) -> Option<Request> {
    let [verb, target, command] = [verb, target, command].map(str::to_owned);
    Some(Request { verb, target, command, wait, within })
}

#[test]
fn a_request_is_read_word_by_word() {
    assert_eq!(parse_request("sessions"), request("sessions", "", "", 0, 0));
    assert_eq!(parse_request("quit"), request("quit", "", "", 0, 0));
    let stop = "stop app-windows 2000";
    assert_eq!(parse_request(stop), request("stop", "", stop, 2000, 0));
    assert_eq!(
        parse_request(&format!("run console 30000 {SCRIPT} - 95000")),
        request("run", "console", &format!("run 30000 {SCRIPT} -"), 30_000, 95_000)
    );
    assert_eq!(
        parse_request(&format!("start 2 files {SCRIPT} aGk= 21000")),
        request("start", "2", &format!("start files {SCRIPT} aGk="), 25_000, 21_000)
    );
    let longest = format!("run 1 {} - - {}", i32::MAX, i32::MAX);
    assert_eq!(parse_request(&longest).unwrap().wait, i32::MAX);
    assert!(parse_request(&format!("stop {} 0", "a".repeat(64))).is_some());
}

#[test]
fn a_line_that_is_no_request_is_refused() {
    let long_name = format!("stop {} 0", "a".repeat(65));
    let lines = [
        "",
        " ",
        "sessions ",
        "Sessions",
        "quit now",
        "what",
        "stop files",
        "stop files 0 ",
        "stop files -1",
        "stop files +1",
        "stop files soon",
        "stop files 2147483648",
        "stop  0",
        "stop a.b 0",
        "stop ä 0",
        &long_name,
        "run console 5 - -",
        "run console 5 - - 9 9",
        "run console 5 - - 0",
        "run console 5 - - -9",
        "run console -5 - - 9",
        "run console  - - 9",
        "run console 5  - 9",
        "run console 5 -  9",
        "run console 5 abc - 9",
        "run console 5 - a=bc 9",
        "run console 5 - a=== 9",
        "run console 5 - ab\tc 9",
        "start console files - - 0",
        "start console ../x - - 9",
        "start console files !!!! - 9",
    ];
    for line in lines {
        assert_eq!(parse_request(line), None, "{line:?}");
    }
}

#[test]
fn text_goes_as_base64_and_comes_back() {
    for text in ["", "a", "ab", "abc", "Zoë ✓ \u{1f600}\r\n\0"] {
        assert_eq!(decode(&encode(text)).as_deref(), Some(text));
    }
    assert_eq!(encode(""), "");
    for word in ["-", "a", "abc", "ab=c", "=abc", "a===", "====", "ab c", "abcd\n"] {
        assert_eq!(decode(word), None, "{word:?}");
    }
    assert_eq!(decode("/w==").as_deref(), Some("\u{fffd}"));
    let arguments = decode(&file_arguments(r"C:\Program Files\x.ps1")).unwrap();
    assert_eq!(
        arguments,
        r#"-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "C:\Program Files\x.ps1""#
    );
}

fn entry(id: i32, state: i32, user: &str) -> SessionEntry {
    SessionEntry { id, state: state_name(state), user: user.to_owned() }
}

#[test]
fn a_request_means_one_session() {
    let entries = [
        entry(5, 4, r"PC\Al"),
        entry(4, 0, r"PC\Bo"),
        entry(3, 0, r"PC\Cy"),
        entry(2, 4, r"PC\Di"),
        entry(1, 0, ""),
    ];
    assert_eq!(target("5", &entries, 3), 5);
    assert_eq!(target("9", &entries, 3), -1);
    assert_eq!(target("1", &entries, 1), -1, "nobody is signed in there");
    assert_eq!(target("console", &entries, 5), 5);
    assert_eq!(target("console", &entries, 1), 3, "the console has nobody: the lowest in use");
    assert_eq!(target("console", &entries, -1), 3);
    assert_eq!(target("console", &[entries[0].clone(), entries[3].clone()], -1), 2);
    assert_eq!(target("console", &[], 1), -1);
    for word in ["", "-1", "Console", "helper"] {
        assert_eq!(target(word, &entries, 3), -1, "{word:?}");
    }
}

#[test]
fn the_list_of_sessions_has_five_fields_a_line() {
    let entries = [
        entry(1, 4, r"PC\Zoë"),
        entry(2, 0, "Bo"),
        entry(3, 1, ""),
        entry(4, 12, r"PC\Cy"),
        entry(5, 9, "Di"),
    ];
    assert_eq!(
        sessions_answer(&entries, 2, &[1, 4]),
        "sessions\n1\tdisconnected\tPC\\Zoë\t-\thelper\n2\tactive\tBo\tconsole\t-\n\
         4\t12\tPC\\Cy\t-\thelper\n5\tinit\tDi\t-\t-"
    );
    assert_eq!(sessions_answer(&[], -1, &[]), "sessions");
    assert_eq!(state_name(-1), "-1");
}

#[test]
fn a_command_has_its_number_after_the_first_word() {
    assert_eq!(numbered("run 5 abcd -", 12), "run 12 5 abcd -");
    assert_eq!(numbered("quit", 3), "quit 3");
}

#[test]
fn a_helpers_answer_is_read() {
    let done = |number, code, output: &str| Some(Done { number, code, output: output.to_owned() });
    assert_eq!(parse_done("done 7 0 aGk="), done(7, 0, "aGk="));
    assert_eq!(parse_done("done 7 -1073741510 "), done(7, -1_073_741_510, ""));
    assert_eq!(parse_done("done 7 1 -"), done(7, 1, ""));
    assert_eq!(parse_done("done 7 1 what?"), done(7, 1, ""));
    for line in
        ["", "done", "done 7 0", "done 7 0 aGk= x", "gone 7 0 -", "done x 0 -", "done 7 x -", "done -7 0 -"]
    {
        assert_eq!(parse_done(line), None, "{line:?}");
    }
    assert_eq!(parse_done(&format!("done 7 0 -{}", " ".repeat(100))), None);
    assert_eq!(words(&" ".repeat(1 << 20)).len(), 8, "however many blanks a helper sends");
    assert_eq!(parse_hello("hello first"), Some(true));
    assert_eq!(parse_hello("hello again"), Some(false));
    assert_eq!(parse_hello("hello"), None);
    assert_eq!(parse_hello("hello first "), None);
}

/// As the session.ps1 of 0.22.0 and before takes them.
#[test]
fn an_answer_has_the_words_its_callers_look_for() {
    let ran = |code, output: &str| {
        Answer::Ran { session: 2, account: r"PC\Zoë".to_owned(), code, output: output.to_owned() }.line()
    };
    let user = encode(r"PC\Zoë");
    assert_eq!(ran(-1, "aGk="), format!("ok 2 {user} -1 aGk="));
    let empty = ran(0, "");
    assert_eq!(empty, format!("ok 2 {user} 0 "));
    assert_eq!(empty.split(' ').count(), 5);
    assert_eq!(Answer::Nobody.line(), "none");
    assert_eq!(Answer::Unreached("why".to_owned()).line(), format!("unreached {}", encode("why")));
    assert_eq!(Answer::Late.line(), "late");
    assert_eq!(Answer::Lost.line(), "lost");
}

#[test]
fn only_a_program_in_our_folder_is_the_helper() {
    let folder = r"C:\Program Files\Guesthouse";
    let read = |value: &str| helper_command(value, folder);
    let ours = r"C:\Program Files\Guesthouse\guesthouse-session-0123456789ab.exe";
    let command = |program: &str, line: String| Ok(HelperCommand { program: program.to_owned(), line });
    assert_eq!(read(&format!("\"{ours}\"")), command(ours, format!("\"{ours}\"")));
    let by_word = r"C:\Program Files\Guesthouse\guesthouse-guest.exe";
    let value = format!("\"{by_word}\" session");
    assert_eq!(read(&value), command(by_word, value.clone()));
    let other_case = r"c:\PROGRAM files\guesthouse\Guesthouse-Session-0.EXE";
    assert_eq!(read(&format!("\"{other_case}\"")), command(other_case, format!("\"{other_case}\"")));
    let slashes = read("\"C:/Program Files/Guesthouse/a.exe\"").unwrap();
    assert_eq!(slashes.program, r"C:\Program Files\Guesthouse\a.exe");
    assert!(helper_command(&format!("\"{ours}\""), &format!(r"{folder}\")).is_ok());

    let refused = [
        String::new(),
        ours.to_owned(),
        format!("\"{ours}"),
        format!("\"{ours}\" agent"),
        format!("\"{ours}\" session more"),
        format!("\"{ours}\"  session"),
        format!("\"{ours}\"session"),
        "\"\"".to_owned(),
        "\"\" session".to_owned(),
        format!("\"\"{ours}\"\""),
        "\"C:\\Program Files\\Guest\"house\\a.exe\"".to_owned(),
        r#""C:\Program Files\Other\a.exe""#.to_owned(),
        r#""C:\Program Files\Guesthouse\keys\a.exe""#.to_owned(),
        r#""C:\Program Files\Guesthouse\..\a.exe""#.to_owned(),
        r#""C:\Program Files\Guesthouse\a.txt:b.exe""#.to_owned(),
        r#""C:\Program Files\Guesthouse\""#.to_owned(),
        r#""a.exe""#.to_owned(),
    ];
    for value in refused {
        assert!(read(&value).is_err(), "{value}");
    }
    assert!(helper_command(r#""\a.exe""#, "").is_err(), "no folder is nobody's");
}

#[test]
fn a_pipes_name_is_in_the_form_older_versions_take() {
    let name = pipe_name([0, 1, 0x0f, 0xa0, 0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    assert_eq!(name, "Guesthouse-00010fa0ff0000000000000000000009");
}

/// A folder of a test's own, gone after it.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("guesthouse-broker-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_log_is_marked_as_utf8_and_has_windows_line_ends() {
    let folder = Folder::new("log");
    let file = folder.0.join("cap").join("console.log");
    append_log(&file, "session 1: Zoë");
    append_log(&file, "two");
    assert_eq!(std::fs::read(&file).unwrap(), "\u{feff}session 1: Zoë\r\ntwo\r\n".as_bytes());
    // A folder where the file should be fails nobody.
    append_log(&folder.0, "three");
}

#[test]
fn a_long_log_keeps_its_newer_half() {
    let folder = Folder::new("cut");
    std::fs::create_dir_all(&folder.0).unwrap();
    let file = folder.0.join("a.log");
    // Whatever the place of the cut, it is inside a letter for two of these.
    for before in ["", "x", "xx"] {
        std::fs::write(&file, format!("{before}{}\r\nlast\r\n", "✓".repeat(100_000))).unwrap();
        append_log(&file, "new");
        let text = String::from_utf8(std::fs::read(&file).unwrap()).unwrap();
        assert!(text.starts_with('\u{feff}') && text.ends_with("✓\r\nlast\r\nnew\r\n"));
        assert!((130_000..=131_100).contains(&text.len()), "{}", text.len());
        append_log(&file, "more");
        assert_eq!(std::fs::read(&file).unwrap().len(), text.len() + 6, "it is cut once");
    }
}

#[test]
fn places_are_so_many_in_all_and_for_each_session() {
    let places = Places::new(3, 2);
    let one = places.take(1).unwrap();
    let _two = places.take(1).unwrap();
    assert!(places.take(1).is_none(), "one session has its two");
    let _three = places.take(2).unwrap();
    assert!(places.take(3).is_none(), "all are taken");
    drop(one);
    assert!(places.take(3).is_some());

    // One held by a thread that panicked is free again.
    let place = places.take(3).unwrap();
    let panicked = std::thread::spawn(move || {
        let _place = place;
        std::panic::resume_unwind(Box::new(()));
    });
    assert!(panicked.join().is_err());
    assert!(places.take(3).is_some());
}

#[test]
fn a_session_can_not_fill_the_log() {
    let start = Instant::now();
    let mut allowed = Allowance::new(start);
    assert!((0..20).all(|_| allowed.take(start) == Some(0)));
    assert!((0..7).all(|_| allowed.take(start).is_none()));
    let later = start + Duration::from_secs(6);
    assert_eq!(allowed.take(later), Some(7), "it says how many were left out");
    assert_eq!(allowed.take(later), None);
    assert_eq!(allowed.take(start + Duration::from_secs(10)), Some(1), "the time over counts too");
    let much_later = start + Duration::from_secs(1_000_000);
    assert_eq!((0..100).filter(|_| allowed.take(much_later).is_some()).count(), 20);
}
