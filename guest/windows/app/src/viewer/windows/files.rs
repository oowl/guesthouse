//! In place of files.ps1: runs in the user's session while a viewer is open, as only a program there
//! can start a drag or see one. It takes files dropped on the viewer and starts a real Windows drag
//! of them under the pointer, and it hands over the files of a drag that leaves the screen. No one
//! but the host is answered, and only with the proof that it has the key of this start.
//!
//! The host's end is the Linux app's `guest_files`. It asks one thing a connection, each served on a
//! thread of its own, as a file can take a while and the host asks how a drag is going meanwhile:
//!   hello                          files 1
//!   put DROP NAME LENGTH, the bytes  ok
//!   folder DROP NAME               ok
//!   drag DROP                      shown, covered, busy or empty
//!   wait started|ended MS          how the drag stands
//!   keep DROP                      desktop
//!   cancel DROP                    ok
//!   catch MS                       none, or files and a line for each entry: KIND SIZE NAME
//!   get NAME                       ok LENGTH and the bytes, or gone
//! Names are in Base64. What goes wrong is answered `failed WHY`, and what isn't asked for `unknown`.

use super::{nonce, read_key};
use crate::viewer::{LONGEST_PROOF, answer_to_caller};
#[cfg(test)]
use crate::viewer::{proof, proof_holds};
use dropped::Dropped;
use offer::Offer;
use std::fs::{self, OpenOptions};
use std::io;
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};

mod com;
mod dropped;
mod offer;
mod screen;
#[cfg(test)]
mod tests;
mod wire;

const PORT: u16 = 8767;
/// QEMU's address for the host on its private network: no one else is answered.
const HOST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// What the host expects of this helper. An app that expects another starts its own.
const VERSION: &str = "files 1";
/// How long a read may wait.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const BETWEEN_LOOKS: Duration = Duration::from_millis(10);
const BETWEEN_NUDGES: Duration = Duration::from_millis(30);
const STILL_LOOKS: u32 = 4;
const MOST_LOOKS: u32 = 60;
const STAYS_AFTER_CATCH: Duration = Duration::from_millis(700);

pub fn run() -> i32 {
    let Some(key) = read_key() else { return 1 };
    // Windows then gives the pointer's place in the screen's own pixels, whatever its scale.
    screen::be_dpi_aware();
    let dropped = Arc::new(Dropped::of_user());
    dropped.remove_old();
    let Some(screen) = screen::Screen::open(dropped.clone()) else { return 1 };
    let helper = Arc::new(Helper::new(key, IpAddr::V4(HOST), dropped, Arc::new(screen)));
    thread::spawn(move || {
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT)) {
            helper.listen(listener);
        }
        // The script's listener ended the whole of it when it couldn't listen or take a caller.
        std::process::exit(1);
    });
    screen::pump()
}

/// How far the drag of dropped files has got, in the words the host is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragState {
    Idle,
    /// The window is under the pointer, for the press that starts the drag.
    Shown,
    Dragging,
    /// What was under the pointer took the files.
    Taken,
    /// Nothing took them, so they went to the Desktop.
    OnDesktop,
    Cancelled,
}

impl DragState {
    pub const ALL: [DragState; 6] =
        [Self::Idle, Self::Shown, Self::Dragging, Self::Taken, Self::OnDesktop, Self::Cancelled];

    pub fn word(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Shown => "shown",
            Self::Dragging => "dragging",
            Self::Taken => "taken",
            Self::OnDesktop => "desktop",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Why a request failed, as the host is told it.
#[derive(Debug, PartialEq, Eq)]
pub struct Failure(pub String);

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Failure(error.to_string())
    }
}

impl From<&str> for Failure {
    fn from(why: &str) -> Self {
        Failure(why.to_owned())
    }
}

/// What the helper does on the screen: on Windows its two windows, in the tests a stand-in.
pub trait Desk: Send + Sync + 'static {
    fn state(&self) -> DragState;
    /// The host's drag went away: a drag that has started is cancelled when the pointer next moves.
    fn abandon(&self);
    fn pointer(&self) -> (i32, i32);
    fn set_pointer(&self, x: i32, y: i32);
    /// Whether a window is being moved or sized, which has the pointer, and isn't a drag of files.
    fn window_is_being_moved(&self) -> bool;
    /// Shows the window that starts the drag of the folder's files under the pointer, as offered:
    /// whether a press there reaches it. Where it can't, it is taken back.
    fn offer(&self, folder: &Path) -> io::Result<bool>;
    /// Hides the window that starts the drag, unless a drag has started.
    fn take_back(&self);
    /// Shows the window that learns what a drag carries under the pointer.
    fn show_catcher(&self);
    fn hide_catcher(&self);
    /// What the last drag that came onto that window carries, since it was forgotten.
    fn caught(&self) -> Option<Vec<PathBuf>>;
    fn forget_caught(&self);
}

