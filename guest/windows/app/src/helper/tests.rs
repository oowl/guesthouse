use super::*;

fn asked(line: &str) -> (String, Command) {
    let (id, command) = command(line).unwrap_or_else(|| panic!("no answer to {line}"));
    (id.to_owned(), command)
}

fn program_of(arguments: &str, input: &str) -> Program {
    Program { arguments: arguments.to_owned(), input: input.to_owned() }
}

fn wrong(line: &str) -> &'static str {
    match asked(line).1 {
        Command::Wrong(why) => why,
        other => panic!("{line} was taken for {other:?}"),
    }
}

#[test]
fn the_first_connection_is_told_from_later_ones() {
    assert_eq!(hello(false), "hello first");
    assert_eq!(hello(true), "hello again");
}

#[test]
fn the_service_is_looked_for_less_often_after_a_while() {
    for tries in 1..=14 {
        assert_eq!(wait_after(tries), Duration::from_secs(2), "{tries}");
    }
    for tries in [15, 16, 1000, u32::MAX] {
        assert_eq!(wait_after(tries), Duration::from_secs(5), "{tries}");
    }
}

#[test]
fn a_pipes_name_leads_to_no_other_place() {
    let name = "Guesthouse-00112233445566778899aabbccddeeff";
    assert_eq!(pipe_path(name).unwrap(), format!(r"\\.\pipe\{name}"));
    for name in ["", r"..\C$", r"\", "a/b", "/"] {
        assert_eq!(pipe_path(name), None, "{name}");
    }
}

#[test]
fn each_command_is_read() {
    let (arguments, input) = (encode("-File \"C:\\Zoë ✓.ps1\""), encode("schlüssel"));
    let program = || program_of("-File \"C:\\Zoë ✓.ps1\"", "schlüssel");
    let run = Command::Run { most: Duration::from_millis(2500), program: program() };
    assert_eq!(asked(&format!("run 1 2500 {arguments} {input}")), ("1".to_owned(), run));
    let start = Command::Start { name: "app-windows".to_owned(), program: program() };
    assert_eq!(asked(&format!("start 27 app-windows {arguments} {input}")), ("27".to_owned(), start));
    let stop = |grace| Command::Stop { name: "files".to_owned(), grace: Duration::from_millis(grace) };
    assert_eq!(asked("stop 3 files 2000"), ("3".to_owned(), stop(2000)));
    assert_eq!(asked("stop 3 files -1").1, stop(0));
    assert_eq!(asked("quit 4"), ("4".to_owned(), Command::Quit));
    assert_eq!(asked("quit 4 now please").1, Command::Quit);
}

#[test]
fn no_text_is_a_dash_or_an_empty_word() {
    let run = || Command::Run { most: Duration::ZERO, program: program_of("", "") };
    assert_eq!(asked("run 1 0 - -").1, run());
    assert_eq!(asked("run 1 0  ").1, run());
}

#[test]
fn a_line_with_nothing_to_answer_to_has_no_answer() {
    for line in ["", "quit", "run", " ", "quit "] {
        assert_eq!(command(line), None, "{line:?}");
    }
}

#[test]
fn what_is_no_command_is_not_understood() {
    for line in [
        "run 1 1000 -",
        "run 1 1000 - - -",
        "run 1 soon - -",
        "run 1  - -",
        "run 1 99999999999 - -",
        "start 1 files -",
        "start 1 files - - -",
        "start 1  - -",
        "stop 1 files",
        "stop 1 files 1.5",
        "stop 1  0",
        "stop 1 files 0 0",
        "dance 1",
        "Run 1 1000 - -",
        "QUIT 1",
        " 1",
        "quit 0",
        "quit -1",
        "quit now",
    ] {
        assert_eq!(wrong(line), NOT_UNDERSTOOD, "{line}");
    }
    assert_eq!(asked("dance abc").0, "abc", "the ID goes back as it came");
}

#[test]
fn what_is_not_base64_is_said() {
    for line in ["run 1 5 ?? -", "run 1 5 - ü", "start 1 files -File -", "start 1 files - a.b"] {
        assert_eq!(wrong(line), NOT_BASE64, "{line}");
    }
}

/// A command that is printed where something went wrong shows nothing of the key in it.
#[test]
fn a_command_does_not_show_what_is_in_it() {
    let line = format!("start 1 files {} {}", encode("-File x"), encode("the key"));
    let shown = format!("{:?}", asked(&line));
    assert!(!shown.contains("key") && !shown.contains("File") && shown.contains("files"), "{shown}");
}

#[test]
fn an_answer_ends_in_a_space_where_there_is_no_output() {
    assert_eq!(done("3", 0, "up"), "done 3 0 dXA=");
    assert_eq!(done("4", -1, ""), "done 4 -1 ");
}

#[test]
fn the_pipes_lines_are_cut_wherever_they_were_split() {
    let mut lines = Lines::default();
    lines.add(b"quit 1\r");
    assert_eq!(lines.next(100), Ok(None));
    lines.add(b"\nstop 2 \xc3");
    assert_eq!(lines.next(100), Ok(Some("quit 1".to_owned())));
    assert_eq!(lines.next(100), Ok(None));
    lines.add(b"\xbc 0\n\nrun");
    assert_eq!(lines.next(100), Ok(Some("stop 2 ü 0".to_owned())));
    assert_eq!(lines.next(100), Ok(Some(String::new())));
    assert_eq!(lines.next(100), Ok(None));
}

