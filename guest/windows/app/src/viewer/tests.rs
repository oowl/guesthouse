use super::*;
use std::net::TcpListener;
use std::thread;

const KEY: &str = "00112233445566778899aabbccddeeff";
const HELPERS: &str = "0123456789abcdef0123456789abcdef";
const CALLERS: &str = "fedcba9876543210fedcba9876543210";

fn line(key: &str, theirs: &str) -> String {
    format!("{theirs} {}", proof(key, &format!("caller {HELPERS} {theirs}")))
}

#[test]
fn a_script_of_guesthouses_folder_is_built_in() {
    let usual = "-NoProfile -NonInteractive -ExecutionPolicy Bypass";
    for name in BUILTIN {
        let arguments = format!(r#"{usual} -File "C:\Program Files\Guesthouse\{name}.ps1""#);
        assert_eq!(builtin(&arguments), Some(name));
    }
    let clipboard = Some("clipboard");
    assert_eq!(builtin(&format!(r#"{usual} -STA -File "D:\Apps\guesthouse\Clipboard.PS1""#)), clipboard);
    assert_eq!(builtin(r#"-File "C:\Program Files\Guesthouse\clipboard.ps1" -Port 8766"#), clipboard);
    assert_eq!(builtin(r"-File C:\Guesthouse\clipboard.ps1 -Port 8766"), clipboard);
}

#[test]
fn any_other_script_is_powershells() {
    for arguments in [
        "",
        "-File ",
        "-File clipboard.ps1",
        r#"-File "C:\Program Files\Guesthouse\clipboard.ps1"#,
        r#"-File "C:\Program Files\Guesthouse\display.ps1""#,
        r#"-File "C:\Program Files\Guesthouse\clipboard.cmd""#,
        r#"-File "C:\Program Files\Guesthouse\clipboard""#,
        r#"-File "C:\Program Files\Guesthouse\old\clipboard.ps1""#,
        r#"-File "C:\Users\me\clipboard.ps1""#,
        r#"-File "C:\Users\me\NotGuesthouse\clipboard.ps1""#,
        r"-Command C:\Guesthouse\clipboard.ps1",
        "-EncodedCommand YQBiAGMA",
    ] {
        assert_eq!(builtin(arguments), None, "{arguments}");
    }
}

/// The second case of RFC 4231, and a key longer than a block.
#[test]
fn a_proof_is_hmac_sha256() {
    assert_eq!(
        proof("Jefe", "what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // The long key of the RFC is bytes that are no text, so this one is by Python's hmac.
    assert_eq!(proof(&"k".repeat(131), "a long key is hashed first"), LONG_KEYS);
    assert_ne!(proof(&"k".repeat(64), "x"), proof(&"k".repeat(65), "x"));
}
const LONG_KEYS: &str = "d4d6b076cdd090c93959ad6f908359b2455612701f4a7027f68de40c1e3167c6";

#[test]
fn only_the_right_proof_holds() {
    let right = proof(KEY, "caller a b");
    assert!(proof_holds(KEY, "caller a b", &right));
    assert!(!proof_holds(KEY, "helper a b", &right));
    assert!(!proof_holds("another key", "caller a b", &right));
    assert!(!proof_holds(KEY, "caller a b", &right[..63]));
    assert!(!proof_holds(KEY, "caller a b", &format!("{right}0")));
    assert!(!proof_holds(KEY, "caller a b", ""));
    let last = if right.ends_with('0') { "1" } else { "0" };
    assert!(!proof_holds(KEY, "caller a b", &format!("{}{last}", &right[..63])));
}

#[test]
fn a_caller_with_the_key_is_answered() {
    let answer = proof(KEY, &format!("helper {CALLERS} {HELPERS}"));
    let right = line(KEY, CALLERS);
    assert_eq!(answer_to_caller(KEY, HELPERS, &right), Some((answer.clone(), vec![])));
    assert_eq!(answer_to_caller(KEY, HELPERS, &format!("{right}\r")), Some((answer.clone(), vec![])));
    let side = answer_to_caller(KEY, HELPERS, &format!("{right} side"));
    assert_eq!(side, Some((answer, vec!["side".to_owned()])));
}

#[test]
fn any_other_caller_is_not() {
    let right = line(KEY, CALLERS);
    let helpers = proof(KEY, &format!("helper {HELPERS} {CALLERS}"));
    for wrong in [
        line("ffeeddccbbaa99887766554433221100", CALLERS),
        line(KEY, &CALLERS[..31]),
        line(KEY, &format!("{CALLERS}0")),
        line(KEY, &CALLERS.to_uppercase()),
        line(KEY, &"g".repeat(32)),
        line(KEY, ""),
        CALLERS.to_owned(),
        format!("{CALLERS} "),
        format!("{CALLERS} {helpers}"),
        right.replacen(' ', "  ", 1),
        String::new(),
    ] {
        assert_eq!(answer_to_caller(KEY, HELPERS, &wrong), None, "{wrong}");
    }
    // What was right for one nonce is nothing for the next.
    assert_eq!(answer_to_caller(KEY, CALLERS, &right), None);
}

#[test]
fn a_key_is_the_inputs_first_line() {
    assert_eq!(key_from(&format!("{KEY}\r\n")).as_deref(), Some(KEY));
    assert_eq!(key_from(&format!(" {KEY} \nmore")).as_deref(), Some(KEY));
    assert_eq!(key_from(KEY).as_deref(), Some(KEY));
    assert_eq!(key_from(&KEY[1..]), None);
    assert_eq!(key_from(&format!("\r\n{KEY}")), None);
    assert_eq!(key_from(""), None);
}

/// A helper that takes one caller, for up to `within`, and does `serve` with it; and the caller's end.
fn connected<T: Send + 'static>(
    within: Duration,
    serve: impl FnOnce(&mut Link) -> T + Send + 'static,
) -> (TcpStream, thread::JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let caller = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    caller.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (stream, _) = listener.accept().unwrap();
    (caller, thread::spawn(move || serve(&mut Link::new(stream, within))))
}

fn rest(mut caller: TcpStream) -> String {
    let mut rest = String::new();
    caller.read_to_string(&mut rest).unwrap();
    rest
}

fn echo(link: &mut Link) -> bool {
    link.confirm_caller(KEY, HELPERS)
        && link.read_line(100).is_some_and(|request| link.send(&format!("said {request}")))
}

const LONG: Duration = Duration::from_secs(10);

#[test]
fn a_connection_with_the_key_is_served() {
    let (mut caller, helper) = connected(LONG, echo);
    // The request may come with the proof, and is kept for its turn.
    write!(caller, "{}\r\nhi there\r\n", line(KEY, CALLERS)).unwrap();
    let answer = proof(KEY, &format!("helper {CALLERS} {HELPERS}"));
    assert_eq!(rest(caller), format!("{HELPERS}\n{answer}\nsaid hi there"));
    assert!(helper.join().unwrap());
}

#[test]
fn a_connection_without_it_gets_the_nonce_and_no_more() {
    for wrong in [line("another key", CALLERS), format!("{} side", line(KEY, CALLERS)), "hello".to_owned()] {
        let (mut caller, helper) = connected(LONG, echo);
        caller.write_all(format!("{wrong}\n").as_bytes()).unwrap();
        assert_eq!(rest(caller), format!("{HELPERS}\n"), "{wrong}");
        assert!(!helper.join().unwrap());
    }
}

#[test]
fn a_line_has_a_most() {
    let (mut caller, helper) = connected(LONG, |link| (link.read_line(4), link.read_line(4)));
    caller.write_all(b"1234\n12345\n").unwrap();
    assert_eq!(helper.join().unwrap(), (Some("1234".to_owned()), None));
    // One with no end isn't read on for.
    let (mut caller, helper) = connected(LONG, |link| link.read_line(4));
    caller.write_all(b"123456").unwrap();
    assert_eq!(helper.join().unwrap(), None);
    // One the caller didn't end is no line.
    let (mut caller, helper) = connected(LONG, |link| link.read_line(4));
    caller.write_all(b"12").unwrap();
    drop(caller);
    assert_eq!(helper.join().unwrap(), None);
}

/// Not by the time of each read, so one that says a letter now and then is let go too.
#[test]
fn a_slow_caller_is_let_go_at_the_deadline() {
    let clock = Instant::now();
    let (mut caller, helper) =
        connected(Duration::from_millis(400), |link| link.confirm_caller(KEY, HELPERS));
    let writer = thread::spawn(move || {
        while clock.elapsed() < Duration::from_secs(5) && caller.write_all(b"a").is_ok() {
            thread::sleep(Duration::from_millis(50));
        }
    });
    assert!(!helper.join().unwrap());
    let took = clock.elapsed();
    assert!(took >= Duration::from_millis(400) && took < Duration::from_secs(3), "{took:?}");
    writer.join().unwrap();
}