/// Takes the host's requests.
pub struct Helper<D: Desk> {
    key: String,
    host: IpAddr,
    dropped: Arc<Dropped>,
    desk: Arc<D>,
    /// What the last drag out of the screen carried: the host may ask for these files and no others.
    offer: Mutex<Option<Arc<Offer>>>,
}

impl<D: Desk> Helper<D> {
    pub fn new(key: String, host: IpAddr, dropped: Arc<Dropped>, desk: Arc<D>) -> Self {
        Helper { key, host, dropped, desk, offer: Mutex::new(None) }
    }

    /// Serves each caller on a thread of its own until the listener fails.
    pub fn listen(self: Arc<Self>, listener: TcpListener) {
        while let Ok((stream, _)) = listener.accept() {
            let helper = self.clone();
            thread::spawn(move || helper.serve(stream));
        }
    }

    fn serve(&self, mut stream: TcpStream) {
        let Ok(peer) = stream.peer_addr() else { return };
        if peer.ip() != self.host || stream.set_read_timeout(Some(READ_TIMEOUT)).is_err() {
            return;
        }
        if !self.confirm_caller(&mut stream) {
            return;
        }
        let Ok(line) = wire::read_line(&mut stream) else { return };
        let words: Vec<&str> = line.split(' ').collect();
        let answer =
            self.answer(&words, &mut stream).unwrap_or_else(|Failure(why)| Some(format!("failed {why}")));
        if let Some(answer) = answer {
            let _ = wire::write(&mut stream, &format!("{answer}\n"));
        }
    }

    /// Whether the caller has the key of this start, by the proof in [`crate::viewer`]. One that hasn't
    /// gets no answer. Words after its proof are passed over.
    fn confirm_caller(&self, stream: &mut TcpStream) -> bool {
        let Some(mine) = nonce() else { return false };
        if wire::write(stream, &format!("{mine}\n")).is_err() {
            return false;
        }
        let Ok(line) = wire::read_line(stream) else { return false };
        if line.len() > LONGEST_PROOF {
            return false;
        }
        let Some((answer, _)) = answer_to_caller(&self.key, &mine, &line) else { return false };
        wire::write(stream, &format!("{answer}\n")).is_ok()
    }

    /// Does what a line's words ask for. `None` is for an answer that has gone out already. Words past
    /// those a request needs are passed over.
    fn answer(&self, words: &[&str], stream: &mut TcpStream) -> Result<Option<String>, Failure> {
        let word = |at: usize| words.get(at).copied().ok_or(Failure::from(wire::NO_SUCH_WORD));
        let milliseconds = |at: usize| wire::number::<i32>(word(at)?);
        let said = match words.first().copied().unwrap_or_default() {
            "hello" => VERSION.to_owned(),
            "put" => {
                let (drop, name) = (word(1)?, wire::unpack(word(2)?)?);
                self.put(drop, &name, wire::number(word(3)?)?, stream)?
            }
            "folder" => {
                fs::create_dir_all(self.dropped.inside(word(1)?, &wire::unpack(word(2)?)?)?)?;
                "ok".to_owned()
            }
            "drag" => self.start_drag(&self.dropped.folder(word(1)?)?)?,
            "wait" => self.wait(word(1)?, milliseconds(2)?),
            "keep" => {
                let folder = self.dropped.folder(word(1)?)?;
                self.take_back_pad();
                self.dropped.move_to_desktop(&folder)?;
                DragState::OnDesktop.word().to_owned()
            }
            "cancel" => {
                let folder = self.dropped.folder(word(1)?)?;
                if self.desk.state() == DragState::Dragging {
                    // The drag removes its files itself when it ends.
                    self.desk.abandon();
                } else {
                    self.take_back_pad();
                    dropped::remove(&folder);
                }
                "ok".to_owned()
            }
            "catch" => self.catch(milliseconds(1)?),
            "get" => return self.get(&wire::unpack(word(1)?)?, stream),
            _ => "unknown".to_owned(),
        };
        Ok(Some(said))
    }

