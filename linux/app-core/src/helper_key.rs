//! The key of a viewer's helper in the guest, and the app's end of the proof that both ends have it.
//!
//! Each start of a helper makes a new key in the guest, and the answer to the start brings it here. A
//! connection to the helper begins with a proof from each end, and the key itself is never sent, so a
//! program that took the helper's port learns nothing and can't answer in its place. The helper's end is
//! in `guest/windows/app/src/viewer.rs`, and `guest/windows/helper-link.ps1` describes both.

use crate::context::Context;
use crate::random::random_hex;
use guesthouse_daemon::slot::Slot;
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::hint::black_box;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The digits of a key, and of a nonce: 16 bytes in hex.
const HEX_DIGITS: usize = 32;
const NONCE_BYTES: usize = 16;
/// The longest line either end takes, as the guest's end has it.
const MOST_LINE_BYTES: usize = 256;
/// What SHA-256 works on at a time, which HMAC fits its key to.
const HMAC_BLOCK: usize = 64;
/// The first word of what each end signs, so one end's proof is never good as the other's.
const APP_WORD: &str = "caller";
const HELPER_WORD: &str = "helper";
const PRIVATE_FILE: u32 = 0o600;
const PRIVATE_FOLDER: u32 = 0o700;

/// Where the key of one helper is kept.
#[derive(Debug, Clone)]
pub struct HelperKey {
    file: PathBuf,
}

/// Held while a helper is started. Dropping it lets the next start go.
#[derive(Debug)]
pub struct StartHold {
    /// The kernel lets go of the lock when this closes, also if the app is killed.
    _lock: File,
}

impl HelperKey {
    /// The key of the helper `helper` in `slot`, or in the context's own slot.
    pub fn of(context: &Context, slot: Option<Slot>, helper: &str) -> Self {
        Self::in_file(context.notes_folder(slot).join(format!("{helper}.key")))
    }

    pub fn in_file(path: PathBuf) -> Self {
        Self { file: path }
    }

    /// The key as it is now. A new start of the helper changes it, so it's read for each connection.
    pub fn read(&self) -> Option<String> {
        let text = fs::read_to_string(&self.file).ok()?;
        let key = text.trim();
        (!key.is_empty()).then(|| key.to_owned())
    }

    /// Waits until no other start of this helper runs, in this process or any other of the app's.
    pub fn hold_starts(&self) -> io::Result<StartHold> {
        self.make_folder()?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(PRIVATE_FILE)
            .open(self.beside(".lock"))?;
        loop {
            match flock(&lock, FlockOperation::LockExclusive) {
                Ok(()) => return Ok(StartHold { _lock: lock }),
                Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Puts a new key in the place of the old one. Whoever reads meanwhile gets one of the two, whole.
    pub fn keep(&self, value: &str) -> io::Result<()> {
        if !is_hex(value) {
            return Err(io::Error::new(ErrorKind::InvalidInput, "the guest's answer holds no key"));
        }
        self.make_folder()?;
        let new = self.beside(&format!(".{}-{}.new", std::process::id(), random_hex::<8>()));
        // Made as new, so it has these rights from the start and is nobody else's file.
        let mut file = OpenOptions::new().write(true).create_new(true).mode(PRIVATE_FILE).open(&new)?;
        let kept =
            file.write_all(format!("{value}\n").as_bytes()).and_then(|()| fs::rename(&new, &self.file));
        if kept.is_err() {
            let _ = fs::remove_file(&new);
        }
        kept
    }

    /// The key's path with `end` added to its name.
    fn beside(&self, end: &str) -> PathBuf {
        let mut path = self.file.clone().into_os_string();
        path.push(end);
        path.into()
    }

    /// Makes the folder for this user alone if it isn't there. One that is stays as it is.
    fn make_folder(&self) -> io::Result<()> {
        match self.file.parent() {
            Some(folder) if folder != Path::new("") => {
                DirBuilder::new().recursive(true).mode(PRIVATE_FOLDER).create(folder)
            }
            _ => Ok(()),
        }
    }
}

/// Shows the helper at the other end of `stream` that this end has the key, and has it show the same.
/// `extra` is a word for the helper to go with the app's proof. The caller sets the stream's time limits,
/// and drops the stream after an error. Nothing after the helper's proof is read.
pub fn prove(stream: &mut (impl Read + Write), key: &str, extra: Option<&str>) -> io::Result<()> {
    let theirs = read_line(stream)?;
    if !is_hex(&theirs) {
        return Err(refused("what answered on the helper's port is not the helper"));
    }
    let ours = random_hex::<NONCE_BYTES>();
    let mut line = format!("{ours} {}", proof(key, APP_WORD, &theirs, &ours));
    if let Some(extra) = extra {
        line.push(' ');
        line.push_str(extra);
    }
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    if !same(&read_line(stream)?, &proof(key, HELPER_WORD, &ours, &theirs)) {
        return Err(refused("the helper did not show that it has the key"));
    }
    Ok(())
}

fn refused(why: &str) -> io::Error {
    io::Error::new(ErrorKind::ConnectionRefused, why)
}

/// One line without its end. It's read a byte at a time, as what follows it is for the caller.
fn read_line(stream: &mut impl Read) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                let why = "the helper closed the connection before it showed that it has the key";
                return Err(io::Error::new(ErrorKind::UnexpectedEof, why));
            }
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if line.len() == MOST_LINE_BYTES => {
                return Err(io::Error::new(ErrorKind::InvalidData, "the helper sent too long a line"));
            }
            Ok(_) => line.push(byte[0]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "the helper sent a line that is not text"))
}

