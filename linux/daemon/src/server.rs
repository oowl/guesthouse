//! The sockets QEMU connects to, and the loop that serves them.
//!
//! One thread does everything. That is what keeps the message path free of locks, and it gives the
//! session one order for the messages of both channels.

use crate::card_wake::CardWake;
use crate::control::{ControlPort, MOST_CLIENTS};
use crate::display_note::{self, ScreenNote};
use crate::gpu_note::write_note;
use crate::park::{self, Op, State};
use crate::ports::{Connection, Connections, Port, readable, wait};
use crate::router::{Channel, Router};
use crate::use_note::UseNote;
use crate::viewer::{Role, ViewerPort};
use guesthouse_backend::{Backend, GuestMemory};
use guesthouse_core::{Session, Waiting};
use guesthouse_frame_socket::MIRROR_SOCKET_NAME;
use guesthouse_messages::indirect::Look;
use guesthouse_transport::FrameStream;
use std::fs::{self, Permissions};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long to go on looking at fences without sleeping, once the guest is waiting on one. A sleep
/// costs tens of microseconds even at its best, so a wait shorter than this costs a core and no time.
const SPIN_LIMIT: Duration = Duration::from_micros(200);
/// How often to look at fences after that. Nothing tells the host when the guest's own work moves one.
const FENCE_POLL: Duration = Duration::from_micros(20);
/// How often to look when only the GPU's health is being watched.
const BACKGROUND_POLL: Duration = Duration::from_millis(1);
/// How often to look while parked, for the work the card still had. A paused guest waits for none of
/// it, and parked can last hours.
const PARKED_POLL: Duration = Duration::from_millis(10);
/// How often to log where submissions spend their time, when asked to measure that.
const TIMING_REPORT: Duration = Duration::from_secs(10);
/// How long to go on looking without sleeping when a read got only part of a frame. QEMU writes a
/// packet in up to three parts, and the rest follows within microseconds; a sleep and a wake cost
/// more than that.
const PARTIAL_FRAME_LIMIT: Duration = Duration::from_micros(100);
/// How long every channel can stay closed before QEMU counts as gone. A QEMU that's alive connects
/// again within half a second.
const QEMU_GONE_AFTER: Duration = Duration::from_secs(5);
/// The kernel may stretch a sleep by this much, which by default is more than the sleep itself.
const TIMER_SLACK_NANOS: libc::c_ulong = 1;
const NO_DESCRIPTOR: i32 = -1;
/// Each channel has two places in a wait, and so does the viewer, after them.
const CHANNEL_PLACES: usize = 2 * Channel::ALL.len();
const VIEWER_LISTENER: usize = CHANNEL_PLACES;
const VIEWER_SOCKET: usize = CHANNEL_PLACES + 1;
/// The control socket's listener, then its clients.
const CONTROL_LISTENER: usize = CHANNEL_PLACES + 2;
const CONTROL_CLIENTS: usize = CHANNEL_PLACES + 3;
/// The mirror's two places, last, empty unless the daemon serves one.
const MIRROR_LISTENER: usize = CONTROL_CLIENTS + MOST_CLIENTS;
const MIRROR_SOCKET: usize = MIRROR_LISTENER + 1;
/// The descriptor the backend offers for the end of its work on the card.
const CARD_WAKE: usize = MIRROR_SOCKET + 1;
const ALL_PLACES: usize = CARD_WAKE + 1;
/// QEMU runs as the same user, and nobody else has business with these.
pub(crate) const OWNER_ONLY: u32 = 0o600;