    fn take_back_pad(&self) {
        if self.desk.state() == DragState::Shown {
            self.desk.take_back();
        }
    }

    fn put(&self, drop: &str, name: &str, length: i64, stream: &mut TcpStream) -> Result<String, Failure> {
        let path = self.dropped.inside(drop, name)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        wire::copy(stream, &mut file, length)?;
        Ok("ok".to_owned())
    }

    fn start_drag(&self, folder: &Path) -> Result<String, Failure> {
        if self.desk.state() == DragState::Dragging {
            return Ok("busy".to_owned());
        }
        if !folder.is_dir() || fs::read_dir(folder)?.next().is_none() {
            return Ok("empty".to_owned());
        }
        self.wait_for_pointer();
        let reachable = self.desk.offer(folder)?;
        Ok(if reachable { DragState::Shown.word() } else { "covered" }.to_owned())
    }

    /// The host's last moves may still be on their way through QEMU's tablet, and a window put
    /// under a pointer that moves on would miss the press.
    fn wait_for_pointer(&self) {
        let mut last = self.desk.pointer();
        let (mut looks, mut still) = (0, 0);
        while looks < MOST_LOOKS && still < STILL_LOOKS {
            thread::sleep(BETWEEN_LOOKS);
            let now = self.desk.pointer();
            still = if now == last { still + 1 } else { 0 };
            last = now;
            looks += 1;
        }
    }

    /// Answers once the drag has started, or once it has ended, or when the time is up.
    fn wait(&self, what: &str, milliseconds: i32) -> String {
        let end = Instant::now() + Duration::from_millis(milliseconds.max(0) as u64);
        while Instant::now() < end {
            let state = self.desk.state();
            let started = state != DragState::Shown;
            let ended = started && state != DragState::Dragging;
            if if what == "started" { started } else { ended } {
                break;
            }
            thread::sleep(BETWEEN_LOOKS);
        }
        self.desk.state().word().to_owned()
    }

    /// Windows tells a window of a drag when the pointer moves onto it, so the pointer is moved a
    /// pixel to and fro until it has.
    fn catch(&self, milliseconds: i32) -> String {
        // While a drop waits for the user's answer, to Explorer's question about a file of the same
        // name for one, the windows can't be reached, and the pointer isn't dragging anything.
        if self.desk.state() == DragState::Dragging || self.desk.window_is_being_moved() {
            return "none".to_owned();
        }
        self.desk.forget_caught();
        self.wait_for_pointer();
        let (x, y) = self.desk.pointer();
        self.desk.show_catcher();
        let end = Instant::now() + Duration::from_millis(milliseconds.max(0) as u64);
        let mut nudge = 0;
        while self.desk.caught().is_none() && Instant::now() < end {
            let aside = if x > 0 { -1 } else { 1 };
            self.desk.set_pointer(x + if nudge % 2 == 0 { aside } else { 0 }, y);
            thread::sleep(BETWEEN_NUDGES);
            nudge += 1;
        }
        self.desk.set_pointer(x, y);
        let Some(caught) = self.desk.caught() else {
            self.desk.hide_catcher();
            return "none".to_owned();
        };
        // The host ends the drag now. Until it has, the window stays, as it refuses a drop that
        // whatever else is under the pointer might take.
        let desk = self.desk.clone();
        thread::spawn(move || {
            thread::sleep(STAYS_AFTER_CATCH);
            desk.hide_catcher();
        });
        let offer = Arc::new(Offer::new(&caught));
        *self.offer.lock().unwrap_or_else(PoisonError::into_inner) = Some(offer.clone());
        format!("files\n{}", offer.listing().trim_end())
    }

    fn get(&self, name: &str, stream: &mut TcpStream) -> Result<Option<String>, Failure> {
        let offer = self.offer.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let Some(path) = offer.and_then(|offer| offer.path_of(name)) else {
            return Ok(Some("gone".to_owned()));
        };
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)?;
        let length = file.metadata()?.len();
        wire::write(stream, &format!("ok {length}\n"))?;
        wire::copy(&mut file, stream, length as i64)?;
        Ok(None)
    }
}
