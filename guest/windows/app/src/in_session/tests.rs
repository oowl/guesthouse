use super::*;
use crate::broker::{Request, parse_request};
use crate::viewer::builtin;

const KEY: &str = "0123456789abcdef0123456789abcdef";

/// A guest whose clock only goes on when something in it takes time.
struct Fake {
    /// What the service says to each line, in turn; `None` takes all the time there is.
    answers: Vec<Option<String>>,
    asked: Vec<(String, Duration)>,
    /// What was done, in order: `stop NAME`, `keep NAME` and `forget NAME`, `ask VERB`.
    done: Vec<String>,
    kept: Vec<(String, String)>,
    clock: Duration,
    key: Option<String>,
    keeping: Result<(), String>,
    /// When the process that listens does so, and when it ends.
    listens: Option<Duration>,
    ends: Option<Duration>,
}

const PROCESS: u32 = 4321;
const PORT: u16 = 8767;

impl Fake {
    fn new(answers: &[&str]) -> Self {
        Self {
            answers: answers.iter().map(|&answer| Some(answer.to_owned())).collect(),
            asked: Vec::new(),
            done: Vec::new(),
            kept: Vec::new(),
            clock: Duration::ZERO,
            key: Some(KEY.to_owned()),
            keeping: Ok(()),
            listens: Some(Duration::ZERO),
            ends: None,
        }
    }

    fn silent() -> Self {
        Self::new(&[])
    }

    fn requests(&self) -> Vec<Request> {
        self.asked.iter().map(|(line, _)| parse_request(line).expect(line)).collect()
    }
}

impl World for Fake {
    fn ask(&mut self, line: &str, within: Duration) -> Option<String> {
        self.done.push(format!("ask {}", line.split(' ').next().unwrap()));
        self.asked.push((line.to_owned(), within));
        if self.answers.is_empty() {
            self.clock += within;
            return None;
        }
        self.answers.remove(0)
    }
    fn new_key(&mut self) -> Option<String> {
        self.key.clone()
    }
    fn keep_key(&mut self, name: &str, key: &str) -> Result<(), String> {
        self.done.push(format!("keep {name}"));
        self.keeping.clone()?;
        self.kept.push((name.to_owned(), key.to_owned()));
        Ok(())
    }
    fn forget_key(&mut self, name: &str) {
        self.done.push(format!("forget {name}"));
        self.kept.retain(|(kept, _)| kept != name);
    }
    fn script(&self, name: &str) -> String {
        format!(r"C:\Program Files\Guesthouse\{name}.ps1")
    }
    fn listens(&mut self, process: u32, port: u16) -> bool {
        (process, port) == (PROCESS, PORT) && self.listens.is_some_and(|from| self.clock >= from)
    }
    fn runs(&mut self, process: u32) -> bool {
        process == PROCESS && self.ends.is_none_or(|end| self.clock < end)
    }
    fn spent(&self) -> Duration {
        self.clock
    }
    fn pause(&mut self, time: Duration) {
        self.clock += time;
    }
}

/// What the program writes for these words, or `None` for its 64.
fn say(world: &mut Fake, words: &str, input: &str) -> Option<String> {
    let words: Vec<String> = words.split(' ').map(str::to_owned).collect();
    Verb::parse(&words)?.perform(input, world)
}

fn ok(session: u32, code: i64, output: &str) -> String {
    format!("ok {session} {} {code} {}", encode(r"PC\Jürgen"), encode(output))
}

