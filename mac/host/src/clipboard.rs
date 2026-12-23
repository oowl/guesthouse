// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Text, images and files shared between the Mac's clipboard and a Linux or Windows machine's, while its
//! screen is open.
//!
//! The machine has a port of its own for it (`PORT_NAME`, a `virtserialport`), which QEMU gives
//! the Mac as a socket in the machine's run folder. A helper in the guest's desktop holds the
//! other end. Each way a line is one JSON object: `{"text":"..."}` is what was just copied, and
//! the guest says `{"hello":1}` when it starts listening, which it also does each time this end
//! connects. Nothing is sent to a guest that has not said hello: with no helper there QEMU would
//! keep it for whoever opens the port next.
//!
//! A helper of version 2 says `{"hello":2,"kinds":[...]}` and is answered with this end's hello;
//! then PNG images cross too, as raw bytes after a header (`guesthouse_clipboard_core::wire`):
//! the viewer sends on command or answers a negotiated offer. It fetches guest offers and checks the
//! pasteboard generation before publishing them. Windows advertises extra RTF, file and drag
//! kinds on this port. An older helper is sent nothing of version 2.
//!
//! As with input, a thread of its own connects and writes, so the window never waits on QEMU or
//! on the guest, except in `fetch`, which waits for the guest's bytes by design. The window says
//! what the Mac's clipboard holds (`offer`, `offer_image`) and asks what the guest copied (`take`,
//! `take_image_offer`); which text or image both ends already have is kept here, so nothing goes
//! round twice.

use crate::link::connect_long;
use crate::store;
#[cfg(test)]
use crate::store::MACHINE_FILE;
pub use guesthouse_clipboard_core::image::png_from_guest;
pub use guesthouse_clipboard_core::policy::{Policy, Switch, ToGuest};
pub use guesthouse_clipboard_core::wire;
pub use guesthouse_clipboard_core::wire::{DRAG, DROP, FILES, MOST_DATA, PNG, RICH};
use guesthouse_clipboard_core::{Arrival, Out, Session, passes, read_line};
pub use guesthouse_clipboard_core::{FetchError, GuestOffer, ImageRefused};
#[cfg(test)]
use serde_json::Value;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Whether the guest's helper says hello on the clipboard's port at `path` within `wait`, which it
/// does each time this end connects. That takes the port from a viewer for the moment: a viewer
/// connects again by itself. `wait` is for all of it, however slowly the guest writes.
pub(crate) fn answers(path: &Path, wait: Duration) -> bool {
    let Ok(stream) = connect_long(path) else { return false };
    crate::guest_channel::any_line(stream, wait, |said| said["hello"].is_u64())
}

/// Turns the machine's clipboard sharing on or off: the `clipboard` key of its `machine.json`, off
/// unless the person turned it on, as on the Linux host. Every other setting in the file stays.
pub fn set_enabled(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    set_switch(machines, id, Switch::Clipboard, on)
}

pub fn set_switch(machines: &Path, id: &str, switch: Switch, on: bool) -> Result<(), String> {
    store::update_settings_json(machines, id, |settings| {
        settings[switch.key()] = on.into();
        Ok(())
    })
}

pub fn set_to_guest(machines: &Path, id: &str, mode: ToGuest) -> Result<(), String> {
    store::update_settings_json(machines, id, |settings| {
        settings["clipboard_to_guest"] = mode.name().into();
        Ok(())
    })
}