/// Whether the text has the form of a key, which is a nonce's too.
fn is_hex(text: &str) -> bool {
    text.len() == HEX_DIGITS && text.bytes().all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'))
}

/// The proof of the end `word` names. The nonce of the end it is for comes before its own.
fn proof(key: &str, word: &str, reader_nonce: &str, own_nonce: &str) -> String {
    let signed = hmac_sha256(key.as_bytes(), format!("{word} {reader_nonce} {own_nonce}").as_bytes());
    signed.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// HMAC as RFC 2104 has it, with SHA-256.
fn hmac_sha256(key: &[u8], text: &[u8]) -> [u8; 32] {
    let mut inner = [0x36; HMAC_BLOCK];
    let mut outer = [0x5c; HMAC_BLOCK];
    let mut mix_in = |key: &[u8]| {
        for (at, byte) in key.iter().enumerate() {
            inner[at] ^= byte;
            outer[at] ^= byte;
        }
    };
    if key.len() > HMAC_BLOCK {
        mix_in(&Sha256::digest(key))
    } else {
        mix_in(key)
    }
    let first = Sha256::new().chain_update(inner).chain_update(text).finalize();
    Sha256::new().chain_update(outer).chain_update(first).finalize().into()
}

/// Whether the two are the same, in a time that doesn't tell how much of `given` was right.
fn same(given: &str, wanted: &str) -> bool {
    if given.len() != wanted.len() {
        return false;
    }
    let differing = given.bytes().zip(wanted.bytes()).fold(0, |found, (a, b)| black_box(found | (a ^ b)));
    differing == 0
}

pub mod stand_in {
    //! The helper's end, for tests.

    use super::*;
    use std::net::TcpStream;

    /// Does what a helper with `key` does on a new connection, and gives the words the app sent after its
    /// proof. None if the app didn't show that it has the key, and then it's sent nothing more.
    pub fn answer(stream: &mut TcpStream, key: &str) -> Option<Vec<String>> {
        let ours = random_hex::<NONCE_BYTES>();
        stream.write_all(format!("{ours}\n").as_bytes()).ok()?;
        let line = read_line(stream).ok()?;
        let mut words = line.split(' ');
        let (theirs, given) = (words.next()?, words.next()?);
        if !same(given, &proof(key, APP_WORD, &ours, theirs)) {
            return None;
        }
        stream.write_all(format!("{}\n", proof(key, HELPER_WORD, theirs, &ours)).as_bytes()).ok()?;
        Some(words.map(str::to_owned).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc::channel;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const KEY: &str = "00112233445566778899aabbccddeeff";
    const LATER_KEY: &str = "ffeeddccbbaa99887766554433221100";
    /// Long enough for a thread that is let go, and short enough to wait for one that isn't.
    const MOMENT: Duration = Duration::from_millis(200);
    const PATIENCE: Duration = Duration::from_secs(20);

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn hmac_gives_the_answers_of_rfc_4231() {
        let short = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(hex(&short), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        let long = hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First");
        assert_eq!(hex(&long), "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
    }

    fn rights(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_kept_key_is_read_back_and_is_this_users_alone() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let key = HelperKey::of(&context, None, "files");
        let folder = context.notes_folder(None);
        assert!(!folder.exists());
        key.keep(KEY).unwrap();
        assert_eq!(key.read().as_deref(), Some(KEY));
        assert_eq!(fs::read_to_string(folder.join("files.key")).unwrap(), format!("{KEY}\n"));
        assert_eq!(rights(&folder.join("files.key")), 0o600);
        assert_eq!(rights(&folder), 0o700);
        key.keep(LATER_KEY).unwrap();
        assert_eq!(key.read().as_deref(), Some(LATER_KEY));
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1, "nothing is left beside it");
    }

    #[test]
    fn what_is_no_key_is_refused_and_the_one_before_stays() {
        let scratch = Scratch::new();
        let key = HelperKey::in_file(scratch.path("notes/files.key"));
        assert!(key.keep("NOT-A-KEY").is_err());
        assert!(!scratch.path("notes").exists(), "nothing is touched for it");
        key.keep(KEY).unwrap();
        let with_line_end = format!("{KEY}\n");
        for wrong in ["", &KEY[1..], &KEY.to_uppercase(), &KEY.replace('0', "g"), &with_line_end] {
            assert!(key.keep(wrong).is_err(), "{wrong:?}");
        }
        assert_eq!(key.read().as_deref(), Some(KEY));
    }

    #[test]
    fn a_key_that_can_not_be_put_in_its_place_leaves_nothing_behind() {
        let scratch = Scratch::new();
        // A folder in the key's place, which no file can be renamed over.
        scratch.write("notes/files.key/x", "");
        assert!(HelperKey::in_file(scratch.path("notes/files.key")).keep(KEY).is_err());
        assert_eq!(fs::read_dir(scratch.path("notes")).unwrap().count(), 1);
    }

    #[test]
    fn no_file_and_an_empty_one_are_no_key_and_a_line_end_is_not_part_of_one() {
        let scratch = Scratch::new();
        let key = HelperKey::in_file(scratch.path("files.key"));
        assert_eq!(key.read(), None);
        for (text, found) in [("", None), ("\n", None), ("another token\r\n", Some("another token"))] {
            scratch.write("files.key", text);
            assert_eq!(key.read().as_deref(), found, "{text:?}");
        }
    }

    #[test]
    fn a_second_start_of_a_helper_waits_for_the_first_and_another_helpers_does_not() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let key = HelperKey::of(&context, None, "files");
        let first = key.hold_starts().unwrap();
        let lock = context.notes_folder(None).join("files.key.lock");
        assert_eq!(rights(&lock), 0o600);
        drop(HelperKey::of(&context, None, "app-windows").hold_starts().unwrap());
        let (sender, held) = channel();
        let second = thread::spawn(move || {
            let hold = key.hold_starts().unwrap();
            sender.send(()).unwrap();
            drop(hold);
        });
        assert!(held.recv_timeout(MOMENT).is_err(), "it waits");
        drop(first);
        held.recv_timeout(PATIENCE).unwrap();
        second.join().unwrap();
        assert!(lock.exists());
    }

    /// A connection whose other end `helper` has, on a thread.
    fn connected<T: Send + 'static>(
        helper: impl FnOnce(TcpStream) -> T + Send + 'static,
    ) -> (TcpStream, JoinHandle<T>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let other = listener.accept().unwrap().0;
        other.set_read_timeout(Some(PATIENCE)).unwrap();
        (stream, thread::spawn(move || helper(other)))
    }

    #[test]
    fn ends_with_the_same_key_agree_and_what_follows_is_left_for_the_caller() {
        for (key, extra, words) in [(KEY, Some("side"), vec!["side"]), ("another token", None, vec![])] {
            let (mut stream, helper) = connected(move |mut stream| {
                let words = stand_in::answer(&mut stream, key);
                stream.write_all(b"hello\nmore").unwrap();
                words
            });
            prove(&mut stream, key, extra).unwrap();
            assert_eq!(helper.join().unwrap().unwrap(), words);
            let mut rest = String::new();
            stream.read_to_string(&mut rest).unwrap();
            assert_eq!(rest, "hello\nmore");
        }
    }

    #[test]
    fn ends_with_different_keys_refuse_each_other() {
        let (mut stream, helper) = connected(|mut stream| stand_in::answer(&mut stream, LATER_KEY));
        let error = prove(&mut stream, KEY, None).unwrap_err();
        assert_eq!(helper.join().unwrap(), None);
        assert!(error.to_string().contains("closed the connection"), "{error}");
    }

    /// What `prove` makes of a program that says `first`, and `second` once it has a line, with
    /// everything the app sent it.
    fn against(first: &str, second: &str) -> (io::Error, String) {
        let (first, second) = (first.to_owned(), second.to_owned());
        let (mut stream, other) = connected(move |mut stream| {
            stream.write_all(first.as_bytes()).unwrap();
            let line = read_line(&mut stream).unwrap_or_default();
            // The app may be gone by now.
            let _ = stream.write_all(second.as_bytes());
            line
        });
        let error = prove(&mut stream, KEY, None).unwrap_err();
        drop(stream);
        (error, other.join().unwrap())
    }

    #[test]
    fn a_program_without_the_key_is_refused() {
        let nonce = "0123456789abcdef0123456789abcdef\r\n";
        for made_up in [format!("{}\n", "0".repeat(64)), "\n".to_owned()] {
            let (error, sent) = against(nonce, &made_up);
            assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
            assert!(error.to_string().contains("did not show that it has the key"), "{error}");
            assert!(!sent.contains(KEY) && sent.len() == 97, "a nonce and a proof: {sent}");
        }
        // The app's own proof sent back is no proof of the helper's.
        let (mut stream, other) = connected(move |mut stream| {
            stream.write_all(nonce.as_bytes()).unwrap();
            let line = read_line(&mut stream).unwrap();
            stream.write_all(format!("{}\n", line.split(' ').nth(1).unwrap()).as_bytes()).unwrap();
        });
        assert_eq!(prove(&mut stream, KEY, None).unwrap_err().kind(), ErrorKind::ConnectionRefused);
        other.join().unwrap();
    }

    #[test]
    fn a_program_that_says_no_nonce_is_sent_nothing() {
        for first in ["HTTP/1.1 400 Bad Request\r\n", "\n", "0123456789ABCDEF0123456789ABCDEF\n"] {
            let (error, sent) = against(first, "");
            assert_eq!(error.kind(), ErrorKind::ConnectionRefused, "{first:?}");
            assert_eq!(sent, "", "{first:?}");
        }
    }

    #[test]
    fn a_line_too_long_one_that_is_not_text_and_an_early_end_are_errors() {
        let kind = |sent: &[u8]| read_line(&mut &sent[..]).unwrap_err().kind();
        assert_eq!(kind(&[b'a'; 10_000]), ErrorKind::InvalidData);
        assert_eq!(kind(b"\xff\xfe\n"), ErrorKind::InvalidData);
        assert_eq!(kind(b"0123"), ErrorKind::UnexpectedEof);
        let longest = format!("{}\n", "a".repeat(MOST_LINE_BYTES));
        assert_eq!(read_line(&mut longest.as_bytes()).unwrap().len(), MOST_LINE_BYTES);
        let (error, sent) = against(&"a".repeat(MOST_LINE_BYTES + 1), "");
        assert_eq!((error.kind(), sent.as_str()), (ErrorKind::InvalidData, ""));
    }
}