#[test]
fn words_that_make_no_sense_are_refused_with_nothing_asked() {
    for words in [
        "",
        "dance",
        "script",
        "script soon",
        "script -1",
        "script +1",
        "script 99999999999",
        "script 25 more",
        "command",
        "user me",
        "start files 8767",
        "start files 70000 25000",
        "start files 8767 25000 say",
        "start files 8767 25000 tell more",
        r"start ..\x 8767 25000",
        "start a_b 8767 25000",
        "start  8767 25000",
        "stop files 0",
        "stop files -1 25000",
        r"stop ..\x 0 25000",
        "quit now",
    ] {
        let mut world = Fake::silent();
        assert_eq!(say(&mut world, words, "a.ps1"), None, "{words}");
        assert!(world.done.is_empty(), "{words}");
    }
    assert_eq!(Verb::parse(&[]), None);
    let spaced = ["start", "a b", "8767", "25000"].map(str::to_owned);
    assert_eq!(Verb::parse(&spaced), None);
    assert_eq!(helper_name(&"a".repeat(65)), None);
    assert!(helper_name(&"a".repeat(64)).is_some());
    for path in ["", " \r\n", "\u{feff}", "C:\\a\".ps1"] {
        let mut world = Fake::silent();
        assert_eq!(say(&mut world, "script 25", path), None, "{path:?}");
        assert!(world.done.is_empty());
    }
}

#[test]
fn times_past_a_day_count_as_a_day() {
    let day = 24 * 60 * 60;
    assert_eq!(Verb::parse(&["command".into(), "2000000000".into()]), Some(Verb::Command { seconds: day }));
    let Some(Verb::Stop { grace, .. }) =
        Verb::parse(&["stop", "files", "2000000000", "5"].map(str::to_owned))
    else {
        panic!("no stop")
    };
    assert_eq!(grace, day * 1000);
}

#[test]
fn a_script_is_run_in_the_consoles_session() {
    let mut world = Fake::new(&[&ok(1, 3, "é ✓\r\nzwei\n")]);
    let said = say(&mut world, "script 25", "\u{feff}C:\\a b\\ü.ps1\r\n");
    assert_eq!(said.as_deref(), Some("ran 1 3\nPC\\Jürgen\né ✓\r\nzwei\n"));
    assert_eq!(world.asked[0].1, Duration::from_secs(92));
    let request = &world.requests()[0];
    assert_eq!((request.verb.as_str(), request.target.as_str()), ("run", "console"));
    assert_eq!((request.wait, request.within), (25_000, 90_000));
    let line: Vec<&str> = world.asked[0].0.split(' ').collect();
    assert_eq!(line, ["run", "console", "25000", &file_arguments("C:\\a b\\ü.ps1"), "-", "90000"]);
}

#[test]
fn a_command_goes_whole() {
    let command = "\"a 'b'\"\r\n\r\n 'ü' ";
    for empty in ["-", ""] {
        let mut world = Fake::new(&[&format!("ok 2 {} -1 {empty}", encode(r"PC\a"))]);
        let said = say(&mut world, "command 10", &format!("\u{feff}{command}"));
        assert_eq!(said.as_deref(), Some("ran 2 -1\nPC\\a\n"));
        let arguments = decode(world.asked[0].0.split(' ').nth(3).unwrap()).unwrap();
        let start = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand ";
        assert_eq!(arguments.strip_prefix(start), Some(encoded_command(command).as_str()));
    }
}

