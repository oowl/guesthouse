//! Pure-Rust guest clipboard sync worker shared by Wayland and X11.
//!
//! Windows guests use the agent clipboard helper (`start_windows`); Linux/plain guests speak
//! `guesthouse-clipboard-core` JSON lines over `clipboard.sock` (`start_socket`).

use guesthouse_app_core::agent::{
    MOST_CLIPBOARD_TEXT, read_guest_clipboard, start_guest_clipboard, stop_guest_clipboard,
    write_guest_clipboard,
};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::own_socket::{self, Full};
use guesthouse_clipboard_core::{MOST_LINE, passes, text_line};
use guesthouse_daemon::slot::Slot;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread;
use std::time::Duration;

const BETWEEN_LOOKS: Duration = Duration::from_secs(1);
const BETWEEN_STARTS: Duration = Duration::from_secs(5);
const SOCKET_RETRY: Duration = Duration::from_secs(2);
const HELLO_LINE: &[u8] = b"{\"hello\":1}\n";

pub struct ClipboardWorker {
    for_guest: Sender<String>,
    wake_tx: Option<OwnedFd>,
    pub last_synced: Option<String>,
    pub pending_for_host: Option<String>,
}

impl ClipboardWorker {
    /// Starts the Windows guest clipboard worker (polls the Windows agent helper).
    pub fn start(
        context: Arc<Context>,
        machine: Machine,
        slot: Option<Slot>,
        from_guest: calloop::channel::Sender<String>,
    ) -> Self {
        let (for_guest, wake) = channel();
        thread::spawn(move || run_windows(&context, &machine, slot, &wake, &from_guest));
        Self { for_guest, wake_tx: None, last_synced: None, pending_for_host: None }
    }

    /// Starts the virtio-serial socket clipboard worker for Linux / plain guests.
    pub fn start_socket(socket_path: PathBuf, from_guest: calloop::channel::Sender<String>) -> Self {
        let (for_guest, wake) = channel();
        let (wake_rx, wake_tx) =
            rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
                .map(|(r, w)| (Some(r), Some(w)))
                .unwrap_or((None, None));
        thread::spawn(move || run_socket(&socket_path, &wake, wake_rx, &from_guest));
        Self { for_guest, wake_tx, last_synced: None, pending_for_host: None }
    }

    /// Sends host clipboard text to the guest if it is non-empty and differs from last synced.
    pub fn host_text(&mut self, text: String) {
        if passes(&text) && self.last_synced.as_ref() != Some(&text) {
            self.last_synced = Some(text.clone());
            let _ = self.for_guest.send(text);
            self.notify_wake();
        }
    }

    /// Records text arriving from the guest; returns `Some(text)` if it should be set on the host.
    pub fn on_guest_text(&mut self, text: String) -> Option<String> {
        if self.last_synced.as_ref() == Some(&text) {
            return None;
        }
        self.last_synced = Some(text.clone());
        self.pending_for_host = Some(text.clone());
        Some(text)
    }

    pub fn take_pending_for_host(&mut self) -> Option<String> {
        self.pending_for_host.take()
    }

    fn notify_wake(&self) {
        if let Some(fd) = &self.wake_tx {
            let _ = rustix::io::write(fd, &[1u8]);
        }
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.notify_wake();
    }
}

fn look_at_guest(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    waiting: &mut Option<String>,
    from_guest: &calloop::channel::Sender<String>,
) -> bool {
    if let Some(text) = waiting.as_ref()
        && !write_guest_clipboard(context, machine, text, slot).unwrap_or(false)
    {
        return false;
    }
    *waiting = None;
    match read_guest_clipboard(context, machine, slot) {
        Ok(Some(text)) => {
            if !text.is_empty() && text.len() <= MOST_CLIPBOARD_TEXT {
                let _ = from_guest.send(text);
            }
            true
        }
        _ => false,
    }
}