#[test]
fn a_line_over_the_most_is_an_error() {
    let mut lines = Lines::default();
    lines.add(b"1234\n12345\n");
    assert_eq!(lines.next(4), Ok(Some("1234".to_owned())));
    assert_eq!(lines.next(4), Err(()));
    let mut lines = Lines::default();
    lines.add(b"1234");
    assert_eq!(lines.next(4), Ok(None));
    lines.add(b"5");
    assert_eq!(lines.next(4), Err(()));
}

#[test]
fn every_line_that_comes_back_has_the_same_end() {
    assert_eq!(told("a\r\nb\nc\rd", ""), "a\r\nb\r\nc\r\nd\r\n");
    assert_eq!(told("a\n\n\r\n\rb\r\n", ""), "a\r\n\r\n\r\n\r\nb\r\n");
    assert_eq!(told("\n", ""), "\r\n");
    assert_eq!(told("", ""), "");
}

#[test]
fn errors_come_after_the_output() {
    assert_eq!(told("out", "err 1\nerr 2"), "out\r\nerr 1\r\nerr 2\r\n");
    assert_eq!(told("", "err"), "err\r\n");
}

#[test]
fn what_is_too_much_is_cut_at_a_whole_letter() {
    let units = |text: &str| text.encode_utf16().count();
    let full = "x".repeat(MOST_UNITS - 2);
    assert_eq!(told(&full, ""), format!("{full}\r\n"));
    assert_eq!(told(&full, "more"), format!("{full}\r\n"));
    assert_eq!(units(&told(&"x".repeat(MOST_UNITS + 9), "more")), MOST_UNITS);
    // The letter of two units has one left for it, so it is left out whole.
    let one_left = "x".repeat(MOST_UNITS - 1);
    assert_eq!(told(&format!("{one_left}😀"), ""), one_left);
    assert_eq!(units(&told(&"😀".repeat(MOST_UNITS), "")), MOST_UNITS);
}

/// The most in UTF-16 units is over the service's longest line for letters of three bytes.
#[test]
fn the_longest_answer_is_one_the_service_takes() {
    for letter in ["x", "ü", "✓", "😀"] {
        let answer = done(&u64::MAX.to_string(), i32::MIN, &told(&letter.repeat(MOST_UNITS), ""));
        assert!(answer.len() < MOST_ANSWER, "{letter}: {}", answer.len());
        assert!(answer.len() > MOST_UNITS, "{letter}: {}", answer.len());
    }
}

const HEAD: &str =
    "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">";

#[test]
fn powershells_errors_come_without_its_progress() {
    let progress = "<Obj S=\"progress\" RefId=\"0\"><TN RefId=\"0\"><T>System.Management.Automation.PSCustomObject</T></TN><MS><I64 N=\"SourceId\">1</I64><PR N=\"Record\"><AV>Preparing modules for first use.</AV></PR></MS></Obj>";
    let errors = format!(
        "{HEAD}{progress}<S S=\"Error\">x : No such thing_x000D__x000A_</S><S S=\"Error\">At line:1_x000D__x000A_</S>{progress}</Objs>"
    );
    assert_eq!(told("out\n", &errors), "out\r\nx : No such thing\r\nAt line:1\r\n");
    assert_eq!(told("", &format!("{HEAD}{progress}</Objs>")), "");
}

#[test]
fn both_kinds_of_escapes_are_undone_once() {
    let error = |text: &str| plain_errors(&format!("{HEAD}<S S=\"Error\">{text}</S></Objs>"));
    assert_eq!(error("&lt;a b=&quot;c&quot; d=&apos;e&apos;&gt; &amp; f"), "<a b=\"c\" d='e'> & f");
    assert_eq!(error("&amp;lt; &amp;amp;"), "&lt; &amp;");
    assert_eq!(error("a & b &copy; &"), "a & b &copy; &");
    assert_eq!(error("_xD83D__xDE00_ _x00fc_"), "😀 ü");
    assert_eq!(error("_x005F_x000A_"), "_x000A_");
    assert_eq!(error("_x005F__x000A_"), "_\n");
    // An escape made by the other kind isn't one.
    assert_eq!(error("_x0026_lt;"), "&lt;");
    for plain in ["_x00_", "_x000G_", "_x+041_", "__x", "_x000", "_xüü_", "snake_case_name", "✓_✓"] {
        assert_eq!(error(plain), plain);
    }
    // Half a letter with no other half is no reason to fail.
    assert_eq!(error("_xD83D_!"), "\u{fffd}!");
}

#[test]
fn a_letter_may_be_split_between_pieces() {
    let errors = format!("{HEAD}<S S=\"Error\">_xD83D_</S><S S=\"Error\">_xDE00_</S></Objs>");
    assert_eq!(plain_errors(&errors), "😀");
}

#[test]
fn a_piece_that_was_cut_off_is_given_as_far_as_it_goes() {
    assert_eq!(plain_errors(&format!("{HEAD}<S S=\"Error\">one</S><S S=\"Error\">tw")), "onetw");
    assert_eq!(plain_errors(&format!("{HEAD}<S S=\"Err")), "");
}

#[test]
fn errors_that_are_not_xml_stay_as_they_are() {
    for errors in ["", "plain & simple _x000A_ <S S=\"Error\">x</S>", " #< CLIXML"] {
        assert_eq!(plain_errors(errors), errors);
    }
}

#[test]
fn a_reason_is_a_sentence() {
    let error = std::io::Error::from_raw_os_error(2);
    let said = reason(&error);
    assert!(!said.is_empty() && !said.contains("os error"), "{said}");
    assert!(error.to_string().starts_with(&said));
    assert_eq!(reason(&std::io::Error::other("no (such) thing")), "no (such) thing");
}
