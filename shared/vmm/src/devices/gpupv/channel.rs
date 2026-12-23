// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Event-driven relay between one VMBus ring pair and one authenticated daemon socket.

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use guesthouse_transport::{FLAG_ANSWER_RESETS, Frame, FrameHeader, FrameKind};

use super::wire::{self, NEED_COMP, Receiver, ToDaemon, malformed};
use super::{
    GPUPV_GLOBAL_CLASS_GUID, GPUPV_GLOBAL_MMIO_MB, GPUPV_VGPU_CLASS_GUID, GpupvChannelConfig,
    GpupvIomemWindow, GpupvRole,
};
use crate::devices::vmbus::{
    VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE, VmbusChannelConfig, VmbusChannelHandle, VmbusDevice,
    VmbusPacket, VmbusPacketKind,
};
use crate::error::VmmError;
use crate::os::{self, EventPoller, PollEvent, WakePipe};

const SOCKET: u64 = 1;
const WAKE: u64 = 2;
const BATCH: usize = 64;
const MAX_INFLIGHT: usize = 65_536;
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);
/// The daemon says that it answers resets as soon as it sees the channel open. One that still
/// hasn't after this is too old to.
const ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(1);
/// How often a wait for the daemon looks whether the relay or the VM has ended.
const REST_POLL: Duration = Duration::from_millis(50);

/// A blocking AF_UNIX connect can outlive the retry deadline when the daemon's
/// listen queue is full. On Linux a nonblocking attempt returns EAGAIN then.
fn connect_once(path: &Path) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: An all-zero sockaddr_un is valid and supplies the trailing NUL.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid GPU-PV socket path"));
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = src as libc::c_char;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    let flags = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: socket returns a new descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The new descriptor has a single owner, and the address covers len bytes.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe { libc::connect(fd, (&raw const addr).cast(), len as _) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stream)
}

/// VMBus callbacks publish the latest ring handle and all lifecycle events in order.
/// Only the worker touches the rings or the socket, outside this control lock.
#[derive(Default)]
struct Control {
    channel: Option<VmbusChannelHandle>,
    events: VecDeque<Event>,
}

/// A lifecycle event for the daemon, with a reset's number.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Opened,
    Closed,
    Reset(u64),
}

/// Whether the daemon can still reach guest memory for what came over this channel.
#[derive(Default)]
struct Rest {
    /// The daemon has said that it answers resets.
    announced: bool,
    /// The guest has opened the channel since the last reset the daemon answered.
    used: bool,
    /// The number of the last reset.
    reset: u64,
}

struct Shared {
    stream: UnixStream,
    role: GpupvRole,
    window: Option<Arc<GpupvIomemWindow>>,
    control: Mutex<Control>,
    rest: Mutex<Rest>,
    rest_changed: Condvar,
    wake: WakePipe,
    stopped: AtomicBool,
}