#[test]
fn what_else_the_service_can_say_is_put_in_words() {
    let unreached = format!("unreached {}", encode("no profile"));
    let table = [
        ("late", "its time ran out before it reached the session", false),
        (&unreached, "the session's helper wasn't there: no profile", false),
        ("unreached ", "the session's helper wasn't there", false),
        ("unreached -", "the session's helper wasn't there", false),
        ("unreached", "the session's helper wasn't there", false),
        ("unreached !", "the session's helper wasn't there", false),
        ("refused", "the service refused it", false),
        ("lost", "the session's helper didn't answer", true),
        ("", "the service didn't answer", true),
        ("hello", "the service said something else", true),
        ("late 1", "the service said something else", true),
        ("ok 1 ! 0 YQ==", "the service said something else", true),
        ("ok 1 YQ== zero YQ==", "the service said something else", true),
        ("ok one YQ== 0 YQ==", "the service said something else", true),
        ("ok 1 YQ== 0", "the service said something else", true),
        ("ok 1 YQ== 0 !", "the service said something else", true),
    ];
    for (answer, why, may_have_run) in table {
        assert_eq!(Answer::read(Some(answer)), Answer::Not { why: why.into(), may_have_run }, "{answer}");
        assert_eq!(say(&mut Fake::new(&[answer]), "script 5", "a"), Some(format!("not\n{why}")));
        let mut world = Fake::new(&[answer, "stopped 1"]);
        let said = say(&mut world, "start files 8767 25000", "");
        assert_eq!(said, Some(format!("not started: {why}")));
        let after: &[&str] =
            if may_have_run { &["ask start", "forget files", "ask stop"] } else { &["ask start"] };
        assert_eq!(world.done, after, "{answer}");
        assert!(world.kept.is_empty());
    }
    assert_eq!(
        say(&mut Fake::new(&["none"]), "command 5", "a").as_deref(),
        Some("nobody\nnobody is logged in")
    );
    assert_eq!(say(&mut Fake::silent(), "command 5", "a").as_deref(), Some("not\nthe service didn't answer"));
}

#[test]
fn the_user_is_the_one_a_run_would_be_as() {
    let ask = |lines: &str| say(&mut Fake::new(&[&format!("sessions{lines}")]), "user", "");
    let both = "\n1\tactive\tPC\\a\t-\thelper\n2\tactive\tPC\\ü b\tconsole\t-";
    assert_eq!(ask(both).as_deref(), Some("PC\\ü b"));
    assert_eq!(
        ask("\n3\tdisconnected\tPC\\a\t-\t-\n5\tactive\tPC\\c\t-\t-\n4\tactive\tPC\\b\t-\t-").as_deref(),
        Some("PC\\b")
    );
    assert_eq!(ask("\n3\tdisconnected\tPC\\c\t-\t-\n2\tdisconnected\tPC\\b\t-\t-").as_deref(), Some("PC\\b"));
    assert_eq!(ask("\n1\tactive\tPC\\a\tconsole").as_deref(), Some(""), "four fields are no session");
    assert_eq!(ask("").as_deref(), Some(""));
    assert_eq!(say(&mut Fake::new(&["refused"]), "user", "").as_deref(), Some(""));
    let mut world = Fake::silent();
    assert_eq!(say(&mut world, "user", "").as_deref(), Some(""));
    assert_eq!(world.asked, [("sessions".to_owned(), Duration::from_secs(15))]);
}

#[test]
fn a_helper_is_started_once_it_listens_and_its_key_is_kept() {
    for (words, said) in [
        ("start files 8767 25000", "started".to_owned()),
        ("start files 8767 25000 tell", format!("started {KEY}")),
    ] {
        let mut world = Fake::new(&[&ok(1, PROCESS.into(), "started")]);
        world.listens = Some(Duration::from_millis(350));
        assert_eq!(say(&mut world, words, ""), Some(said));
        assert_eq!(world.clock, Duration::from_millis(400));
        assert_eq!(world.kept, [("files".to_owned(), KEY.to_owned())]);
        assert_eq!(world.done, ["ask start", "keep files"]);
        assert_eq!(world.asked[0].1, Duration::from_secs(23));
        let request = &world.requests()[0];
        assert_eq!(
            (request.verb.as_str(), request.target.as_str(), request.within),
            ("start", "console", 21_000)
        );
        let line: Vec<&str> = world.asked[0].0.split(' ').collect();
        assert_eq!((line.len(), line[2], line[5]), (6, "files", "21000"));
        assert_eq!(builtin(&decode(line[3]).unwrap()), Some("files"));
        assert_eq!(decode(line[4]).as_deref(), Some(KEY));
    }
}