/// One VM's sockets and session.
pub struct Server<B, M> {
    router: Router<B, M>,
    ports: Vec<Port>,
    viewers: ViewerPort,
    /// Where the app parks and unparks this daemon: see [`crate::park`].
    control: ControlPort,
    /// A second viewer's socket, only when the daemon was asked to serve one.
    mirror: Option<ViewerPort>,
    card_wake: CardWake,
    waiting: Waiting,
    urgent_since: Option<Instant>,
    scratch: Vec<u8>,
    /// QEMU has connected at some point, so a closed channel means something.
    qemu_seen: bool,
    /// Since when a channel has held part of a frame, if one does.
    partial_since: Option<Instant>,
    /// When the last channel closed, if they're all closed.
    all_closed_since: Option<Instant>,
    qemu_gone_after: Duration,
    run_folder: PathBuf,
    /// What the app has been told about the guest's GPU work.
    said_stopped: bool,
    /// What the app has been told about the display driver's screen.
    said_screen: Option<ScreenNote>,
    /// What the app is told about the guest's video memory.
    use_note: UseNote,
    /// Video memory currently moved off the card while paused, so changes tell the app.
    said_released: u64,
}

impl<B: Backend, M: GuestMemory> Server<B, M> {
    /// Listens in `run_folder`, replacing sockets a previous daemon left behind.
    pub fn bind(run_folder: &Path, router: Router<B, M>) -> io::Result<Self> {
        fs::create_dir_all(run_folder)?;
        // Told before the sockets are there, so the app finds a figure as soon as QEMU can connect.
        let mut use_note = UseNote::open(run_folder);
        use_note.tell(Instant::now(), || router.session().video_use());
        let mut ports = Vec::new();
        for channel in Channel::ALL {
            let path = run_folder.join(channel.socket_name());
            match fs::remove_file(&path) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            let listener = UnixListener::bind(&path)?;
            fs::set_permissions(&path, Permissions::from_mode(OWNER_ONLY))?;
            ports.push(Port { channel, listener, connection: None, backlog: false });
        }
        let viewers = ViewerPort::bind(run_folder, Role::Viewer)?;
        let control = ControlPort::bind(run_folder)?;
        write_note(run_folder, false)?;
        // A daemon that started is running, whatever one before it left.
        park::write_note(run_folder, false)?;
        display_note::write_note(run_folder, None)?;
        Ok(Self {
            router,
            ports,
            viewers,
            control,
            mirror: None,
            card_wake: CardWake::default(),
            waiting: Waiting::Nothing,
            urgent_since: None,
            scratch: Vec::new(),
            qemu_seen: false,
            partial_since: None,
            all_closed_since: None,
            qemu_gone_after: QEMU_GONE_AFTER,
            run_folder: run_folder.to_owned(),
            said_stopped: false,
            said_screen: None,
            use_note,
            said_released: 0,
        })
    }

    /// Serves a mirror as well, on its own socket in the run folder: a second viewer that shares the
    /// viewer's frames, for a program of the user's that shows the guest's screen itself. Only before
    /// the jail's calls are locked, as that leaves no way to make a socket.
    pub fn serve_mirror(&mut self) -> io::Result<()> {
        self.mirror = Some(ViewerPort::bind(&self.run_folder, Role::Mirror)?);
        log::info!("serving a mirror on {}", self.run_folder.join(MIRROR_SOCKET_NAME).display());
        Ok(())
    }

    /// Whether QEMU counts as gone at this moment, for a test.
    pub fn qemu_is_gone_now(&mut self) -> bool {
        self.qemu_has_gone(Instant::now())
    }

    /// For a test, which has no reason to wait.
    pub fn set_qemu_gone_after(&mut self, time: Duration) {
        self.qemu_gone_after = time;
    }

    pub fn router(&self) -> &Router<B, M> {
        &self.router
    }

    pub fn router_mut(&mut self) -> &mut Router<B, M> {
        &mut self.router
    }