/// One GPU-PV VMBus offer. Connect before the jail and start the relay afterwards.
pub struct GpupvChannelDevice {
    cfg: GpupvChannelConfig,
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl GpupvChannelDevice {
    pub fn connect_deferred(
        cfg: GpupvChannelConfig,
        window: Option<Arc<GpupvIomemWindow>>,
    ) -> io::Result<Arc<Self>> {
        let start = Instant::now();
        let mut delay = Duration::from_millis(1);
        loop {
            match connect_once(&cfg.socket_path) {
                Ok(stream) => return Self::from_stream_deferred(stream, cfg, window),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::WouldBlock
                    ) =>
                {
                    let remaining = cfg.connect_timeout.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        return Err(err);
                    }
                    thread::sleep(delay.min(remaining));
                    delay = (delay * 2).min(Duration::from_millis(50));
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub fn from_stream_deferred(
        stream: UnixStream,
        cfg: GpupvChannelConfig,
        window: Option<Arc<GpupvIomemWindow>>,
    ) -> io::Result<Arc<Self>> {
        os::verify_peer_euid(stream.as_raw_fd())?;
        os::disable_sigpipe(stream.as_raw_fd());
        stream.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            stream,
            role: cfg.role,
            window,
            control: Mutex::default(),
            rest: Mutex::default(),
            rest_changed: Condvar::new(),
            wake: WakePipe::new()?,
            stopped: AtomicBool::new(false),
        });
        Ok(Arc::new(Self { cfg, shared, worker: Mutex::new(None) }))
    }

    pub fn start_worker(self: &Arc<Self>) -> io::Result<()> {
        let mut worker = self.worker.lock().unwrap();
        let shared = self.shared.clone();
        if shared.stopped.load(Ordering::Acquire) {
            return Err(ErrorKind::NotConnected.into());
        }
        if worker.is_some() {
            return Ok(());
        }
        let poller = EventPoller::new()?;
        poller.register(shared.stream.as_raw_fd(), SOCKET, true, false)?;
        poller.register(shared.wake.read_raw(), WAKE, true, false)?;
        let name = self.name();
        *worker = Some(thread::Builder::new().name(name.into()).spawn(move || {
            let result = Relay::new().run(&shared, poller);
            let shutting_down = shared.stopped.swap(true, Ordering::AcqRel);
            let _ = shared.stream.shutdown(Shutdown::Both);
            if let Err(err) = result
                && !shutting_down
            {
                eprintln!("{name} relay stopped: {err}");
            }
        })?);
        Ok(())
    }

    pub fn shutdown(&self) {
        let mut worker = self.worker.lock().unwrap();
        self.shared.stopped.store(true, Ordering::Release);
        if let Some(handle) = worker.take() {
            self.shared.wake.force_wake();
            let _ = handle.join();
        }
        let _ = self.shared.stream.shutdown(Shutdown::Both);
        *self.shared.control.lock().unwrap() = Control::default();
    }

    /// After a reset, wait until the daemon has answered it: the card has finished all the guest
    /// gave it, and the daemon has let go of guest memory. An error says that it may still use it.
    pub fn wait_at_rest(&self, deadline: Instant, cancelled: impl Fn() -> bool) -> Result<(), String> {
        let announce_by = Instant::now() + ANNOUNCE_TIMEOUT;
        let mut rest = self.shared.rest.lock().unwrap();
        while rest.used {
            let now = Instant::now();
            let failure = if cancelled() {
                "the VM is shutting down"
            } else if self.shared.stopped.load(Ordering::Acquire) {
                "the connection to the GPU daemon has ended"
            } else if !rest.announced && now >= announce_by {
                "the GPU daemon is too old to say when it has let go of guest memory"
            } else if now >= deadline {
                "the GPU daemon did not let go of guest memory in time"
            } else {
                let step = REST_POLL.min(deadline - now);
                (rest, _) = self.shared.rest_changed.wait_timeout(rest, step).unwrap();
                continue;
            };
            return Err(format!("{}: {failure}", self.name()));
        }
        Ok(())
    }

    fn lifecycle(&self, event: Event, channel: Option<VmbusChannelHandle>) -> Result<(), VmmError> {
        let mut control = self.shared.control.lock().unwrap();
        if self.shared.stopped.load(Ordering::Acquire) {
            return Err(VmmError::NoDevice);
        }
        if control.events.len() >= wire::MAX_QUEUED / guesthouse_transport::HEADER_SIZE {
            self.shared.stopped.store(true, Ordering::Release);
            self.shared.wake.force_wake();
            return Err(VmmError::NoResources);
        }
        control.channel = channel;
        control.events.push_back(event);
        drop(control);
        self.shared.wake.wake();
        Ok(())
    }
}

impl Drop for GpupvChannelDevice {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl VmbusDevice for GpupvChannelDevice {
    fn name(&self) -> &'static str {
        match self.cfg.role {
            GpupvRole::Global => "gpupv-global",
            GpupvRole::Vgpu => "gpupv-vgpu",
        }
    }

    fn config(&self) -> VmbusChannelConfig {
        let (class_id, mmio_size_mb) = match self.cfg.role {
            GpupvRole::Global => (GPUPV_GLOBAL_CLASS_GUID, GPUPV_GLOBAL_MMIO_MB),
            GpupvRole::Vgpu => (GPUPV_VGPU_CLASS_GUID, 0),
        };
        VmbusChannelConfig {
            class_id,
            instance_id: self.cfg.instance_guid,
            channel_flags: VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE,
            mmio_size_mb,
            user_data: [0; 120],
            subchannel_count: 0,
            monitor_allocated: false,
        }
    }

    fn on_open(&self, channel: VmbusChannelHandle, _user_data: &[u8; 120]) -> Result<(), VmmError> {
        self.shared.rest.lock().unwrap().used = true;
        self.lifecycle(Event::Opened, Some(channel))
    }

    fn on_close(&self) {
        let _ = self.lifecycle(Event::Closed, None);
    }

    fn on_reset(&self) {
        let number = {
            let mut rest = self.shared.rest.lock().unwrap();
            rest.reset += 1;
            rest.reset
        };
        let _ = self.lifecycle(Event::Reset(number), None);
    }