fn run_windows(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    wake: &Receiver<String>,
    from_guest: &calloop::channel::Sender<String>,
) {
    let mut started = false;
    let mut waiting = None;
    loop {
        if !started {
            started = start_guest_clipboard(context, machine, slot).unwrap_or(false);
        }
        started = started && look_at_guest(context, machine, slot, &mut waiting, from_guest);
        match wake.recv_timeout(if started { BETWEEN_LOOKS } else { BETWEEN_STARTS }) {
            Ok(text) => waiting = Some(text),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    stop_guest_clipboard(context, machine, slot);
}

fn run_socket(
    socket_path: &Path,
    wake: &Receiver<String>,
    wake_rx: Option<OwnedFd>,
    from_guest: &calloop::channel::Sender<String>,
) {
    let mut pending_host: Option<String> = None;
    while let ChannelState::Open = drain_latest(wake, &mut pending_host) {
        let Ok((mut stream, _)) = own_socket::connect(socket_path, Full::Wait) else {
            match wake.recv_timeout(SOCKET_RETRY) {
                Ok(text) => pending_host = Some(text),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
            continue;
        };
        if stream.write_all(HELLO_LINE).is_err() {
            continue;
        }
        if let Some(text) = pending_host.take()
            && write_text_line(&mut stream, &text).is_err()
        {
            pending_host = Some(text);
            continue;
        }
        if stream.set_nonblocking(true).is_err() {
            continue;
        }
        if !serve_socket(&mut stream, wake, wake_rx.as_ref(), &mut pending_host, from_guest) {
            break;
        }
        match wake.recv_timeout(SOCKET_RETRY) {
            Ok(text) => pending_host = Some(text),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

enum ChannelState {
    Open,
    Closed,
}

fn drain_latest(wake: &Receiver<String>, pending: &mut Option<String>) -> ChannelState {
    loop {
        match wake.try_recv() {
            Ok(text) => *pending = Some(text),
            Err(TryRecvError::Empty) => return ChannelState::Open,
            Err(TryRecvError::Disconnected) => return ChannelState::Closed,
        }
    }
}

fn write_text_line(stream: &mut UnixStream, text: &str) -> std::io::Result<()> {
    let line = text_line(text);
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let res = stream.write_all(line.as_bytes());
    let _ = stream.set_nonblocking(true);
    res
}

/// Serves one connected `clipboard.sock` stream. Returns `false` when the worker was dropped and
/// the thread should exit, `true` when the peer disconnected and the loop should reconnect.
fn serve_socket(
    stream: &mut UnixStream,
    wake: &Receiver<String>,
    wake_rx: Option<&OwnedFd>,
    pending_host: &mut Option<String>,
    from_guest: &calloop::channel::Sender<String>,
) -> bool {
    let mut incoming: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let mut fds = [
            libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake_rx.map_or(-1, AsRawFd::as_raw_fd), events: libc::POLLIN, revents: 0 },
        ];
        let nfds = if wake_rx.is_some() { 2 } else { 1 };
        let timeout_ms = if wake_rx.is_some() { 5000 } else { 250 };
        // SAFETY: `fds` points to `nfds` valid `pollfd` entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return true;
        }
        if let Some(wfd) = wake_rx
            && (fds[1].revents & libc::POLLIN) != 0
        {
            let mut drain = [0u8; 64];
            while matches!(rustix::io::read(wfd, &mut drain), Ok(n) if n > 0) {}
        }
        match drain_latest(wake, pending_host) {
            ChannelState::Open => {}
            ChannelState::Closed => return false,
        }
        if let Some(text) = pending_host.take()
            && write_text_line(stream, &text).is_err()
        {
            *pending_host = Some(text);
            return true;
        }
        if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => return true,
                    Ok(n) => {
                        incoming.extend_from_slice(&buf[..n]);
                        if incoming.len() > MOST_LINE {
                            return true;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => return true,
                }
            }
            while let Some(nl) = incoming.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = incoming.drain(..=nl).collect();
                if let Some(text) = parse_guest_text(&line) {
                    let _ = from_guest.send(text);
                }
            }
        }
    }
}

fn parse_guest_text(line: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(line).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(text).ok()?;
    let s = val.get("text")?.as_str()?;
    passes(s).then(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;

    #[test]
    fn socket_clipboard_syncs_text_both_ways_and_suppresses_echo() {
        let dir = std::env::temp_dir().join(format!("gh-clip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("clipboard.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let (tx, rx) = calloop::channel::channel::<String>();
        let mut worker = ClipboardWorker::start_socket(sock, tx);

        let (mut guest, _) = listener.accept().unwrap();
        guest.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(guest.try_clone().unwrap());

        // Expect hello on connect.
        let line = guesthouse_clipboard_core::read_line(&mut reader).unwrap().unwrap();
        assert_eq!(line.trim(), "{\"hello\":1}");

        // Host -> guest.
        worker.host_text("hello from host".to_owned());
        let line = guesthouse_clipboard_core::read_line(&mut reader).unwrap().unwrap();
        assert_eq!(parse_guest_text(line.as_bytes()).as_deref(), Some("hello from host"));

        // Guest -> host.
        guest.write_all(b"{\"text\":\"hello from ubuntu\"}\n").unwrap();
        let mut event_loop: calloop::EventLoop<Option<String>> = calloop::EventLoop::try_new().unwrap();
        let mut got = None;
        event_loop
            .handle()
            .insert_source(rx, |ev, _, out: &mut Option<String>| {
                if let calloop::channel::Event::Msg(t) = ev {
                    *out = Some(t);
                }
            })
            .unwrap();
        event_loop.dispatch(Some(Duration::from_secs(2)), &mut got).unwrap();
        assert_eq!(got.as_deref(), Some("hello from ubuntu"));

        // Loop guard: on_guest_text sets last_synced, so echoing same text back is ignored.
        assert_eq!(
            worker.on_guest_text("hello from ubuntu".to_owned()).as_deref(),
            Some("hello from ubuntu")
        );
        assert_eq!(worker.on_guest_text("hello from ubuntu".to_owned()), None);

        drop(worker);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
