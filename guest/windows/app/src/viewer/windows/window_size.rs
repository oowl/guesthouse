//! Sizes the guest's screen to the viewer's window. It runs in the user's session with the user's
//! ordinary rights, as only a program there can change that screen.
//!
//! Windows only takes a size the monitor lists, and our monitor lists the modes its driver was given,
//! which only an administrator may do. So a new size takes two asks: this answers the first with the
//! modes the driver should have, the agent's script gives it those, and asks again with `listed`.

use super::{read_key, serve};
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

pub(crate) mod screen;
#[cfg(test)]
mod tests;

const PORT: u16 = 8768;
const LONGEST_REQUEST: usize = 4096;
const NO_DISPLAY: &str = "no driver display";
/// The monitor is away for about a tenth of a second. This is for a Windows that is busy.
const LIST_WAIT: Duration = Duration::from_millis(4000);
/// How long a whole connection may take, that wait among it.
const CONNECTION_TIME: Duration = Duration::from_secs(10);

pub fn run() -> i32 {
    let Some(key) = read_key() else { return 1 };
    let mut sizer = Sizer::new(LIST_WAIT);
    serve(SocketAddr::from((Ipv4Addr::LOCALHOST, PORT)), &key, CONNECTION_TIME, |link| {
        let request = link.read_line(LONGEST_REQUEST).and_then(|line| Request::parse(&line));
        if let Some(request) = request {
            link.send(&sizer.size(&mut screen::Windows, &request));
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: i32,
    pub height: i32,
    pub rate: i32,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}x{}x{}", self.width, self.height, self.rate)
    }
}

/// What is asked for: `WIDTH HEIGHT RATE MODES`, and `listed` after it once the driver has the mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub mode: Mode,
    /// The modes the host wants the driver to have, `WxHxR` with commas between, or nothing.
    pub modes: String,
    pub listed: bool,
}

impl Request {
    pub fn parse(line: &str) -> Option<Self> {
        let words: Vec<&str> = line.split(' ').collect();
        let (&[width, height, rate, modes], last) = words.split_first_chunk()?;
        let listed = match last {
            [] => false,
            [word] if word.eq_ignore_ascii_case("listed") => true,
            _ => return None,
        };
        let mode = Mode { width: to_int(width)?, height: to_int(height)?, rate: to_int(rate)? };
        Some(Self { mode, modes: modes.to_owned(), listed })
    }
}

/// A number as PowerShell gives an [int] parameter one from text: blanks around it passed over and
/// none at all as 0, a sign, decimal or 0x hex, and a fraction or exponent rounded half to even.
pub fn to_int(text: &str) -> Option<i32> {
    let text = text.trim();
    if text.is_empty() {
        return Some(0);
    }
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if let Some(hex) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        if hex.is_empty() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        // As a literal: up to 32 bits, an int, the top one its sign.
        let value = i64::from(u32::try_from(u64::from_str_radix(hex, 16).ok()?).ok()? as i32);
        return i32::try_from(if negative { -value } else { value }).ok();
    }
    let number = |byte: u8| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-');
    if !digits.starts_with(|c: char| c.is_ascii_digit() || c == '.') || !digits.bytes().all(number) {
        return None;
    }
    let value: f64 = digits.parse().ok()?;
    let value = if negative { -value } else { value }.round_ties_even();
    (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value).then_some(value as i32)
}

/// What the helper asks of Windows: the screen of the driver's display.
pub trait Screen {
    /// The driver's display, if it is the one Windows shows on.
    fn find(&mut self) -> Option<Vec<u16>>;
    fn lists(&mut self, display: &[u16], mode: Mode) -> bool;
    fn is(&mut self, display: &[u16], mode: Mode) -> bool;
    /// Whether an app has the screen in fullscreen.
    fn app_fullscreen(&mut self) -> bool;
    /// Switches the display to the mode, saved as its own; Windows' answer, 0 for done.
    fn set(&mut self, display: &[u16], mode: Mode) -> i32;
    /// A wait before looking again for the mode on a display that is away.
    fn pause(&mut self);
}

/// Answers the requests, and remembers what it needs from one to the next.
pub struct Sizer {
    list_wait: Duration,
    /// The last mode the driver was given for a request. The driver's list has to keep it: when the
    /// monitor comes back with a new list, Windows then goes on with this size, and not another first.
    last: Option<Mode>,
}

impl Sizer {
    /// `list_wait` is for how long a mode the driver was just given may take to be listed.
    pub fn new(list_wait: Duration) -> Self {
        Self { list_wait, last: None }
    }

    /// Does what is asked, if it can be done now; the answer. The host goes by its first word.
    pub fn size(&mut self, screen: &mut impl Screen, request: &Request) -> String {
        let mode = request.mode;
        let found = if request.listed {
            self.wait_until_listed(screen, mode)
        } else {
            screen.find().ok_or(NO_DISPLAY)
        };
        let display = match found {
            Ok(display) => display,
            Err(why) => return why.to_owned(),
        };
        let done = format!("set {}x{}", mode.width, mode.height);
        if screen.is(&display, mode) {
            return done;
        }
        // A game can close when the mode under it changes.
        if screen.app_fullscreen() {
            return "held by a fullscreen app".to_owned();
        }
        if !screen.lists(&display, mode) {
            return format!("modes {}", self.modes_for(request));
        }
        match screen.set(&display, mode) {
            0 => done,
            number => format!("refused {number}"),
        }
    }

    /// The display, once it lists the mode. The monitor goes away for a moment when its driver gets new
    /// modes, so the display is looked for anew each time.
    fn wait_until_listed(&mut self, screen: &mut impl Screen, mode: Mode) -> Result<Vec<u16>, &'static str> {
        let end = Instant::now() + self.list_wait;
        loop {
            let display = screen.find();
            let is_there = display.is_some();
            if let Some(display) = display.filter(|display| screen.lists(display, mode)) {
                self.last = Some(mode);
                return Ok(display);
            }
            if Instant::now() >= end {
                return Err(if is_there { "not listed" } else { NO_DISPLAY });
            }
            screen.pause();
        }
    }

    /// The host's modes as they came, and what is missing among them of the last one and the new one.
    fn modes_for(&self, request: &Request) -> String {
        let mut modes = request.modes.clone();
        for mode in self.last.into_iter().chain([request.mode]) {
            let mode = mode.to_string();
            if !modes.split(',').any(|listed| listed.eq_ignore_ascii_case(&mode)) {
                modes = format!("{modes},{mode}");
            }
        }
        modes
    }
}