    fn on_notify(&self, _channel: &VmbusChannelHandle) {
        self.shared.wake.wake();
    }
}

/// The first packet rejected by the guest ring disables socket reads. This bounds
/// the guest queue to one frame (at most 4 MiB), even with a stalled guest.
struct Relay {
    channel: Option<VmbusChannelHandle>,
    // The daemon can hold fence replies across a reopen. Only the mapping is
    // per-open: the counter lives as long as the daemon socket.
    next_daemon_tx: u64,
    in_flight: HashMap<u64, u64>,
    to_daemon: ToDaemon,
    to_guest: Option<FrameHeader>,
    receiver: Receiver,
    closed: bool,
    discard_partial: bool,
}

impl Relay {
    fn new() -> Self {
        Self {
            channel: None,
            next_daemon_tx: 1,
            in_flight: HashMap::new(),
            to_daemon: ToDaemon::default(),
            to_guest: None,
            receiver: Receiver::default(),
            closed: false,
            discard_partial: false,
        }
    }

    fn run(&mut self, shared: &Shared, poller: EventPoller) -> io::Result<()> {
        let mut events = [PollEvent::default(); 2];
        let mut interest = (true, false);
        loop {
            let ready = match poller.wait(&mut events, None) {
                Ok(n) => &events[..n],
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            let wake = ready.iter().any(|e| e.token == WAKE);
            if wake {
                shared.wake.drain();
            }
            // Stop can race with a socket-only wakeup. Pick up any final close
            // or reset even if the wake pipe was absent from this poll batch.
            let stopping = shared.stopped.load(Ordering::Acquire);
            if wake || stopping {
                self.apply_control(shared)?;
            }
            if stopping {
                return self.flush_on_shutdown(shared, &poller);
            }
            if wake {
                self.retry_guest()?;
            }
            if let Some(socket) = ready.iter().find(|e| e.token == SOCKET) {
                if socket.readable && self.can_read() {
                    self.read_daemon(shared)?;
                } else if socket.error_or_hup {
                    return Err(ErrorKind::BrokenPipe.into());
                }
            }

            // Socket writability also resumes a paused guest ring. The guest only
            // signals the empty-to-nonempty transition, so never rely on a second kick.
            self.drain_guest(shared)?;
            let next = (self.can_read(), !self.to_daemon.is_empty());
            if next != interest {
                poller.modify(shared.stream.as_raw_fd(), SOCKET, next.0, next.1)?;
                interest = next;
            }
        }
    }

    fn flush_on_shutdown(&mut self, shared: &Shared, poller: &EventPoller) -> io::Result<()> {
        let deadline = Instant::now() + SHUTDOWN_FLUSH_TIMEOUT;
        self.to_daemon.flush(&shared.stream)?;
        if self.to_daemon.is_empty() {
            return Ok(());
        }

        // Only socket writability can make progress once we stop reading the rings.
        poller.deregister(shared.wake.read_raw())?;
        poller.modify(shared.stream.as_raw_fd(), SOCKET, false, true)?;
        let mut event = [PollEvent::default()];
        while !self.to_daemon.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            match poller.wait(&mut event, Some(remaining)) {
                Ok(0) => return Err(ErrorKind::TimedOut.into()),
                Ok(_) if event[0].error_or_hup => return Err(ErrorKind::BrokenPipe.into()),
                Ok(_) => self.to_daemon.flush(&shared.stream)?,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn apply_control(&mut self, shared: &Shared) -> io::Result<()> {
        let mut control = std::mem::take(&mut *shared.control.lock().unwrap());
        if control.events.is_empty() {
            return Ok(());
        }
        if self.reopening() {
            // A second close overtook the deferred open. Preserve wire event order.
            control.events.push_front(Event::Opened);
        }
        self.in_flight.clear();
        if self.channel.is_some() || control.events.iter().any(|event| *event != Event::Opened) {
            self.closed = true;
            self.to_guest = None;
        }
        self.channel = control.channel;
        if self.reopening() {
            // Announce the newest open only after read_daemon reaches WouldBlock.
            control.events.pop_back();
        }
        for event in control.events {
            self.lifecycle_event(shared, event)?;
        }
        Ok(())
    }

    fn reopening(&self) -> bool {
        self.closed && self.channel.is_some()
    }

    fn lifecycle_event(&mut self, shared: &Shared, event: Event) -> io::Result<()> {
        let window_maps = if shared.window.is_some() { wire::OPEN_WINDOW_MAPS } else { 0 };
        let (kind, flags, transaction) = match event {
            Event::Opened => (FrameKind::ChannelOpened, FLAG_ANSWER_RESETS | window_maps, 0),
            Event::Closed => (FrameKind::ChannelClosed, 0, 0),
            Event::Reset(number) => (FrameKind::Reset, FLAG_ANSWER_RESETS, number),
        };
        self.to_daemon.lifecycle(kind, flags, transaction)
    }

    fn can_read(&self) -> bool {
        self.to_guest.is_none() && self.to_daemon.can_ack()
    }

    fn retry_guest(&mut self) -> io::Result<()> {
        let Some(header) = self.to_guest else { return Ok(()) };
        let kind = VmbusPacketKind::from_u16(header.kind.to_wire())
            .ok_or_else(|| malformed("unknown GPU-PV daemon packet"))?;
        if let Some(channel) = self.channel.as_ref().filter(|c| c.is_open()) {
            match channel.send_packet(
                kind,
                header.flags.0 & NEED_COMP,
                header.transaction,
                self.receiver.payload(),
            ) {
                Ok(true) => self.to_guest = None,
                Ok(false) => {}
                // Close can invalidate the ring between is_open and the transport call.
                Err(_) if !channel.is_open() => self.to_guest = None,
                // A packet larger than the ring can never be retried on a space notification.
                Err(err @ VmmError::BadArgument(_)) => {
                    self.to_guest = None;
                    return Err(io::Error::new(ErrorKind::InvalidData, err));
                }
                Err(err) => return Err(io::Error::other(err)),
            }
        }
        Ok(())
    }

    fn read_daemon(&mut self, shared: &Shared) -> io::Result<()> {
        let mut bytes = 0;
        let mut frames = 0;
        while self.can_read() && !shared.stopped.load(Ordering::Acquire) {
            let (frame, file) = match self.receiver.next(&shared.stream) {
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if self.reopening() {
                        // The wire carries no ring generation. Discard the tail of
                        // a split old reply, but always finish VM window operations.
                        self.discard_partial = self.receiver.has_partial();
                        self.closed = false;
                        self.lifecycle_event(shared, Event::Opened)?;
                    }
                    break;
                }
                other => other?,
            };
            let discard = std::mem::take(&mut self.discard_partial);
            bytes += guesthouse_transport::HEADER_SIZE + frame.payload.len();
            match frame.header.kind {
                wire::ARENA | wire::WINDOW_MAP | wire::WINDOW_RESTORE => {
                    let window = shared.window.as_deref().ok_or_else(|| malformed("no GPU-PV window"))?;
                    window_event(window, shared.role, &mut self.to_daemon, frame, file)?;
                    if frame.header.kind == wire::WINDOW_RESTORE {
                        self.to_daemon.flush(&shared.stream)?;
                    }
                }
                // About the machine and not the guest's ring, so for a closed channel too.
                wire::ANSWERS_RESETS => shared.rest.lock().unwrap().announced = true,
                wire::AT_REST => {
                    let mut rest = shared.rest.lock().unwrap();
                    if frame.header.transaction == rest.reset {
                        rest.used = false;
                        shared.rest_changed.notify_all();
                    }
                }
                _ if self.closed || discard => {}
                FrameKind::Completion => {
                    // Resolve once, even if the ring is full and the send must be retried.
                    self.to_guest = self
                        .in_flight
                        .remove(&frame.header.transaction)
                        .map(|transaction| FrameHeader { transaction, ..frame.header });
                }
                _ => self.to_guest = Some(frame.header),
            }
            self.retry_guest()?;
            // A closed channel must reach the end of the backlog before reopening.
            // Bound this drain too, in case the peer never stops writing.
            frames += 1;
            if self.closed && bytes > wire::MAX_QUEUED {
                return Err(malformed("excess data for a closed GPU-PV channel"));
            }
            if !self.closed && frames >= BATCH {
                break;
            }
        }
        Ok(())
    }

    fn drain_guest(&mut self, shared: &Shared) -> io::Result<()> {
        self.to_daemon.flush(&shared.stream)?;
        if self.reopening() {
            // A full outgoing queue can suspend reads before WouldBlock. Retry
            // after EPOLLOUT even if the socket has no more readable bytes.
            self.read_daemon(shared)?;
            if self.closed {
                return Ok(());
            }
        }
        let Some(channel) = &self.channel else { return Ok(()) };
        for _ in 0..BATCH {
            if self.in_flight.len() >= MAX_INFLIGHT
                || !self.to_daemon.can_pop()
                || !channel.is_open()
                || shared.stopped.load(Ordering::Acquire)
            {
                return Ok(());
            }
            let packet = match channel.try_recv_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(()),
                Err(_) if !channel.is_open() => return Ok(()),
                Err(err) => return Err(io::Error::other(err)),
            };
            // Even a successful smaller send clears the blocked reply's
            // pending_send_sz, losing the guest's space notification.
            let answered = self.to_guest.is_none() && answer_cpu_wait(channel, &packet);
            let daemon_tx = if !answered && packet.flags & NEED_COMP != 0 {
                let tx = self.next_daemon_tx;
                self.next_daemon_tx = tx.wrapping_add(1).max(1);
                self.in_flight.insert(tx, packet.transaction_id);
                tx
            } else {
                0
            };
            let was_empty = self.to_daemon.is_empty();
            self.to_daemon.packet(&packet, daemon_tx)?;
            // Once a write blocks, queue subsequent packets until the next EPOLLOUT.
            if was_empty {
                self.to_daemon.flush(&shared.stream)?;
            }
        }
        // Continue until empty, checking for socket and lifecycle events between batches.
        shared.wake.wake();
        Ok(())
    }
}

fn window_event(
    window: &GpupvIomemWindow,
    role: GpupvRole,
    replies: &mut ToDaemon,
    frame: Frame<'_>,
    file: Option<OwnedFd>,
) -> io::Result<()> {
    let ([base, len], []) = frame.payload.as_chunks::<8>() else {
        return Err(malformed("invalid GPU-PV window event size"));
    };
    let gpa = u64::from_le_bytes(*base);
    let len = u64::from_le_bytes(*len);
    match (frame.header.kind, file) {
        (wire::ARENA, Some(fd)) => window.map_arena_for_channel(role as u8, gpa, len, fd),
        (wire::WINDOW_MAP, Some(fd)) => window.map_dmabuf(gpa, len, &fd),
        (wire::WINDOW_RESTORE, None) => {
            // The daemon can reuse this range as soon as it sees the acknowledgement.
            window.restore_window(gpa, len)?;
            replies.event(wire::WINDOW_RESTORED, 0, base)
        }
        _ => Err(malformed("invalid GPU-PV window event")),
    }
}

/// D3D11 CPU waits need only a success status. The daemon still sets the event
/// when the fences signal, and supplies the status too if the ring was full.
fn answer_cpu_wait(channel: &VmbusChannelHandle, packet: &VmbusPacket) -> bool {
    if packet.kind != VmbusPacketKind::Inband
        || packet.flags & NEED_COMP == 0
        || packet.payload.len() > wire::MAX_FRAME
    {
        return false;
    }
    let mut msg = packet.payload.as_slice();
    if msg.len() >= 20 && msg.starts_with(&16u32.to_le_bytes()) {
        msg = &msg[16..];
    }
    if msg.get(16..20) != Some(&22u32.to_le_bytes()) {
        return false;
    }
    channel.send_completion(&[0; 4], packet.transaction_id).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::vmbus::InMemoryVmbusChannel;
    use guesthouse_transport::HEADER_SIZE;
    use std::io::Write;

    #[test]
    fn reopen_waits_for_would_block_after_the_daemon_queue_fills() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let cfg = GpupvChannelConfig::vgpu("vgpu.sock".into());
        let device = GpupvChannelDevice::from_stream_deferred(stream, cfg, None).unwrap();
        let shared = &device.shared;
        let mut relay = Relay::new();
        // Leave just four lifecycle headers free. The restore ACK reservation
        // prevents even starting a receive until the next writable socket pass.
        let payload = vec![0; wire::MAX_FRAME - 2 * HEADER_SIZE];
        for _ in 0..4 {
            relay.to_daemon.event(FrameKind::Inband, 0, &payload).unwrap();
        }
        assert!(!relay.to_daemon.can_ack());
        peer.write_all(&FrameHeader::host_message(3).encode()).unwrap();
        peer.write_all(b"old").unwrap();
        let guest = InMemoryVmbusChannel::new(1, 1024);
        device.on_close();
        device.on_open(guest.handle(), &[0; 120]).unwrap();
        relay.apply_control(shared).unwrap();
        relay.read_daemon(shared).unwrap();
        assert!(relay.reopening());

        relay.drain_guest(shared).unwrap();
        assert!(!relay.closed);
        peer.write_all(&FrameHeader::host_message(3).encode()).unwrap();
        peer.write_all(b"new").unwrap();
        relay.read_daemon(shared).unwrap();
        assert_eq!(guest.pop_to_guest().unwrap().payload, b"new");
        assert!(guest.pop_to_guest().is_none());
    }
}
