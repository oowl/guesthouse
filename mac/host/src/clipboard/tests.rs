// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use std::io::{BufRead, Read};
use std::os::unix::net::UnixListener;

/// The guest's end, as QEMU hands it on: a socket that is listened on before or after.
#[test]
fn the_socket_is_found_when_it_comes_and_again_after_it_went() {
    let path = std::env::temp_dir().join(format!("guesthouse-clip-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let clipboard = Clipboard::open(path.clone(), on_file());
    clipboard.offer("early");
    let listener = UnixListener::bind(&path).unwrap();
    let (mut guest, _) = listener.accept().unwrap();
    guest.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    guest.write_all(b"{\"hello\":1}\n").unwrap();
    let mut lines = BufReader::new(guest.try_clone().unwrap());
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    assert_eq!(line, "{\"text\":\"early\"}\n");
    guest.write_all("{\"text\":\"gr\u{fc}\u{df}e\"}\n".as_bytes()).unwrap();
    let waited = Instant::now();
    let taken = loop {
        if let Some(text) = clipboard.take() {
            break text;
        }
        assert!(waited.elapsed() < Duration::from_secs(10), "nothing came from the guest");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(taken, "gr\u{fc}\u{df}e");
    assert_eq!(clipboard.take(), None);
    // The guest restarts: the port closes, and the next connection gets what there is.
    drop(lines);
    guest.shutdown(Shutdown::Both).unwrap();
    let (mut guest, _) = listener.accept().unwrap();
    guest.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    clipboard.offer("while nobody listened");
    // The offer is looked at on the clipboard's thread, which the guest's hello must not beat:
    // once it is held, the hello is answered with it. Wait for that, not for a guessed time.
    let waited = Instant::now();
    while locked(&clipboard.shared).texts().last_text() != Some("while nobody listened") {
        assert!(waited.elapsed() < Duration::from_secs(10), "the offer was never looked at");
        thread::sleep(Duration::from_millis(5));
    }
    guest.write_all(b"{\"hello\":1}\n").unwrap();
    let mut lines = BufReader::new(guest.try_clone().unwrap());
    line.clear();
    lines.read_line(&mut line).unwrap();
    assert_eq!(line, "{\"text\":\"while nobody listened\"}\n");
    drop(clipboard);
    let mut rest = Vec::new();
    lines.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "closing sends nothing more");
    let _ = std::fs::remove_file(&path);
}

/// A settings file with sharing on, for tests of the socket alone.
fn on_file() -> PathBuf {
    let file = std::env::temp_dir().join(format!("guesthouse-clip-{}.json", std::process::id()));
    std::fs::write(&file, r#"{"clipboard":true}"#).unwrap();
    file
}

/// A machine's folder made as the app makes one, with the clipboard key left alone.
fn a_machine() -> (PathBuf, PathBuf) {
    use crate::create::{self, NewMachine};
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("gh-clip-{}-{number}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let machines = root.join("Machines");
    std::fs::create_dir_all(&machines).unwrap();
    let source = |file: &str| {
        let path = root.join(file);
        std::fs::write(&path, file).unwrap();
        path
    };
    let request = NewMachine {
        name: "m".into(),
        cores: 2,
        memory_mb: 4096,
        disk: source("disk"),
        firmware_code: source("code"),
        firmware_vars: source("vars"),
        disk_folder: None,
        host_memory_mb: 16384,
        host_cores: 8,
    };
    create::create(&machines, &request).unwrap();
    (root, machines)
}

#[test]
fn cli_clipboard_settings_round_trip_and_preserve_unrelated_keys() {
    let (root, machines) = a_machine();
    let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
    let run = |args: &[&str]| {
        let mut out = Vec::new();
        crate::cli::run(&machines, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut out)?;
        Ok::<_, crate::cli::Problem>(String::from_utf8(out).unwrap())
    };
    assert!(run(&["show", "m"]).unwrap().contains("clipboard-to-guest: automatic"));
    for switch in Switch::ALL {
        let key = switch.key().replace('_', "-");
        let value = if switch.on(Policy::default()) { "off" } else { "on" };
        run(&["set", "m", &key, value]).unwrap();
        assert!(run(&["show", "m"]).unwrap().contains(&format!("{key}: {value}")));
    }
    for mode in ["off", "automatic", "command"] {
        run(&["set", "m", "clipboard-to-guest", mode]).unwrap();
        assert_eq!(policy(&file).clipboard_to_guest.name(), mode);
    }
    assert!(run(&["set", "m", "clipboard-to-guest", "on"]).is_err());
    assert!(run(&["set", "m", "clipboard-to-mac", "always"]).is_err());
    assert_eq!(store::find(&machines, "m").unwrap().cores, 2);
    std::fs::write(&file, r#"{"clipboard":true,"clipboard_to_mac":"bad"}"#).unwrap();
    assert!(!policy(&file).clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sharing_is_off_when_the_key_is_absent_and_reads_back_what_was_set() {
    let (root, machines) = a_machine();
    let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
    assert!(!store::find(&machines, "m").unwrap().clipboard_shared);
    assert!(!store::clipboard_enabled(&file));
    assert!(!store::clipboard_enabled(&root.join("nothing.json")), "no file is off");
    set_enabled(&machines, "m", true).unwrap();
    assert!(store::find(&machines, "m").unwrap().clipboard_shared);
    assert!(store::clipboard_enabled(&file));
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(kept["clipboard"], true);
    assert_eq!(kept["cores"], 2, "every other setting stays");
    set_enabled(&machines, "m", false).unwrap();
    assert!(!store::find(&machines, "m").unwrap().clipboard_shared);
    assert!(set_enabled(&machines, "nobody", true).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_guests_rich_item_reaches_the_mac_rewritten_or_as_text_alone() {
    let item = b"link\0{\\rtf1 {\\field{\\*\\fldinst HYPERLINK \"file:///x\"}{\\fldrslt link}}{\\pict 00}}";
    let (text, rich) = rich_from_guest(item, false).unwrap();
    assert_eq!((text.as_str(), rich.as_deref()), ("link", Some(&b"link\0{\\rtf1 {link}}"[..])));
    assert_eq!(rich_from_guest(item, true).unwrap(), ("link".to_string(), None));
    assert_eq!(rich_from_guest(b"t\0{\\rtf1 \\bin1 x}", false).unwrap(), ("t".to_string(), None));
    assert!(rich_from_guest(b"{\\rtf1 no text}", false).is_none());
}

#[test]
fn the_plain_text_limit_is_off_unless_set_and_leaves_the_other_settings() {
    let (root, machines) = a_machine();
    let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
    assert!(!plain_text_only(&file));
    set_enabled(&machines, "m", true).unwrap();
    set_plain_text_only(&machines, "m", true).unwrap();
    assert!(plain_text_only(&file) && switched_on(&file));
    set_plain_text_only(&machines, "m", false).unwrap();
    assert!(!plain_text_only(&file) && switched_on(&file));
    assert!(!plain_text_only(&root.join("nothing.json")), "no file is off");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn while_off_nothing_is_offered_or_taken_and_it_goes_on_when_turned_on() {
    let (root, machines) = a_machine();
    let file = store::default_folder_of(&machines, "m").join(MACHINE_FILE);
    let path = root.join("clip.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let clipboard = Clipboard::open(path, file);
    let (mut guest, _) = listener.accept().unwrap();
    guest.set_read_timeout(Some(Duration::from_millis(700))).unwrap();
    let mut lines = BufReader::new(guest.try_clone().unwrap());
    assert!(!clipboard.enabled());
    // The guest says hello and copies something; the Mac copies something.
    guest.write_all(b"{\"hello\":1}\n{\"text\":\"from the guest\"}\n").unwrap();
    thread::sleep(Duration::from_millis(300));
    clipboard.offer("from the Mac");
    let mut line = String::new();
    assert!(lines.read_line(&mut line).is_err(), "nothing was sent while off: {line:?}");
    assert_eq!(clipboard.take(), None);
    // On: what the Mac copies goes, as the guest's hello was noted while off.
    set_enabled(&machines, "m", true).unwrap();
    clipboard.offer("from the Mac");
    guest.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    line.clear();
    lines.read_line(&mut line).unwrap();
    assert_eq!(line, "{\"text\":\"from the Mac\"}\n");
    // What the guest copied while off was not kept, and what it copies now comes.
    assert_eq!(clipboard.take(), None);
    guest.write_all(b"{\"text\":\"now\"}\n").unwrap();
    let waited = Instant::now();
    while clipboard.take().as_deref() != Some("now") {
        assert!(waited.elapsed() < Duration::from_secs(10), "nothing came from the guest");
        thread::sleep(Duration::from_millis(20));
    }
    // Off again: what is waiting is not given.
    guest.write_all(b"{\"text\":\"late\"}\n").unwrap();
    thread::sleep(Duration::from_millis(300));
    set_enabled(&machines, "m", false).unwrap();
    assert_eq!(clipboard.take(), None);
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

/// A guest's end of version 2 on a socket the clipboard connects to, as QEMU hands it on.
struct Guest {
    socket: UnixStream,
    lines: BufReader<UnixStream>,
}

impl Guest {
    fn accept(listener: &UnixListener, hello: &[u8]) -> Guest {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut guest = Guest { lines: BufReader::new(socket.try_clone().unwrap()), socket };
        guest.send(hello);
        guest
    }

    fn send(&mut self, bytes: &[u8]) {
        self.socket.write_all(bytes).unwrap();
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        line
    }

    fn body(&mut self, bytes: usize) -> Vec<u8> {
        let mut body = vec![0; bytes];
        self.lines.read_exact(&mut body).unwrap();
        body
    }

    /// The next data header's length and checksum, and its body.
    fn data(&mut self) -> (u64, Vec<u8>) {
        let line = self.line();
        let wire::Word::Data { id, bytes, sha256, .. } = wire::word(line.trim_end()) else {
            panic!("{line}")
        };
        let body = self.body(bytes as usize);
        assert_eq!(wire::sha256(&body), sha256);
        (id, body)
    }

    /// Answers the Mac's `want` with these bytes, under this checksum.
    fn answer(&mut self, body: &[u8], sum: &[u8; 32]) {
        let line = self.line();
        let wire::Word::Want { id, .. } = wire::word(line.trim_end()) else { panic!("{line}") };
        self.send(wire::data_line(id, wire::PNG, body.len() as u64, sum).as_bytes());
        self.send(body);
    }
}

const NEW_HELLO: &[u8] = b"{\"hello\":2,\"kinds\":[\"text\",\"image/png\"]}\n";

fn png(fill: u8, len: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(len, fill);
    bytes
}

/// A folder with a socket path and a settings file of its own, so one test can turn it off.
fn a_port(on: bool) -> (PathBuf, UnixListener, PathBuf) {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("gh-clip2-{}-{number}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let settings = root.join("machine.json");
    std::fs::write(&settings, format!("{{\"clipboard\":{on}}}")).unwrap();
    let listener = UnixListener::bind(root.join("clip.sock")).unwrap();
    (root, listener, settings)
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let waited = Instant::now();
    while !done() {
        assert!(waited.elapsed() < Duration::from_secs(10), "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn running_port_rechecks_directions_and_revokes_prepared_copies() {
    let (root, listener, settings) = a_port(true);
    let cb = Clipboard::open(root.join("clip.sock"), settings.clone());
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    let prepared = cb.begin_transfer(Arc::default()).unwrap();
    std::fs::write(&settings, r#"{"clipboard":true,"clipboard_to_guest":"off"}"#).unwrap();
    assert!(cb.send_transfer("text", b"before".to_vec(), prepared).is_err());
    assert!(cb.send_item("text", b"after".to_vec()).is_err());
    cb.offer("blocked legacy text");
    assert_eq!(cb.offer_image(png(1, 100)), Err(ImageRefused::Off));
    guest.send(b"{\"text\":\"inbound\"}\n");
    until("the incoming copy", || cb.take().as_deref() == Some("inbound"));
    std::fs::write(&settings, r#"{"clipboard":true,"clipboard_to_mac":false}"#).unwrap();
    guest.send(b"{\"text\":\"ignored\"}\n{\"offer\":{\"id\":7,\"kind\":\"image/png\"}}\n");
    let id = cb.send_item(PNG, png(2, 100)).unwrap();
    assert_eq!(guest.data().0, id);
    guest.send(format!("{{\"took\":{id}}}\n").as_bytes());
    until("the receipt", || cb.delivery(id).is_some());
    assert!(cb.take().is_none() && cb.take_offer().is_none());
    drop(cb);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn images_go_both_ways_with_a_new_helper_and_not_round_again() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    clipboard.offer("before");
    until("the offer is looked at", || locked(&clipboard.shared).texts().last_text() == Some("before"));
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    assert_eq!(guest.line(), "{\"text\":\"before\"}\n");
    until("the hello is heard", || clipboard.takes_images());
    // Mac → guest, eager, with the guest's word that it took it.
    let image = png(7, 3 << 20);
    let id = clipboard.offer_image(image.clone()).unwrap();
    let (sent, body) = guest.data();
    assert_eq!((sent, &body), (id, &image));
    guest.send(format!("{{\"took\":{id}}}\n").as_bytes());
    until("the guest's word", || clipboard.delivery(id).is_some());
    assert_eq!(clipboard.delivery(id), Some(Ok(())));
    // The same image again (the guest's echo, or the Mac's clipboard read again) does not go.
    assert!(clipboard.offer_image(image).is_ok());
    clipboard.offer("after");
    assert_eq!(guest.line(), "{\"text\":\"after\"}\n", "no image went before the text");
    // Guest → Mac, lazy: an offer, then the bytes when asked.
    guest.send(b"{\"offer\":{\"id\":40,\"kind\":\"image/png\"}}\n");
    let mut offer = None;
    until("the offer", || {
        offer = clipboard.take_image_offer();
        offer.is_some()
    });
    assert_eq!(offer.unwrap().id, 40);
    let theirs = png(9, 1 << 20);
    let answering = {
        let theirs = theirs.clone();
        thread::spawn(move || {
            guest.answer(&theirs, &wire::sha256(&theirs));
            guest
        })
    };
    assert_eq!(*clipboard.fetch(40, Duration::from_secs(10)).unwrap(), theirs);
    let mut guest = answering.join().unwrap();
    // It is on the Mac's clipboard now: offering it back sends nothing, the next text does.
    assert!(clipboard.offer_image(theirs).is_ok());
    clipboard.offer("last");
    assert_eq!(guest.line(), "{\"text\":\"last\"}\n");
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_old_helper_gets_text_alone_and_no_word_of_version_2() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let mut guest = Guest::accept(&listener, b"{\"hello\":1}\n");
    until("the hello is heard", || clipboard.guest_version() == 1);
    clipboard.offer("t");
    assert_eq!(guest.line(), "{\"text\":\"t\"}\n");
    assert!(!clipboard.takes_images());
    let id = clipboard.offer_image(png(1, 100)).unwrap();
    clipboard.offer("u");
    assert_eq!(guest.line(), "{\"text\":\"u\"}\n", "the image was not sent");
    assert_eq!(clipboard.delivery(id), None);
    // The old helper's offers are not heard; the Mac asks nothing.
    guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n{\"text\":\"g\"}\n");
    until("the text", || clipboard.take().as_deref() == Some("g"));
    assert_eq!(clipboard.take_image_offer(), None);
    assert_eq!(clipboard.fetch(1, Duration::from_millis(100)), Err(FetchError::NoOffer));
    drop(clipboard);
    guest.socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut rest = Vec::new();
    let _ = guest.lines.read_to_end(&mut rest);
    assert!(rest.is_empty(), "nothing more: {:?}", String::from_utf8_lossy(&rest));
    let _ = std::fs::remove_dir_all(&root);
}

/// Each restart hello is answered, and the answers wait for the writing thread: a guest
/// that floods them without reading is cut off, and the next connection works.
#[test]
fn a_flood_of_restart_hellos_ends_the_connection_and_not_the_port() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let (mut flood, _) = listener.accept().unwrap();
    flood.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    flood.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = b"{\"hello\":2,\"start\":true}\n";
    // Written without reading one answer. The host may hang up before all of it is written.
    let started = Instant::now();
    let _ = flood.write_all(&hello.repeat(20_000));
    let mut answers = Vec::new();
    let _ = flood.read_to_end(&mut answers);
    let answered = answers.iter().filter(|&&byte| byte == b'\n').count();
    assert!(answered < 20_000, "every hello of the flood was answered");
    // Cut off by the count of waiting answers, not by a write that timed out with the queue
    // still growing behind it.
    assert!(started.elapsed() < WRITE_TIMEOUT, "the flood ended only with the write timeout");
    assert!(clipboard.shared.answers_waiting.load(Ordering::Acquire) <= MOST_ANSWERS_WAITING);
    drop(flood);
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    until("the queue to drain", || clipboard.shared.answers_waiting.load(Ordering::Acquire) == 0);
}

#[test]
fn a_wrong_checksum_fails_the_fetch_and_the_port_goes_on() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n");
    until("the offer", || clipboard.take_image_offer().is_some());
    let theirs = png(3, 5000);
    let answering = thread::spawn(move || {
        guest.answer(&theirs, &wire::sha256(b"something else"));
        guest
    });
    assert_eq!(clipboard.fetch(1, Duration::from_secs(10)), Err(FetchError::BadSum));
    let mut guest = answering.join().unwrap();
    clipboard.offer("still here");
    assert_eq!(guest.line(), "{\"text\":\"still here\"}\n", "same connection");
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_header_above_the_cap_or_a_body_cut_off_ends_only_that_connection() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    // Above the cap: the Mac reads no body and hangs up.
    guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n");
    until("the offer", || clipboard.take_image_offer().is_some());
    let answering = thread::spawn(move || {
        let line = guest.line();
        assert!(line.starts_with("{\"want\""), "{line}");
        let header = format!(
            "{{\"data\":{{\"id\":1,\"kind\":\"image/png\",\"bytes\":{},\"sha256\":\"{}\"}}}}\n",
            MOST_DATA + 1,
            "0".repeat(64)
        );
        guest.send(header.as_bytes());
        let _ = guest.socket.write_all(&vec![0; 1 << 20]);
        let mut rest = Vec::new();
        let _ = guest.lines.read_to_end(&mut rest);
        rest
    });
    let started = Instant::now();
    assert_eq!(clipboard.fetch(1, Duration::from_secs(10)), Err(FetchError::Ended));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(answering.join().unwrap().is_empty(), "the Mac hung up and sent nothing more");
    // The next connection works, text first.
    clipboard.offer("again");
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    assert_eq!(guest.line(), "{\"text\":\"again\"}\n");
    // A body cut off in the middle: the connection ends at once, not at a timeout.
    guest.send(b"{\"offer\":{\"id\":2,\"kind\":\"image/png\"}}\n");
    until("the offer", || clipboard.take_image_offer().is_some());
    let answering = thread::spawn(move || {
        let line = guest.line();
        assert!(line.starts_with("{\"want\""), "{line}");
        let theirs = png(1, 100_000);
        guest.send(wire::data_line(2, wire::PNG, 100_000, &wire::sha256(&theirs)).as_bytes());
        guest.send(&theirs[..50_000]);
        guest.socket.shutdown(Shutdown::Both).unwrap();
    });
    let started = Instant::now();
    assert_eq!(clipboard.fetch(2, Duration::from_secs(10)), Err(FetchError::Ended));
    assert!(started.elapsed() < Duration::from_secs(5));
    answering.join().unwrap();
    // The guest's image was newer than "again", so the next hello gets no text; a new one goes.
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    until("the hello is heard", || clipboard.takes_images());
    clipboard.offer("third");
    assert_eq!(guest.line(), "{\"text\":\"third\"}\n");
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_guest_that_never_answers_is_given_up_on_and_its_late_answer_is_read_past() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line());
    guest.send(b"{\"offer\":{\"id\":3,\"kind\":\"image/png\"}}\n");
    until("the offer", || clipboard.take_image_offer().is_some());
    let started = Instant::now();
    assert_eq!(clipboard.fetch(3, Duration::from_millis(300)), Err(FetchError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(2));
    let theirs = png(2, 70_000);
    guest.answer(&theirs, &wire::sha256(&theirs));
    clipboard.offer("same connection");
    assert_eq!(guest.line(), "{\"text\":\"same connection\"}\n");
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn while_off_no_image_goes_or_is_fetched() {
    let (root, listener, settings) = a_port(false);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings.clone());
    let mut guest = Guest::accept(&listener, NEW_HELLO);
    assert_eq!(guest.line(), wire::hello_line(), "the hello says nothing of the clipboard");
    assert_eq!(clipboard.offer_image(png(1, 100)), Err(ImageRefused::Off));
    guest.send(b"{\"offer\":{\"id\":1,\"kind\":\"image/png\"}}\n");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(clipboard.take_image_offer(), None);
    assert_eq!(clipboard.fetch(1, Duration::from_secs(1)), Err(FetchError::Off));
    // On: an offer made now is heard and fetched; then off while the bytes come: dropped.
    std::fs::write(&settings, r#"{"clipboard":true}"#).unwrap();
    guest.send(b"{\"offer\":{\"id\":2,\"kind\":\"image/png\"}}\n");
    until("the offer", || clipboard.take_image_offer().is_some());
    let line_and_off = {
        let settings = settings.clone();
        thread::spawn(move || {
            let line = guest.line();
            std::fs::write(&settings, r#"{"clipboard":false}"#).unwrap();
            let theirs = png(5, 1000);
            let wire::Word::Want { id, .. } = wire::word(line.trim_end()) else { panic!("{line}") };
            guest.send(wire::data_line(id, wire::PNG, 1000, &wire::sha256(&theirs)).as_bytes());
            guest.send(&theirs);
        })
    };
    assert_eq!(clipboard.fetch(2, Duration::from_secs(10)), Err(FetchError::Off));
    line_and_off.join().unwrap();
    assert_eq!(clipboard.offer_image(png(1, 100)), Err(ImageRefused::Off));
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn explicit_transfers_belong_to_one_helper_and_report_written_bytes() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let hello = wire::extended_hello();
    let mut guest = Guest::accept(&listener, hello.as_bytes());
    assert_eq!(guest.line(), hello);
    let begin = || clipboard.begin_transfer(Arc::default()).unwrap();
    let waiting = begin();
    let old = begin();
    let id = clipboard.send_transfer(DROP, vec![2; 300_000], old.clone()).unwrap();
    assert_eq!(guest.data(), (id, vec![2; 300_000]));
    assert_eq!(old.progress(), (300_000, 300_000));
    guest.send(hello.replacen('{', "{\"start\":true,", 1).as_bytes());
    assert_eq!(guest.line(), hello);
    assert!(old.wait(id, false, Duration::ZERO).is_err());
    assert!(clipboard.send_transfer(DROP, vec![3], waiting).is_err());
    for _ in 0..2 {
        let copy = begin();
        let id = clipboard.send_transfer("text", b"sample".to_vec(), copy.clone()).unwrap();
        assert_eq!(guest.line(), "{\"text\":\"sample\"}\n");
        assert_eq!(copy.wait(id, true, Duration::from_secs(2)), Ok(()));
        assert!(clipboard.send_transfer("text", b"sample".to_vec(), copy).is_err());
    }
    let cancelled = begin();
    cancelled.cancel();
    assert!(clipboard.send_transfer(DROP, vec![1], cancelled).is_err());
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cancelled_drop_cannot_complete_or_replay_and_new_drop_is_acked() {
    let (root, listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let hello = wire::extended_hello();
    let mut guest = Guest::accept(&listener, hello.as_bytes());
    assert_eq!(guest.line(), hello);
    let stop = Arc::new(AtomicBool::new(false));
    let size = 4 << 20;
    clipboard.send_cancellable(DROP, vec![1; size], stop.clone()).unwrap();
    assert!(matches!(wire::word(&guest.line()), wire::Word::Data { .. }));
    stop.store(true, Ordering::Release);
    let mut partial = Vec::new();
    guest.lines.read_to_end(&mut partial).unwrap();
    assert!(partial.len() < size);
    let mut guest = Guest::accept(&listener, hello.as_bytes());
    assert_eq!(guest.line(), hello);
    let id = clipboard.send_item(DROP, vec![2; 300_000]).unwrap();
    assert_eq!(guest.data(), (id, vec![2; 300_000]));
    guest.send(format!("{{\"took\":{id}}}\n").as_bytes());
    assert_eq!(clipboard.wait_delivery(id, Duration::from_secs(2)), Ok(()));
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_cap_is_kept_on_the_macs_side_before_anything_moves() {
    let (root, _listener, settings) = a_port(true);
    let clipboard = Clipboard::open(root.join("clip.sock"), settings);
    let mut big = png(0, 8);
    big.resize(MOST_DATA as usize + 1, 0);
    assert_eq!(clipboard.offer_image(big), Err(ImageRefused::TooLarge));
    assert_eq!(clipboard.offer_image(b"GIF89a".to_vec()), Err(ImageRefused::NotPng));
    drop(clipboard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_port_answers_only_with_a_hello() {
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("clip.sock");
    let wait = Duration::from_millis(200);
    assert!(!answers(&path, wait), "nobody is there");
    let listener = UnixListener::bind(&path).unwrap();
    // The machine has the port, and no helper opens it.
    assert!(!answers(&path, wait));
    let guest = thread::spawn(move || {
        let _unheard = listener.accept().unwrap();
        let (mut port, _) = listener.accept().unwrap();
        port.write_all(b"{\"text\":\"x\"}\n{\"hello\":2,\"kinds\":[]}\n").unwrap();
    });
    assert!(answers(&path, Duration::from_secs(5)));
    guest.join().unwrap();
}

#[test]
fn a_guest_that_writes_a_byte_at_a_time_does_not_hold_the_port_check_up() {
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("clip.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let guest = thread::spawn(move || {
        let (mut port, _) = listener.accept().unwrap();
        while port.write_all(b"x").is_ok() {
            thread::sleep(Duration::from_millis(20));
        }
    });
    let began = Instant::now();
    assert!(!answers(&path, Duration::from_millis(300)));
    assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
    guest.join().unwrap();
}
