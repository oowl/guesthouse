// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Waiting for a helper whose transfers stay open, and what ends the wait.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::tests::TestDir;
use super::{
    UsbControlReply, UsbDeviceSpeed, UsbEvent, UsbHelperClient, UsbHelperConfig, UsbHelperServer,
    UsbHostBackend, UsbTransferReply,
};

/// Much less than the wait it must not last for.
const SOON: Duration = Duration::from_secs(5);
const LONG: Duration = Duration::from_secs(60);

/// A descriptor that becomes writable as usbfs does: only while there is something to tell.
struct Bell {
    watched: UnixStream,
    other: UnixStream,
}

impl Bell {
    fn new() -> Self {
        let (watched, other) = UnixStream::pair().unwrap();
        watched.set_nonblocking(true).unwrap();
        other.set_nonblocking(true).unwrap();
        let bell = Self { watched, other };
        bell.silence();
        bell
    }

    fn silence(&self) {
        while (&self.watched).write(&[0; 4096]).is_ok() {}
    }

    fn ring(&self) {
        while (&self.other).read(&mut [0; 65536]).is_ok_and(|n| n > 0) {}
    }
}

struct Backend {
    bell: Bell,
    events: Mutex<VecDeque<UsbEvent>>,
    cancelled: Mutex<Vec<(u32, u8, bool)>>,
    /// Holds a reset up until the test lets it go.
    reset: Mutex<mpsc::Receiver<()>>,
    in_reset: mpsc::Sender<()>,
    /// Something waits that the bell doesn't tell of.
    waits: AtomicBool,
}

impl Backend {
    fn tell(&self, event: UsbEvent) {
        self.events.lock().unwrap().push_back(event);
        self.bell.ring();
    }
}

impl UsbHostBackend for Backend {
    fn open(&self, _: &str, _: u16, _: u16) -> Result<(u32, UsbDeviceSpeed), String> {
        Ok((1, UsbDeviceSpeed::Full))
    }

    fn close(&self, _: u32) {}

    fn reset(&self, _: u32) -> Result<(), String> {
        self.in_reset.send(()).unwrap();
        let _ = self.reset.lock().unwrap().recv_timeout(LONG);
        Ok(())
    }

    fn control(&self, _: u32, _: [u8; 8], _: &[u8]) -> Result<UsbControlReply, String> {
        Ok(UsbControlReply::Pending)
    }

    fn transfer(&self, _: u32, ep_addr: u8, _: &[u8], _: usize) -> Result<UsbTransferReply, String> {
        Ok(if ep_addr == 0x8f { UsbTransferReply::Gone } else { UsbTransferReply::Pending })
    }

    fn cancel(&self, handle: u32, ep_addr: u8, keep: bool) {
        self.cancelled.lock().unwrap().push((handle, ep_addr, keep));
    }

    fn next_event(&self) -> Option<UsbEvent> {
        let mut events = self.events.lock().unwrap();
        let event = events.pop_front();
        if events.is_empty() {
            self.bell.silence();
        }
        event
    }

    fn watched(&self) -> Vec<RawFd> {
        vec![self.bell.watched.as_raw_fd()]
    }

    fn ask_again(&self) -> Option<Duration> {
        self.waits.load(Ordering::SeqCst).then_some(Duration::from_millis(5))
    }
}

struct Session {
    client: Arc<UsbHelperClient>,
    backend: Arc<Backend>,
    resetting: mpsc::Receiver<()>,
    end_reset: mpsc::Sender<()>,
    _server: UsbHelperServer,
    _dir: TestDir,
}

fn session() -> Session {
    let dir = TestDir::new();
    let socket_path = dir.0.join("usb.sock");
    let (in_reset, resetting) = mpsc::channel();
    let (end_reset, reset) = mpsc::channel();
    let backend = Arc::new(Backend {
        bell: Bell::new(),
        events: Mutex::default(),
        cancelled: Mutex::default(),
        reset: Mutex::new(reset),
        in_reset,
        waits: AtomicBool::new(false),
    });
    let server = UsbHelperServer::start(UsbHelperConfig {
        socket_path: socket_path.clone(),
        backend: backend.clone(),
    })
    .unwrap();
    let client = Arc::new(UsbHelperClient::connect(&socket_path).unwrap());
    client.open("1:2", 1, 2).unwrap();
    // The request itself has asked for the next wait to end.
    assert_eq!(client.wait(LONG).unwrap(), UsbEvent::Idle);
    Session { client, backend, resetting, end_reset, _server: server, _dir: dir }
}

