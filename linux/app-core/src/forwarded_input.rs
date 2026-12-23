//! The keyboard and pointer of an Ubuntu guest on the GPU. Its desktop runs on the forwarded card, where
//! QEMU's own input has no way in, so these go down a serial port to the guest's session, a line each.
//! Nothing here ever waits, for the same reason as QEMU's input. The lines are the shared ones
//! (`guesthouse_frames_core::input`), which the Windows host's viewer sends too.
//!
//! Text for the session's clipboard goes down the same port, and that does wait: it is asked for
//! once, not sent a hundred times a second, and the session answers it. `guest/linux/cast/
//! fwdcast_clipboard.c` has the lines.

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::own_socket::{self, Full};
use crate::text::base64_encode;

use guesthouse_frames_core::input::{
    AXIS_VERTICAL, BUTTON_EXTRA, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, BUTTON_SIDE, Input,
};

/// The longest piece of a text in one line, in base64: the session reads lines of under 4096 bytes.
const CLIPBOARD_PIECE: usize = 3000;
/// How long the session gets to take a text and say so.
const CLIPBOARD_WAIT: Duration = Duration::from_secs(3);

/// What became of a text sent for the session's clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardAnswer {
    /// The session has it as its selection.
    Set,
    /// The session answered that it did not take it.
    Refused,
    /// No answer: a guest whose parts are from before this, nobody signed in, or another client of
    /// the port, as QEMU serves one at a time.
    Silent,
}

pub struct ForwardedInput {
    stream: UnixStream,
    alive: bool,
}