#[test]
fn a_start_that_fails_says_why_and_leaves_no_helper() {
    let mut world = Fake::new(&["none"]);
    assert_eq!(say(&mut world, "start files 8767 25000", "").as_deref(), Some("nobody is logged in"));
    assert_eq!(world.done, ["ask start"]);
    for code in [0, -1, i64::from(i32::MIN)] {
        let mut world = Fake::new(&[&ok(1, code, "no such file")]);
        let said = say(&mut world, "start files 8767 25000", "");
        assert_eq!(said.as_deref(), Some("not started: no such file"));
        assert_eq!(world.done, ["ask start"]);
    }
    let mut world = Fake::new(&[&ok(1, PROCESS.into(), "started"), "stopped 1"]);
    world.keeping = Err("the disk is full".into());
    let said = say(&mut world, "start files 8767 25000 tell", "");
    assert_eq!(said.as_deref(), Some("not started: its key was not kept: the disk is full"));
    assert_eq!(world.done, ["ask start", "keep files", "forget files", "ask stop"]);
    assert!(world.kept.is_empty());
}

#[test]
fn a_helper_that_does_not_listen_is_ended_in_the_time_there_is() {
    // Another process has the port, or none.
    for (listens, process) in [(None, PROCESS), (Some(Duration::ZERO), PROCESS + 1)] {
        let mut world = Fake::new(&[&ok(1, process.into(), "started")]);
        world.listens = listens;
        assert_eq!(say(&mut world, "start files 8767 25000", "").as_deref(), Some("not listening"));
        assert_eq!(world.done, ["ask start", "forget files", "ask stop"]);
        assert_eq!(world.asked[1].0, "stop files 0");
        assert!(world.asked[1].1 >= Duration::from_secs(3));
        assert!(world.clock <= Duration::from_secs(25), "{:?}", world.clock);
        assert!(world.kept.is_empty());
    }
    let mut world = Fake::new(&[&ok(1, PROCESS.into(), "started"), "stopped 0"]);
    (world.listens, world.ends) = (None, Some(Duration::from_millis(250)));
    assert_eq!(say(&mut world, "start files 8767 25000", "").as_deref(), Some("not listening"));
    assert_eq!(world.clock, Duration::from_millis(300), "one that ended isn't waited for");
}

#[test]
fn nothing_is_begun_without_time_or_a_key() {
    let mut world = Fake::silent();
    let said = say(&mut world, "start files 8767 4900", "");
    assert_eq!(said.as_deref(), Some("not started: no time left"));
    world.clock = Duration::from_secs(60);
    assert_eq!(say(&mut world, "start files 8767 25000", ""), said);
    world.clock = Duration::ZERO;
    world.key = None;
    assert!(say(&mut world, "start files 8767 25000", "").unwrap().starts_with("not started: "));
    assert!(world.done.is_empty());
    let mut world = Fake::silent();
    let said = say(&mut world, "start files 8767 25000", "");
    assert_eq!(said.as_deref(), Some("not started: the service didn't answer"));
    assert!(world.clock <= Duration::from_secs(25), "{:?}", world.clock);
}

#[test]
fn a_stop_forgets_the_key_first() {
    let mut world = Fake::new(&["stopped 1"]);
    assert_eq!(say(&mut world, "stop app-windows 2000 9000", "").as_deref(), Some(""));
    assert_eq!(world.done, ["forget app-windows", "ask stop"]);
    assert_eq!(world.asked, [("stop app-windows 2000".to_owned(), Duration::from_secs(9))]);
    let mut world = Fake::silent();
    say(&mut world, "stop files 2000 900000", "");
    assert_eq!(world.asked[0].1, Duration::from_secs(32));
    let mut world = Fake::new(&["quit 2"]);
    assert_eq!(say(&mut world, "quit", "").as_deref(), Some("quit 2"));
    assert_eq!(world.asked, [("quit".to_owned(), Duration::from_secs(15))]);
    assert_eq!(say(&mut Fake::silent(), "quit", "").as_deref(), Some(""));
}