pub fn policy(file: &Path) -> Policy {
    store::read_settings(file).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

pub fn plain_text_only(settings: &Path) -> bool {
    policy(settings).clipboard_plain_text
}

/// A rich item of the guest (its plain text, one NUL, its RTF) as the Mac's pasteboard gets it:
/// the text, and the item again with the RTF rewritten by `guesthouse_clipboard_core::rtf`, which
/// lets through text, formatting and web or mail links only. `None` for the item when `plain` is
/// set or the RTF cannot be rewritten: the text goes alone then. `None` at all when the item is
/// not of that form.
pub fn rich_from_guest(item: &[u8], plain: bool) -> Option<(String, Option<Vec<u8>>)> {
    let (text, rtf) = guesthouse_clipboard_core::rtf::split(item)?;
    let rich = rtf.filter(|_| !plain).map(|rtf| [text.as_bytes(), &[0], &rtf].concat());
    Some((text.to_string(), rich))
}

/// Turns the plain-text limit of the machine's clipboard on or off, leaving every other setting.
pub fn set_plain_text_only(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    set_switch(machines, id, Switch::PlainText, on)
}

/// The port's name in the guest: `/dev/virtio-ports/NAME` in Linux, `\\.\Global\NAME` in Windows.
pub const PORT_NAME: &str = "com.ruxn.guesthouse.clipboard";
/// How long to wait between tries to reach QEMU.
const RETRY: Duration = Duration::from_millis(250);
/// How long a text may take to write before the socket is given up on.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the guest may leave a body it is sending without a byte, and how long a whole body may
/// take: 64 MiB took about 2 s on the port (around 31 MiB/s measured), so a guest that
/// sends slower than about 2 MiB/s is cut off and the port is free again.
const BODY_IDLE: Duration = Duration::from_secs(5);
const BODY_WHOLE: Duration = Duration::from_secs(30);
/// The most answers that may wait for the writing thread. Only a hello is answered, so a helper
/// never has more than a few waiting; a guest that says hello without end, faster than the
/// answers leave or without reading them, is cut off here instead of growing the queue.
const MOST_ANSWERS_WAITING: usize = 64;
/// What a body's buffer starts at: it grows with the bytes that came, not with what the header
/// said, so a header alone makes the Mac hold no more than this.
const BODY_START: usize = 1 << 20;

enum Message {
    /// The Mac's clipboard holds this.
    Offer(String),
    /// The Mac's clipboard holds this PNG, numbered by `Clipboard::offer_image`.
    OfferImage(u64, Arc<Vec<u8>>),
    /// The `want` line of a fetch.
    Want(u64, Out),
    Announce(Vec<&'static str>, Arc<Transfer>),
    Send(u64, &'static str, Arc<Vec<u8>>, Arc<Transfer>),
    /// What to write, from the thread that reads connection number `.0`.
    Answer(u64, u64, Vec<Out>),
    /// Connection number `.0` ended.
    Gone(u64),
    Close,
}

/// The state both threads and the window share, and the bell `fetch` waits on.
#[derive(Default)]
struct Shared {
    session: Mutex<Session>,
    changed: Condvar,
    reader: AtomicU64,
    /// Answers the reading thread handed to the writing thread that it has not taken yet.
    answers_waiting: AtomicUsize,
}

/// One action in one helper session. A file worker obtains this before packing a tree.
pub struct Transfer {
    shared: Arc<Shared>,
    epoch: u64,
    policy: Policy,
    automatic: Option<Announcement>,
    cancelled: Arc<AtomicBool>,
    sent: AtomicU64,
    total: AtomicU64,
}

struct Announcement {
    id: u64,
    granted: std::sync::OnceLock<&'static str>,
    current: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Transfer {
    fn stale(&self) -> bool {
        self.cancelled() || self.automatic.as_ref().is_some_and(|a| !(a.current)())
    }

    pub fn take_request(&self) -> Option<&'static str> {
        let id = self.automatic.as_ref()?.id;
        if self.stale() {
            return None;
        }
        let kind = locked(&self.shared).take_request(id)?;
        self.automatic.as_ref()?.granted.set(kind).ok()?;
        Some(kind)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let mut session = locked(&self.shared);
        if let Some(a) = &self.automatic {
            session.withdraw(a.id);
        }
        self.shared.changed.notify_all();
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn progress(&self) -> (u64, u64) {
        (self.sent.load(Ordering::Acquire), self.total.load(Ordering::Acquire))
    }

    /// Text has no receipt in v1 or v2. For text only, wait for the local write.
    pub fn wait(&self, id: u64, text: bool, wait: Duration) -> Result<(), String> {
        let result = |session: &Session| {
            if self.epoch != session.epoch() || self.cancelled() {
                return Some(Err("Clipboard transfer interrupted".into()));
            }
            if text {
                let (sent, total) = self.progress();
                (total != 0 && sent == total).then_some(Ok(()))
            } else {
                session.delivery(id)
            }
        };
        let (session, _) = self
            .shared
            .changed
            .wait_timeout_while(locked(&self.shared), wait, |s| result(s).is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        result(&session).unwrap_or_else(|| {
            self.cancelled.store(true, Ordering::Release);
            Err("Clipboard transfer was not confirmed".into())
        })
    }
}

/// The window's end. Dropping it closes the socket.
pub struct Clipboard {
    sender: Sender<Message>,
    shared: Arc<Shared>,
    settings: Arc<PathBuf>,
    next_image: AtomicU64,
}

/// Whether the machine's `machine.json` has sharing on. Read at each call, so turning it off
/// stops text and images in both directions at once; a file that cannot be read means off.
fn switched_on(settings: &Path) -> bool {
    policy(settings).clipboard
}

fn locked(shared: &Shared) -> MutexGuard<'_, Session> {
    shared.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Clipboard {
    /// `path` need not exist yet: it is tried every second. `settings` is the machine's
    /// `machine.json`, whose `clipboard` key says whether anything may pass.
    pub fn open(path: PathBuf, settings: PathBuf) -> Clipboard {
        let (sender, receiver) = mpsc::channel();
        let shared: Arc<Shared> = Arc::default();
        let settings = Arc::new(settings);
        let (on_thread, to_self, file) = (shared.clone(), sender.clone(), settings.clone());
        thread::Builder::new()
            .name("guesthouse-clipboard".into())
            .spawn(move || run(&path, &receiver, &to_self, &on_thread, &file))
            .expect("a thread for the clipboard socket");
        Clipboard { sender, shared, settings, next_image: AtomicU64::new(1) }
    }

    /// Whether sharing is on for the machine.
    pub fn enabled(&self) -> bool {
        switched_on(&self.settings)
    }

    /// The Mac's clipboard holds `text`. It goes to the guest unless both ends have it already,
    /// or sharing is off.
    pub fn offer(&self, text: &str) {
        if passes(text) && policy(&self.settings).sends("text") {
            let _ = self.sender.send(Message::Offer(text.to_string()));
        }
    }

    /// What the guest copied since the last call, if anything.
    pub fn take(&self) -> Option<String> {
        let taken = locked(&self.shared).take_text();
        taken.filter(|_| policy(&self.settings).receives("text"))
    }

    /// Whether a text the guest copied waits for `take`. The window's tests wait on it.
    pub fn text_waiting(&self) -> bool {
        locked(&self.shared).texts().waiting_for_host().is_some()
    }

    pub fn supports(&self, kind: &str) -> bool {
        locked(&self.shared).supports(kind)
    }

    pub fn send_item(&self, kind: &'static str, data: Vec<u8>) -> Result<u64, String> {
        self.send_cancellable(kind, data, Arc::default())
    }

    pub fn send_cancellable(
        &self,
        kind: &'static str,
        data: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64, String> {
        let transfer = self.begin_transfer(cancel)?;
        self.send_transfer(kind, data, transfer)
    }

    pub fn begin_transfer(&self, cancelled: Arc<AtomicBool>) -> Result<Arc<Transfer>, String> {
        self.transfer(cancelled, None)
    }

    pub fn offer_epoch(&self) -> Option<u64> {
        let session = locked(&self.shared);
        session.accepts_mac_offers().then(|| session.epoch())
    }

    pub fn announce(
        &self,
        kinds: Vec<&'static str>,
        expected: Policy,
        epoch: u64,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Option<Arc<Transfer>> {
        if expected.clipboard_to_guest != ToGuest::Automatic || !kinds.iter().all(|k| expected.sends(k)) {
            return None;
        }
        // Distinct from guest IDs and explicit copies, including across viewer restarts.
        let mut nonce = [0; 8];
        std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut nonce).ok()?;
        let id = (1 << 48) | (u64::from_ne_bytes(nonce) & ((1 << 48) - 1));
        let transfer = self
            .transfer(
                Arc::default(),
                Some(Announcement { id, granted: Default::default(), current: Box::new(current) }),
            )
            .ok()?;
        if transfer.policy != expected || transfer.epoch != epoch {
            return None;
        }
        self.sender.send(Message::Announce(kinds, transfer.clone())).ok()?;
        Some(transfer)
    }

    fn transfer(
        &self,
        cancelled: Arc<AtomicBool>,
        automatic: Option<Announcement>,
    ) -> Result<Arc<Transfer>, String> {
        let session = locked(&self.shared);
        if session.version() == 0 {
            return Err("Clipboard is connecting. Try again when ready.".into());
        }
        Ok(Arc::new(Transfer {
            shared: self.shared.clone(),
            epoch: session.epoch(),
            policy: policy(&self.settings),
            automatic,
            cancelled,
            sent: AtomicU64::default(),
            total: AtomicU64::default(),
        }))
    }

    pub fn send_transfer(
        &self,
        kind: &'static str,
        data: Vec<u8>,
        transfer: Arc<Transfer>,
    ) -> Result<u64, String> {
        if transfer.automatic.as_ref().is_some_and(|a| a.granted.get().copied() != Some(kind))
            || !transfer.policy.sends(kind)
            || policy(&self.settings) != transfer.policy
            || (kind != "text" && !self.supports(kind))
        {
            return Err("Clipboard sharing unavailable".into());
        }
        if !Arc::ptr_eq(&self.shared, &transfer.shared)
            || transfer.stale()
            || locked(&self.shared).epoch() != transfer.epoch
        {
            return Err("Clipboard transfer interrupted".into());
        }
        if data.len() as u64 > wire::body_limit(kind) {
            return Err("Transfer exceeds the clipboard format limit".into());
        }
        if (kind == PNG && !wire::is_png(&data))
            || (kind == "text" && !std::str::from_utf8(&data).is_ok_and(|s| passes(s) && !s.contains('\0')))
        {
            return Err("Invalid clipboard contents".into());
        }
        // Keep the helper's low offer numbers distinct from outbound file acknowledgements.
        let id = transfer
            .automatic
            .as_ref()
            .map_or_else(|| (1 << 32) + self.next_image.fetch_add(1, Ordering::Relaxed), |a| a.id);
        if data.is_empty()
            || transfer
                .total
                .compare_exchange(0, data.len() as u64, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return Err("Invalid or repeated clipboard transfer".into());
        }
        self.sender.send(Message::Send(id, kind, Arc::new(data), transfer)).map_err(|_| "Disconnected")?;
        Ok(id)
    }

    /// Wait on the file worker, without holding the viewer input lock.
    pub fn wait_delivery(&self, id: u64, wait: Duration) -> Result<(), String> {
        let (session, _) = self
            .shared
            .changed
            .wait_timeout_while(locked(&self.shared), wait, |s| s.version() != 0 && s.delivery(id).is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        session.delivery(id).unwrap_or_else(|| Err("File transfer was not confirmed".into()))
    }

    pub fn current(&self, offer: &GuestOffer) -> bool {
        locked(&self.shared).current_offer() == Some(offer)
    }

    /// The version the guest's helper said hello with on this connection, 0 before it did.
    pub fn guest_version(&self) -> u64 {
        locked(&self.shared).version()
    }

    /// Whether the guest's helper takes images (version 2). One that does not is sent text only;
    /// the window need not read an image off the Mac's clipboard for it.
    pub fn takes_images(&self) -> bool {
        locked(&self.shared).takes_images()
    }

    /// The Mac's clipboard holds the PNG `png` (a TIFF is the window's to turn into PNG first).
    /// It goes to the guest unless both ends have it already: now if its helper takes images, else
    /// at its next hello if it does then. Its number is for `delivery`.
    pub fn offer_image(&self, png: Vec<u8>) -> Result<u64, ImageRefused> {
        if !policy(&self.settings).sends(PNG) {
            return Err(ImageRefused::Off);
        }
        wire::image_passes(&png)?;
        let id = self.next_image.fetch_add(1, Ordering::Relaxed);
        let _ = self.sender.send(Message::OfferImage(id, Arc::new(png)));
        Ok(id)
    }

    /// What the guest said of image `id`: on its clipboard, or why not. `None` while it said
    /// nothing (it may be an old helper, which says nothing).
    pub fn delivery(&self, id: u64) -> Option<Result<(), String>> {
        locked(&self.shared).delivery(id)
    }

    /// One offer from the helper. The caller chooses whether to fetch it.
    pub fn take_offer(&self) -> Option<GuestOffer> {
        let taken = locked(&self.shared).take_offer();
        taken.filter(|o| policy(&self.settings).receives(&o.kind))
    }

    /// The image-only interface used by the Linux clipboard probe.
    pub fn take_image_offer(&self) -> Option<GuestOffer> {
        self.take_offer().filter(|o| o.kind == PNG)
    }

    /// The bytes of the guest's offer `id`, waiting at most `wait` for them. Asks the guest only
    /// now, and only for its current offer.
    pub fn fetch(&self, id: u64, wait: Duration) -> Result<Arc<Vec<u8>>, FetchError> {
        if !self.enabled() {
            return Err(FetchError::Off);
        }
        let offer = locked(&self.shared).current_offer().cloned().ok_or(FetchError::NoOffer)?;
        if offer.id != id {
            return Err(FetchError::NoOffer);
        }
        self.fetch_offer(&offer, wait)
    }

    pub fn fetch_offer(&self, offer: &GuestOffer, wait: Duration) -> Result<Arc<Vec<u8>>, FetchError> {
        if !policy(&self.settings).receives(&offer.kind) {
            return Err(FetchError::Off);
        }
        let id = offer.id;
        let mut session = locked(&self.shared);
        if session.current_offer() != Some(offer) {
            return Err(FetchError::NoOffer);
        }
        let want = session.want(id)?;
        let _ = self.sender.send(Message::Want(session.epoch(), want));
        let until = Instant::now() + wait;
        loop {
            if let Some(result) = session.take_fetched(id) {
                return result;
            }
            let now = Instant::now();
            if now >= until {
                session.gave_up(id);
                return Err(FetchError::Timeout);
            }
            session = self
                .shared
                .changed
                .wait_timeout(session, until - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = self.sender.send(Message::Close);
    }
}

fn run(
    path: &Path,
    receiver: &Receiver<Message>,
    to_self: &Sender<Message>,
    shared: &Arc<Shared>,
    settings: &Arc<PathBuf>,
) {
    let mut socket: Option<UnixStream> = None;
    let mut number = 0u64;
    let mut next_try = Instant::now();
    loop {
        if socket.is_none() && Instant::now() >= next_try {
            // A machine that is off, or one started before it had the port, has no socket: not
            // worth a line in the log every second.
            match connect(path) {
                Ok(stream) => {
                    number += 1;
                    if read_on_a_thread(&stream, number, to_self, shared, settings).is_ok() {
                        socket = Some(stream);
                    }
                }
                Err(_) => next_try = Instant::now() + RETRY,
            }
        }
        let mut stop = None;
        let message = receiver.recv_timeout(RETRY);
        if matches!(message, Ok(Message::Answer(..))) {
            shared.answers_waiting.fetch_sub(1, Ordering::AcqRel);
        }
        let outs = match message {
            Ok(Message::Offer(text)) => policy(settings)
                .sends("text")
                .then(|| locked(shared).offered(&text))
                .flatten()
                .map(Out::Line)
                .into_iter()
                .collect(),
            Ok(Message::OfferImage(id, png)) => {
                let out =
                    policy(settings).sends(PNG).then(|| locked(shared).offered_image(id, png).ok().flatten());
                out.flatten().into_iter().collect()
            }
            Ok(Message::Announce(kinds, transfer)) => {
                let Some(a) = transfer.automatic.as_ref() else { continue };
                if transfer.stale() || policy(settings) != transfer.policy {
                    continue;
                }
                let mut session = locked(shared);
                if session.epoch() != transfer.epoch || transfer.cancelled() {
                    continue;
                }
                let line = session.announce(a.id, kinds);
                stop = Some(transfer);
                line.into_iter().collect()
            }
            Ok(Message::Send(id, kind, data, transfer)) => {
                let mut session = locked(shared);
                if transfer.cancelled()
                    || session.epoch() != transfer.epoch
                    || policy(settings) != transfer.policy
                {
                    drop(session);
                    transfer.cancel();
                    continue;
                }
                let out = if transfer.automatic.is_some() {
                    session.reply(id, kind, data)
                } else {
                    session.send_once(id, kind, data)
                };
                stop = Some(transfer);
                out.into_iter().collect()
            }
            Ok(Message::Want(epoch, out)) if epoch == locked(shared).epoch() => vec![out],
            Ok(Message::Answer(from, epoch, outs)) if from == number && epoch == locked(shared).epoch() => {
                // Legacy callers may have offered an item before the first hello.
                // Keep the handshake even when sharing changed while they waited.
                let p = policy(settings);
                outs.into_iter()
                    .filter(|out| match out {
                        Out::Data { .. } => p.sends(PNG),
                        Out::Line(line) => {
                            p.sends("text") || line == &wire::hello_line() || line == &wire::extended_hello()
                        }
                    })
                    .collect()
            }
            Ok(Message::Gone(from)) if from == number => {
                hang_up(&mut socket, shared);
                next_try = Instant::now() + RETRY;
                Vec::new()
            }
            Ok(Message::Answer(..) | Message::Want(..) | Message::Gone(_))
            | Err(RecvTimeoutError::Timeout) => Vec::new(),
            Ok(Message::Close) | Err(RecvTimeoutError::Disconnected) => {
                hang_up(&mut socket, shared);
                return;
            }
        };
        if let Some(stream) = socket.as_mut()
            && outs.iter().any(|out| write_out(stream, out, settings, shared, stop.as_deref()).is_err())
        {
            // Part of a line or a body may be on its way; the guest drops what it cannot read.
            hang_up(&mut socket, shared);
            next_try = Instant::now() + RETRY;
        }
    }
}

fn write_out(
    stream: &mut UnixStream,
    out: &Out,
    settings: &Path,
    shared: &Shared,
    transfer: Option<&Transfer>,
) -> std::io::Result<()> {
    let until = Instant::now() + BODY_WHOLE;
    let stopped = || {
        Instant::now() >= until
            || transfer.is_some_and(|t| t.stale() || t.epoch != locked(shared).epoch())
            || transfer.map_or_else(|| !switched_on(settings), |t| policy(settings) != t.policy)
    };
    if stopped() && !matches!(out, Out::Line(s) if s == &wire::hello_line() || s == &wire::extended_hello()) {
        return Err(std::io::Error::other("Sharing stopped"));
    }
    match out {
        Out::Line(line) => {
            for chunk in line.as_bytes().chunks(32768) {
                if transfer.is_some() && stopped() {
                    return Err(std::io::Error::other("Transfer cancelled"));
                }
                stream.write_all(chunk)?;
            }
            if let Some(t) = transfer {
                let _session = locked(shared);
                t.sent.store(t.total.load(Ordering::Acquire), Ordering::Release);
                shared.changed.notify_all();
            }
            Ok(())
        }
        Out::Data { header, body } => {
            stream.write_all(header.as_bytes())?;
            // Never append another header to a cancelled frame. The receiver
            // publishes only after reading and verifying the entire body.
            for chunk in body.chunks(256 * 1024) {
                if stopped() {
                    return Err(std::io::Error::other("Transfer cancelled"));
                }
                stream.write_all(chunk)?;
                if let Some(t) = transfer {
                    t.sent.fetch_add(chunk.len() as u64, Ordering::Release);
                }
            }
            Ok(())
        }
    }
}

fn connect(path: &Path) -> std::io::Result<UnixStream> {
    let stream = connect_long(path)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    Ok(stream)
}

/// Closes the socket both ways, which also ends the thread that reads it.
fn hang_up(socket: &mut Option<UnixStream>, shared: &Shared) {
    if let Some(socket) = socket.take() {
        let _ = socket.shutdown(Shutdown::Both);
    }
    let mut session = locked(shared);
    shared.reader.store(0, Ordering::Release);
    session.hung_up();
    shared.changed.notify_all();
}

/// Reads the `bytes` raw bytes of a body, giving up when the guest leaves it idle or slow.
fn read_body(reader: &mut BufReader<UnixStream>, bytes: u64) -> Result<Vec<u8>, FetchError> {
    let until = Instant::now() + BODY_WHOLE;
    let _ = reader.get_ref().set_read_timeout(Some(BODY_IDLE));
    let mut body = Vec::with_capacity((bytes as usize).min(BODY_START));
    let mut chunk = vec![0u8; 1 << 16];
    let result = loop {
        let left = bytes - body.len() as u64;
        if left == 0 {
            break Ok(body);
        }
        if Instant::now() >= until {
            break Err(FetchError::Timeout);
        }
        let most = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        match reader.read(&mut chunk[..most]) {
            Ok(0) => break Err(FetchError::Ended),
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break Err(FetchError::Timeout);
            }
            Err(_) => break Err(FetchError::Ended),
        }
    };
    let _ = reader.get_ref().set_read_timeout(None);
    result
}

/// Reads the guest's lines and bodies until the connection ends, and says so then.
fn read_on_a_thread(
    stream: &UnixStream,
    number: u64,
    to_writer: &Sender<Message>,
    shared: &Arc<Shared>,
    settings: &Arc<PathBuf>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    shared.reader.store(number, Ordering::Release);
    let (to_writer, shared, settings) = (to_writer.clone(), shared.clone(), settings.clone());
    thread::Builder::new().name("guesthouse-clipboard-read".into()).spawn(move || {
        // A line too long or not UTF-8, a body cut off or a header not asked for ends the
        // connection, and the next one starts clean.
        while let Ok(Some(line)) = read_line(&mut reader) {
            let mut session = locked(&shared);
            if shared.reader.load(Ordering::Acquire) != number {
                return;
            }
            let p = policy(&settings);
            let arrival = session.arrived_if(&line, p.clipboard, |kind| p.receives(kind));
            let epoch = session.epoch();
            drop(session);
            shared.changed.notify_all();
            match arrival {
                Arrival::Answer(outs) if !outs.is_empty() => {
                    if shared.answers_waiting.fetch_add(1, Ordering::AcqRel) >= MOST_ANSWERS_WAITING {
                        shared.answers_waiting.fetch_sub(1, Ordering::AcqRel);
                        // The writing thread may be held in a write the guest does not read.
                        let _ = reader.get_ref().shutdown(Shutdown::Both);
                        break;
                    }
                    if to_writer.send(Message::Answer(number, epoch, outs)).is_err() {
                        shared.answers_waiting.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                Arrival::Answer(_) => {}
                Arrival::Body { id, bytes } => {
                    let body = read_body(&mut reader, bytes);
                    let ended = body.is_err();
                    let mut session = locked(&shared);
                    if session.epoch() != epoch {
                        return;
                    }
                    session.body_read(id, body, switched_on(&settings));
                    shared.changed.notify_all();
                    if ended {
                        break;
                    }
                }
                Arrival::Broken => break,
            }
        }
        let _ = to_writer.send(Message::Gone(number));
    })?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod windows_acceptance;