impl Session {
    /// Waits on a thread of its own, runs `meanwhile`, and says what ended the wait.
    fn while_waiting(&self, meanwhile: impl FnOnce()) -> Result<UsbEvent, String> {
        std::thread::scope(|scope| {
            let (done, ended) = mpsc::channel();
            let client = &self.client;
            scope.spawn(move || done.send(client.wait(LONG)).unwrap());
            assert!(ended.recv_timeout(Duration::from_millis(50)).is_err(), "nothing has happened yet");
            meanwhile();
            ended.recv_timeout(SOON).expect("the wait goes on")
        })
    }
}

#[test]
fn a_wait_ends_with_what_the_helper_has_to_tell() {
    let session = session();
    let done = |reply| UsbEvent::Done { handle: 1, ep_addr: 0x81, reply };
    for event in [
        done(UsbTransferReply::Data(vec![1, 2, 3])),
        done(UsbTransferReply::Data(Vec::new())),
        done(UsbTransferReply::Stall),
        UsbEvent::Unplugged { handle: 1 },
    ] {
        let told = session.while_waiting(|| session.backend.tell(event.clone()));
        assert_eq!(told.unwrap(), event);
        // One that is there already needs no wait.
        session.backend.tell(event.clone());
        assert_eq!(session.client.wait(LONG).unwrap(), event);
    }
    assert_eq!(session.client.wait(Duration::from_millis(10)).unwrap(), UsbEvent::Idle);
}

#[test]
fn a_backend_with_something_that_waits_is_asked_again_within_the_wait() {
    let session = session();
    session.backend.waits.store(true, Ordering::SeqCst);
    let event = UsbEvent::Done { handle: 1, ep_addr: 0x81, reply: UsbTransferReply::Stall };
    // Nothing rings for it.
    let told = session.while_waiting(|| session.backend.events.lock().unwrap().push_back(event.clone()));
    assert_eq!(told.unwrap(), event);
    // The wait still ends when it should.
    let start = Instant::now();
    assert_eq!(session.client.wait(Duration::from_millis(50)).unwrap(), UsbEvent::Idle);
    assert!((Duration::from_millis(50)..SOON).contains(&start.elapsed()));
}

#[test]
fn a_kick_ends_a_wait_and_the_next_request_is_answered_as_ever() {
    let session = session();
    assert_eq!(session.while_waiting(|| session.client.kick()).unwrap(), UsbEvent::Idle);
    assert_eq!(session.client.transfer(1, 0x81, &[], 4).unwrap(), UsbTransferReply::Pending);
    // Before the wait, so that what it is for is never slept through.
    session.client.kick();
    session.client.kick();
    assert_eq!(session.client.wait(LONG).unwrap(), UsbEvent::Idle);
    // Only once.
    assert_eq!(session.while_waiting(|| session.client.kick()).unwrap(), UsbEvent::Idle);
    assert_eq!(session.client.transfer(1, 0x8f, &[], 4).unwrap(), UsbTransferReply::Gone);
}

#[test]
fn requests_of_others_never_wait_for_an_event() {
    let session = session();
    std::thread::scope(|scope| {
        let (stop, stopped) = mpsc::channel::<()>();
        let client = &session.client;
        // As the VMM's worker: it waits again and again.
        scope.spawn(move || {
            while stopped.try_recv() == Err(mpsc::TryRecvError::Empty) {
                client.wait(LONG).unwrap();
            }
        });
        let start = Instant::now();
        for _ in 0..100 {
            assert_eq!(
                client.control(1, [0x80, 6, 0, 1, 0, 0, 4, 0], &[]).unwrap(),
                UsbControlReply::Pending
            );
        }
        assert!(start.elapsed() < SOON);
        drop(stop);
        client.kick();
    });
}

#[test]
fn a_cancel_says_whether_the_guest_may_go_on() {
    let session = session();
    session.client.cancel(1, 0x81, true);
    session.client.cancel(1, 0x02, false);
    session.client.cancel(9, 0x02, false); // Not this session's.
    assert_eq!(*session.backend.cancelled.lock().unwrap(), [(1, 0x81, true), (1, 0x02, false)]);
}

#[test]
fn hanging_up_ends_a_request_the_helper_is_still_at() {
    let session = session();
    std::thread::scope(|scope| {
        let (done, ended) = mpsc::channel();
        let client = &session.client;
        scope.spawn(move || done.send(client.reset(1)).unwrap());
        session.resetting.recv_timeout(SOON).unwrap();
        client.hang_up();
        assert!(ended.recv_timeout(SOON).expect("it waits for the device").is_err());
        let _ = client.wait(LONG); // The request had asked for this one to end.
        assert!(client.wait(LONG).unwrap_err().contains("disconnected"));
        session.end_reset.send(()).unwrap();
    });
}