    /// Serves until QEMU has gone, however it went, or an error nothing can recover from. Ending is
    /// what gives everything back: the guest's memory, and all it held on the GPU.
    pub fn run(&mut self) -> io::Result<()> {
        // SAFETY: this changes one number the kernel keeps for this thread.
        unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, TIMER_SLACK_NANOS) };
        let mut last_report = Instant::now();
        loop {
            let now = Instant::now();
            self.turn(now)?;
            if self.qemu_has_gone(Instant::now()) {
                log::info!("QEMU has gone, so this VM is over");
                if let Err(error) = park::write_note(&self.run_folder, false) {
                    log::warn!("taking away the parked note: {error}");
                }
                return Ok(());
            }
            let timings = self.router.session().timings();
            if timings.is_enabled() && now - last_report > TIMING_REPORT {
                log::info!("where submissions spend their time:\n{timings}");
                log::info!("kept: {:?}", self.router.session().table_sizes());
                log::info!("frames: {:?}", self.router.session().frame_counts());
                last_report = now;
            }
        }
    }

    /// One turn of [`Server::run`]: a step that sleeps for as long as what waits allows. By itself
    /// it's for a test, which looks at things between turns.
    pub fn turn(&mut self, now: Instant) -> io::Result<()> {
        let timeout = self.next_timeout(now);
        self.step(timeout)
    }

    /// Notes which channels are open, and says whether they've all been closed for long enough.
    fn qemu_has_gone(&mut self, now: Instant) -> bool {
        if self.ports.iter().any(|port| port.connection.is_some()) {
            self.all_closed_since = None;
        } else if self.qemu_seen {
            self.all_closed_since.get_or_insert(now);
        }
        self.all_closed_since.is_some_and(|since| now - since >= self.qemu_gone_after)
    }

    /// How long to wait for the next message: what's waiting on fences, or the end of the wait for QEMU.
    fn next_timeout(&mut self, now: Instant) -> Option<Duration> {
        let mut for_fences = shortest(self.fence_timeout(now), self.use_note.due_in(now));
        for_fences = shortest(for_fences, self.control.due_in(now));
        // While parked, the pace for the work the card still had is enough, and with none left the
        // loop has no reason to wake at all.
        if !self.router.session().is_paused() {
            for_fences = shortest(for_fences, self.card_wake.due_in(now));
        }
        if self.partial_since.is_some_and(|since| now.saturating_duration_since(since) < PARTIAL_FRAME_LIMIT)
        {
            for_fences = Some(Duration::ZERO);
        }
        let Some(since) = self.all_closed_since else { return for_fences };
        let left = self.qemu_gone_after.saturating_sub(now - since);
        Some(for_fences.map_or(left, |timeout| timeout.min(left)))
    }

    fn fence_timeout(&mut self, now: Instant) -> Option<Duration> {
        if self.router.session().is_paused() && self.waiting.any() {
            self.urgent_since = None;
            // Video memory has a step left to move, and the sockets are looked at between two steps.
            let moving = self.waiting == Waiting::Urgent;
            return Some(if moving { Duration::ZERO } else { PARKED_POLL });
        }
        match self.waiting {
            Waiting::Nothing => {
                self.urgent_since = None;
                None
            }
            Waiting::Background => {
                self.urgent_since = None;
                Some(BACKGROUND_POLL)
            }
            Waiting::Urgent => {
                let spun = now.saturating_duration_since(*self.urgent_since.get_or_insert(now));
                // The backend's wake descriptor doesn't speak for these fences, which the guest's
                // own work writes, so the pace is the same with one and without.
                Some(if spun < SPIN_LIMIT { Duration::ZERO } else { FENCE_POLL })
            }
        }
    }

    /// Waits for something to happen, for at most `timeout` if given, and deals with it.
    pub fn step(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        // Each port has two places, its listener and its connection. Poll skips a negative descriptor.
        let mut descriptors = [readable(NO_DESCRIPTOR); ALL_PLACES];
        for (port, pair) in self.ports.iter().zip(descriptors.as_chunks_mut::<2>().0) {
            pair[0].fd = port.listener.as_raw_fd();
            pair[1].fd = port.connection.as_ref().map_or(NO_DESCRIPTOR, |open| open.stream.as_raw_fd());
        }
        let (listener, viewer, blocked) = self.viewers.wait_on();
        descriptors[VIEWER_LISTENER].fd = listener;
        descriptors[VIEWER_SOCKET].fd = viewer;
        if blocked {
            descriptors[VIEWER_SOCKET].events |= libc::POLLOUT;
        }
        let (listener, clients) = self.control.wait_on();
        descriptors[CONTROL_LISTENER].fd = listener;
        for (place, client) in descriptors[CONTROL_CLIENTS..MIRROR_LISTENER].iter_mut().zip(clients) {
            place.fd = client;
        }
        if let Some(mirror) = &self.mirror {
            let (listener, socket, blocked) = mirror.wait_on();
            descriptors[MIRROR_LISTENER].fd = listener;
            descriptors[MIRROR_SOCKET].fd = socket;
            if blocked {
                descriptors[MIRROR_SOCKET].events |= libc::POLLOUT;
            }
        }
        let offered = self.router.session().backend().wake_descriptor();
        descriptors[CARD_WAKE] = self.card_wake.place(offered, Instant::now());
        wait(&mut descriptors, timeout)?;
        // First of all, so what the backend finishes counts for the messages read below as well as
        // for the poll. It isn't the guest speaking, so the note on its video memory isn't told.
        let now = Instant::now();
        if self.card_wake.look_after(&descriptors[CARD_WAKE], now) {
            self.router.session_mut().gpu_woke(now);
        }
        for (index, pair) in descriptors[..CHANNEL_PLACES].as_chunks::<2>().0.iter().enumerate() {
            if pair[1].revents != 0 {
                self.read_channel(index);
                self.use_note.guest_spoke();
            }
            if pair[0].revents != 0 {
                let (stream, _) = self.ports[index].listener.accept()?;
                log::info!("QEMU connected to {:?}", self.ports[index].channel);
                self.qemu_seen = true;
                self.ports[index].connection = Some(Connection { stream, frames: FrameStream::new() });
            }
        }
        let partial = self
            .ports
            .iter()
            .filter_map(|port| port.connection.as_ref())
            .any(|open| open.frames.has_partial());
        self.partial_since = match (partial, self.partial_since) {
            (false, _) => None,
            (true, since) => since.or_else(|| Some(Instant::now())),
        };
        // The guest's channels went first, and the viewer's trouble is only ever the viewer's.
        let session = self.router.session_mut();
        if descriptors[VIEWER_SOCKET].revents != 0 {
            self.viewers.read(session);
        }
        if descriptors[VIEWER_LISTENER].revents != 0 {
            self.viewers.accept(session);
        }
        if let Some(mirror) = &mut self.mirror {
            if descriptors[MIRROR_SOCKET].revents != 0 {
                mirror.read(session);
            }
            if descriptors[MIRROR_LISTENER].revents != 0 {
                mirror.accept(session);
            }
        }
        // Before the poll, so a park counts for the deadlines it looks at.
        let connecting = descriptors[CONTROL_LISTENER].revents != 0;
        if connecting || self.control.has_clients() {
            let session = self.router.session_mut();
            let run_folder = &self.run_folder;
            self.control.serve(connecting, Instant::now(), |op| control(op, session, run_folder));
        }
        let mut sink = Connections { ports: &mut self.ports, scratch: &mut self.scratch };
        self.waiting = self.router.poll(Instant::now(), &mut sink)?;
        // What a send took in while it waited for room has no readiness left to wake the loop.
        while let Some(index) = self.ports.iter().position(|port| port.backlog) {
            self.handle_frames(index);
        }
        // Not urgent, but the machine waits for it with no guest running.
        if self.router.owes_answers() && !self.waiting.any() {
            self.waiting = Waiting::Background;
        }
        self.router.session_mut().offer_frames(&mut self.viewers);
        if let Some(mirror) = &mut self.mirror {
            mirror.offer_mirror(self.router.session_mut());
        }
        self.keep_the_app_told();
        let session = self.router.session();
        let released = session.released_video_memory();
        if released != self.said_released {
            self.said_released = released;
            self.use_note.guest_spoke();
        }
        self.use_note.tell(Instant::now(), || session.video_use());
        Ok(())
    }

    /// A note that can't be written costs the user the reason, and nothing else.
    fn keep_the_app_told(&mut self) {
        let stopped = self.router.session().gpu_work_stopped();
        if stopped != self.said_stopped {
            self.said_stopped = stopped;
            if let Err(error) = write_note(&self.run_folder, stopped) {
                log::warn!("writing the GPU note for the app: {error}");
            }
        }
        let screen = self.router.session().indirect_screen().map(|(picture, look, frames)| ScreenNote {
            width: picture.width,
            height: picture.height,
            hdr: look == Look::HDR,
            daemon: std::process::id(),
            frames,
        });
        if screen != self.said_screen {
            self.said_screen = screen;
            if let Err(error) = display_note::write_note(&self.run_folder, screen) {
                log::warn!("writing the display note for the app: {error}");
            }
        }
    }

    /// Reads and handles what a channel has. A channel that fails closes, and QEMU can connect again.
    fn read_channel(&mut self, index: usize) {
        let channel = self.ports[index].channel;
        let Some(connection) = &mut self.ports[index].connection else { return };
        match connection.frames.fill_from(&mut connection.stream) {
            Ok(0) => self.close(index),
            Ok(_) => self.handle_frames(index),
            Err(error) => {
                log::warn!("{channel:?}: {error}");
                self.close(index);
            }
        }
    }

    /// Handles the whole frames a channel holds.
    fn handle_frames(&mut self, index: usize) {
        let channel = self.ports[index].channel;
        loop {
            self.ports[index].backlog = false;
            let Some(connection) = &mut self.ports[index].connection else { return };
            // Taken out for the loop, as replies need the ports while a frame borrows from this.
            let mut frames = std::mem::take(&mut connection.frames);
            while let Some(frame) = frames.next_frame() {
                let mut sink = Connections { ports: &mut self.ports, scratch: &mut self.scratch };
                if let Err(error) = self.router.handle_frame(channel, frame, &mut sink) {
                    log::warn!("{channel:?}: {error}");
                    return self.close(index);
                }
            }
            let Some(connection) = &mut self.ports[index].connection else {
                return log::info!("{channel:?}: connection closed");
            };
            // A reply that waited for room took in what QEMU sent meanwhile. It goes behind what
            // this loop had left, and its whole frames are handled now.
            let later = std::mem::replace(&mut connection.frames, frames);
            if later.pending().is_empty() {
                return;
            }
            connection.frames.push(later.pending());
        }
    }

    fn close(&mut self, index: usize) {
        log::info!("{:?}: connection closed", self.ports[index].channel);
        self.ports[index].connection = None;
        self.ports[index].backlog = false;
    }
}

/// Does what the app asked of the control socket, and says how things stand.
fn control<B: Backend, M: GuestMemory>(op: Op, session: &mut Session<B, M>, run_folder: &Path) -> State {
    let now = Instant::now();
    let parked = match op {
        Op::Park if !session.is_paused() => {
            session.pause(now);
            Some(true)
        }
        Op::Unpark if session.is_paused() => {
            session.resume(now);
            Some(false)
        }
        _ => None,
    };
    if let Some(parked) = parked
        && let Err(error) = park::write_note(run_folder, parked)
    {
        log::warn!("writing the parked note for the app: {error}");
    }
    State { parked: session.is_paused(), settled: session.queues_settled() }
}

fn shortest(one: Option<Duration>, other: Option<Duration>) -> Option<Duration> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (one, other) => one.or(other),
    }
}