impl ForwardedInput {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let (stream, _) = own_socket::connect(path, Full::Wait)?;
        Ok(Self { stream, alive: true })
    }

    pub fn alive(&self) -> bool {
        self.alive
    }

    /// A line that can't go now is dropped: the next motion says the same thing, and a late key press
    /// is worse than a lost one.
    fn send(&mut self, input: Input) {
        let text = format!("{}\n", input.line());
        let flags = rustix::net::SendFlags::DONTWAIT | rustix::net::SendFlags::NOSIGNAL;
        match rustix::net::send(&self.stream, text.as_bytes(), flags).map_err(io::Error::from) {
            Err(error) if error.kind() != ErrorKind::WouldBlock => self.alive = false,
            _ => {}
        }
    }

    /// `x` and `y` are in the picture's own pixels.
    pub fn move_to(&mut self, x: f64, y: f64) {
        self.send(Input::MoveTo { x, y });
    }

    pub fn button(&mut self, name: &str, down: bool) {
        let code = match name {
            "right" => BUTTON_RIGHT,
            "middle" => BUTTON_MIDDLE,
            "side" => BUTTON_SIDE,
            "extra" => BUTTON_EXTRA,
            _ => BUTTON_LEFT,
        };
        self.send(Input::Button { code, down });
    }

    pub fn key(&mut self, code: u32, down: bool) {
        self.send(Input::Key { code, down });
    }

    pub fn scroll(&mut self, steps: i32) {
        self.send(Input::Scroll { axis: AXIS_VERTICAL, steps });
    }

    /// Sends `text` for the session's clipboard and waits for the session to say it took it.
    pub fn set_clipboard(&mut self, text: &str) -> ClipboardAnswer {
        self.send_text_for(text, CLIPBOARD_WAIT)
    }

    fn send_text_for(&mut self, text: &str, wait: Duration) -> ClipboardAnswer {
        // An answer nobody read, to a text sent before, is not this one's.
        let _ = self.stream.set_nonblocking(true);
        while matches!(self.stream.read(&mut [0u8; 256]), Ok(read) if read > 0) {}
        let _ = self.stream.set_nonblocking(false);

        let encoded = base64_encode(text.as_bytes());
        let mut lines = String::from("c -\n");
        for piece in encoded.as_bytes().chunks(CLIPBOARD_PIECE) {
            lines.push_str("c + ");
            lines.push_str(&String::from_utf8_lossy(piece));
            lines.push('\n');
        }
        let done = format!("c = {}", text.len());
        lines.push_str(&done);
        lines.push('\n');
        let _ = self.stream.set_write_timeout(Some(wait));
        let sent = self.stream.write_all(lines.as_bytes());
        let _ = self.stream.set_write_timeout(None);
        if let Err(error) = sent {
            self.alive = !matches!(error.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset);
            return ClipboardAnswer::Silent;
        }
        let answer = self.read_line(Instant::now() + wait);
        match answer.as_deref() {
            Some(line) if line == done => ClipboardAnswer::Set,
            Some(_) => ClipboardAnswer::Refused,
            None => ClipboardAnswer::Silent,
        }
    }

    /// One line from the session, without its end, if a whole one comes in time.
    fn read_line(&mut self, until: Instant) -> Option<String> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while line.len() < 64 {
            let left = until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())?;
            let _ = self.stream.set_read_timeout(Some(left));
            let read = self.stream.read(&mut byte);
            let _ = self.stream.set_read_timeout(None);
            match read {
                Ok(1) if byte[0] == b'\n' => return String::from_utf8(line).ok(),
                Ok(1) => line.push(byte[0]),
                Ok(_) => {
                    self.alive = false;
                    return None;
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return None;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    self.alive = false;
                    return None;
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::net::Shutdown;
    use std::os::unix::net::UnixListener;

    #[test]
    fn each_event_is_a_line_the_session_reads() {
        let scratch = Scratch::new();
        let path = scratch.path("input.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut input = ForwardedInput::connect(&path).unwrap();
        let (mut session, _) = listener.accept().unwrap();
        input.move_to(12.5, 7.0);
        input.button("left", true);
        input.button("right", false);
        input.button("side", true);
        input.button("extra", false);
        input.key(30, true);
        input.scroll(-1);
        drop(input);
        let mut text = String::new();
        session.read_to_string(&mut text).unwrap();
        assert_eq!(text, "m 12.5 7.0\nb 272 1\nb 273 0\nb 275 1\nb 276 0\nk 30 1\na 0 -1\n");
    }

    /// A session that reads the clipboard's lines and answers with `answer`, or with what the last
    /// line asked for when `answer` is `None`. Gives back the text's base64 as it came.
    fn session_taking_a_text(
        listener: UnixListener,
        answer: Option<&'static str>,
    ) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let (mut session, _) = listener.accept().unwrap();
            session.write_all(b"c = 1\n").unwrap(); // left over from a text sent before
            std::thread::sleep(Duration::from_millis(50));
            let (mut gathered, mut seen) = (String::new(), String::new());
            let mut byte = [0u8; 1];
            loop {
                session.read_exact(&mut byte).unwrap();
                if byte[0] != b'\n' {
                    seen.push(byte[0] as char);
                    continue;
                }
                let line = std::mem::take(&mut seen);
                assert!(line.len() < 4096, "a line the session would drop");
                match line.split_at(3.min(line.len())) {
                    ("c -", "") => gathered.clear(),
                    ("c +", piece) => gathered.push_str(piece.trim_start()),
                    ("c =", _) => {
                        let said = answer.map_or(format!("{line}\n"), str::to_owned);
                        session.write_all(said.as_bytes()).unwrap();
                        return gathered;
                    }
                    other => panic!("not a clipboard line: {other:?}"),
                }
            }
        })
    }

    #[test]
    fn a_text_goes_in_short_lines_and_is_set_only_when_the_session_says_so() {
        let scratch = Scratch::new();
        let text = "zażółć 日本語 € ".repeat(400);
        for (answer, expected) in [
            (None, ClipboardAnswer::Set),
            (Some("c !\n"), ClipboardAnswer::Refused),
            (Some(""), ClipboardAnswer::Silent),
        ] {
            let path = scratch.path("clipboard.sock");
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).unwrap();
            let mut input = ForwardedInput::connect(&path).unwrap();
            let session = session_taking_a_text(listener, answer);
            std::thread::sleep(Duration::from_millis(20));
            // The silent session is not waited out here: the wait is the same code with more time.
            let took = if answer == Some("") {
                input.send_text_for(&text, Duration::from_millis(200))
            } else {
                input.set_clipboard(&text)
            };
            assert_eq!(took, expected);
            assert_eq!(session.join().unwrap(), base64_encode(text.as_bytes()));
        }
    }

    #[test]
    fn a_session_that_has_gone_is_noticed() {
        let scratch = Scratch::new();
        let path = scratch.path("input.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut input = ForwardedInput::connect(&path).unwrap();
        // Not a drop: a child another test is forking can hold a copy of the socket for a moment.
        listener.accept().unwrap().0.shutdown(Shutdown::Both).unwrap();
        input.key(1, true);
        input.key(1, false);
        assert!(!input.alive());
    }
}
