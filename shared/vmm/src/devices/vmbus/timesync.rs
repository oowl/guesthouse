// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Hyper-V IC TimeSync (`hv-timesync`) VMBus device (`9527e630-d0ae-497b-adce-e80ab0175caf`).

use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::proto::{le16, le32};

use crate::error::VmmError;
use crate::hypervisor::VmClock;

use super::{
    VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE, VMBUS_CHANNEL_NAMED_PIPE_MODE, VMBUS_PIPE_MODE_MESSAGE,
    VmbusChannelConfig, VmbusChannelHandle, VmbusDevice, VmbusGuid, VmbusPacketKind,
};

pub const HV_TIMESYNC_CLASS_GUID: VmbusGuid =
    VmbusGuid::from_fields(0x9527_e630, 0xd0ae, 0x497b, [0xad, 0xce, 0xe8, 0x0a, 0xb0, 0x17, 0x5c, 0xaf]);
pub const HV_TIMESYNC_INSTANCE_GUID: VmbusGuid =
    VmbusGuid::from_fields(0x2dd1_ce17, 0x079e, 0x403c, [0xb3, 0x52, 0xa1, 0x92, 0x1e, 0xe2, 0x07, 0xee]);

const OFFER_DELAY: Duration = Duration::from_millis(10);
const SAMPLE_PERIOD: Duration = Duration::from_secs(5);
const NOTIFY_BATCH: usize = 32;
const SYNC: u8 = 1;
const SAMPLE: u8 = 2;
const NEGOTIATE: u16 = 0;
const TRANSACTION: u8 = 1;
const REQUEST: u8 = 2;
const RESPONSE: u8 = 4;
const FRAME_VERSIONS: &[u32] = &[3, 1];
const MESSAGE_VERSIONS: &[u32] = &[4, 3, 1];

// The packed vmbuspipe_hdr + icmsg_hdr in Linux and QEMU occupies 28 bytes.
// Also accept guest-initiated negotiation with a 32-byte padded header.
// Echo the layout and message identifiers used by that peer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Packed,
    Padded,
}

impl Layout {
    fn size(self) -> usize {
        match self {
            Self::Packed => 28,
            Self::Padded => 32,
        }
    }

    fn time_type(self) -> u16 {
        match self {
            Self::Packed => 4,
            Self::Padded => 2,
        }
    }
}

#[derive(Clone, Copy)]
struct Versions {
    layout: Layout,
    frame: u32,
    message: u32,
}

impl Versions {
    fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 36 || le16(data, 12) != NEGOTIATE || le32(data, 20) != 0 {
            return None;
        }
        let layout = if le32(data, 28) == 0 { Layout::Padded } else { Layout::Packed };
        let body = &data[layout.size()..];
        let frames = usize::from(le16(body, 0));
        let messages = usize::from(le16(body, 2));
        if !(1..=100).contains(&frames) || !(1..=100).contains(&messages) {
            return None;
        }
        let needed = 8 + (frames + messages) * 4;
        let size = usize::from(le16(data, 18));
        if size != 0 && !(needed..=body.len()).contains(&size) {
            return None;
        }
        let (frames, messages) = body.get(8..needed)?.split_at(frames * 4);
        // Versions are pairs of little-endian u16s. All supported minors
        // are zero, so an exact u32 comparison checks both fields.
        let select = |versions: &[u32], offered: &[u8]| {
            versions.iter().copied().find(|&v| offered.as_chunks::<4>().0.contains(&v.to_le_bytes()))
        };
        Some(Self {
            layout,
            frame: select(FRAME_VERSIONS, frames)?,
            message: select(MESSAGE_VERSIONS, messages)?,
        })
    }

    fn header(self, kind: u16, size: usize, transaction: u8, flags: u8) -> Vec<u8> {
        let mut data = vec![0; self.layout.size() + size];
        let pipe_size = (data.len() - 8) as u32;
        data[..4].copy_from_slice(&1u32.to_le_bytes()); // PIPE_PACKET_DATA
        data[4..8].copy_from_slice(&pipe_size.to_le_bytes());
        data[8..12].copy_from_slice(&self.frame.to_le_bytes());
        data[12..14].copy_from_slice(&kind.to_le_bytes());
        data[14..18].copy_from_slice(&self.message.to_le_bytes());
        data[18..20].copy_from_slice(&(size as u16).to_le_bytes());
        data[24] = transaction;
        data[25] = flags;
        data
    }

    fn negotiation(self, frames: &[u32], messages: &[u32], transaction: u8, flags: u8) -> Vec<u8> {
        let size = 8 + (frames.len() + messages.len()) * 4;
        let mut data = self.header(NEGOTIATE, size, transaction, flags);
        let body = &mut data[self.layout.size()..];
        body[..2].copy_from_slice(&(frames.len() as u16).to_le_bytes());
        body[2..4].copy_from_slice(&(messages.len() as u16).to_le_bytes());
        for (pair, version) in body[8..].as_chunks_mut::<4>().0.iter_mut().zip(frames.iter().chain(messages))
        {
            pair.copy_from_slice(&version.to_le_bytes());
        }
        data
    }

    fn time(self, clock: &dyn VmClock, flags: u8) -> Vec<u8> {
        let reference = self.message >= 4;
        let size = if reference { 24 } else { 28 };
        let mut data = self.header(self.layout.time_type(), size, 0, TRANSACTION | REQUEST);
        let sample = &mut data[self.layout.size()..];
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let ticks = (now.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(now.subsec_nanos() / 100);
        sample[..8].copy_from_slice(&ticks.to_le_bytes());
        if reference {
            sample[8..16].copy_from_slice(&(clock.guest_time_ns() / 100).to_le_bytes());
            sample[16] = flags;
        } else {
            sample[24] = flags;
        }
        data
    }
}

struct Session {
    channel: VmbusChannelHandle,
    versions: Option<Versions>,
    pending: Option<(Vec<u8>, u64)>,
    /// The next sample asks the guest to set its clock, not just to take note of the difference.
    sync_due: bool,
    drain_pending: bool,
    deadline: Option<Instant>,
}

impl Session {
    fn drain_batch(&mut self, service: &Service) {
        self.drain_pending = true;
        for _ in 0..NOTIFY_BATCH {
            let Ok(Some(packet)) = self.channel.try_recv_packet() else {
                self.drain_pending = false;
                break;
            };
            if packet.kind == VmbusPacketKind::Inband {
                // Only negotiation requires a response. Consume time replies,
                // completions and unrecognized packets as well.
                self.negotiate(&packet.payload, packet.transaction_id);
            }
        }
        self.send(service, false);
    }

    fn negotiate(&mut self, data: &[u8], transaction: u64) {
        let Some(versions) = Versions::parse(data) else { return };
        let is_response = versions.layout == Layout::Packed && data[25] & RESPONSE != 0;
        self.pending = if is_response {
            // Native guests answer our offer with one selected pair.
            None
        } else {
            let flags = match versions.layout {
                Layout::Packed => TRANSACTION | RESPONSE,
                Layout::Padded => 3,
            };
            let reply = versions.negotiation(&[versions.frame], &[versions.message], data[24], flags);
            Some((reply, transaction))
        };
        self.versions = Some(versions);
        self.sync_due = true;
        self.deadline = None;
    }

    fn send(&mut self, service: &Service, timer: bool) {
        if timer && self.versions.is_none() {
            // Windows and Linux wait for the host to speak first. Give the
            // guest time to process OPEN_RESULT before raising the first event.
            let initial = Versions { layout: Layout::Packed, frame: 0, message: 0 };
            let offer = initial.negotiation(FRAME_VERSIONS, MESSAGE_VERSIONS, 0, TRANSACTION | REQUEST);
            self.pending = Some((offer, 0));
            self.deadline = None;
        }
        if let Some((data, id)) = &self.pending {
            // On backpressure retry at the next guest notification. The
            // initial sample must never overtake the negotiation reply.
            if !matches!(self.channel.send_inband(data, *id, false), Ok(true)) {
                return;
            }
            self.pending = None;
        }
        let Some(versions) = self.versions else { return };
        if !self.sync_due && !timer {
            return;
        }
        self.deadline = Some(Instant::now() + SAMPLE_PERIOD);
        if !(service.is_paused)() {
            let sample = versions.time(service.clock.as_ref(), if self.sync_due { SYNC } else { SAMPLE });
            if matches!(self.channel.send_inband(&sample, 0, false), Ok(true)) {
                self.sync_due = false;
            }
        }
    }
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    stopped: bool,
}

struct Service {
    clock: Arc<dyn VmClock>,
    is_paused: Arc<dyn Fn() -> bool + Send + Sync>,
    state: Mutex<State>,
    wake: Condvar,
}

impl Service {
    fn run(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.stopped {
            let Some(session) = state.session.as_mut() else {
                state = self.wake.wait(state).unwrap();
                continue;
            };
            if session.deadline.is_some_and(|at| at <= Instant::now()) {
                if session.channel.is_open() {
                    session.send(self, true);
                } else {
                    state.session = None;
                }
            } else if session.drain_pending {
                // A nonempty ring need not cause another guest kick. Continue
                // on the IC worker, yielding the lock between bounded batches.
                session.drain_batch(self);
                drop(state);
                thread::yield_now();
                state = self.state.lock().unwrap();
            } else if let Some(at) = session.deadline {
                let delay = at.saturating_duration_since(Instant::now());
                state = self.wake.wait_timeout(state, delay).unwrap().0;
            } else {
                state = self.wake.wait(state).unwrap();
            }
        }
    }
}

/// Hyper-V Integration Services TimeSync VMBus device.
pub struct HvTimeSync {
    service: Arc<Service>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl HvTimeSync {
    pub fn new(clock: Arc<dyn VmClock>, is_paused: Arc<dyn Fn() -> bool + Send + Sync>) -> Arc<Self> {
        let service = Arc::new(Service { clock, is_paused, state: Mutex::default(), wake: Condvar::new() });
        Arc::new(Self { service, worker: Mutex::new(None) })
    }

    pub fn start_worker(self: &Arc<Self>) -> io::Result<()> {
        let mut worker = self.worker.lock().unwrap();
        if self.service.state.lock().unwrap().stopped {
            return Err(io::Error::other("hv-timesync is shut down"));
        }
        if worker.is_none() {
            let service = self.service.clone();
            *worker = Some(thread::Builder::new().name("hv-timesync".into()).spawn(move || service.run())?);
        }
        Ok(())
    }

    /// Have the guest set its wall clock, which did not advance while the VM was paused.
    ///
    /// Hyper-V flags the first sample after a resume the same way. Guests may ignore the periodic
    /// samples, and Linux does: without this it would stay behind by the length of the pause.
    /// Call this after the vCPUs run again, samples are withheld before.
    pub fn resumed(&self) {
        let mut state = self.service.state.lock().unwrap();
        // Before the negotiation there is nothing to do, it ends with such a sample anyway.
        if let Some(session) = state.session.as_mut().filter(|s| s.versions.is_some()) {
            session.sync_due = true;
            session.deadline = Some(Instant::now());
            self.service.wake.notify_one();
        }
    }

    pub fn shutdown(&self) {
        let mut worker = self.worker.lock().unwrap();
        {
            let mut state = self.service.state.lock().unwrap();
            state.stopped = true;
            state.session = None;
            self.service.wake.notify_one();
        }
        if let Some(thread) = worker.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HvTimeSync {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl VmbusDevice for HvTimeSync {
    fn name(&self) -> &'static str {
        "hv-timesync"
    }

    fn config(&self) -> VmbusChannelConfig {
        let mut user_data = [0u8; 120];
        user_data[0..4].copy_from_slice(&VMBUS_PIPE_MODE_MESSAGE.to_le_bytes());
        VmbusChannelConfig {
            class_id: HV_TIMESYNC_CLASS_GUID,
            instance_id: HV_TIMESYNC_INSTANCE_GUID,
            channel_flags: VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE | VMBUS_CHANNEL_NAMED_PIPE_MODE,
            mmio_size_mb: 0,
            user_data,
            subchannel_count: 0,
            monitor_allocated: false,
        }
    }

    fn on_open(&self, channel: VmbusChannelHandle, _user_data: &[u8; 120]) -> Result<(), VmmError> {
        let mut state = self.service.state.lock().unwrap();
        if state.stopped {
            return Err(VmmError::NoDevice);
        }
        state.session = Some(Session {
            channel,
            versions: None,
            pending: None,
            sync_due: false,
            drain_pending: false,
            deadline: Some(Instant::now() + OFFER_DELAY),
        });
        self.service.wake.notify_one();
        Ok(())
    }

    fn on_close(&self) {
        self.service.state.lock().unwrap().session = None;
        self.service.wake.notify_one();
    }

    fn on_notify(&self, channel: &VmbusChannelHandle) {
        let mut state = self.service.state.lock().unwrap();
        let Some(session) = &mut state.session else { return };
        if !Arc::ptr_eq(&channel.0, &session.channel.0) {
            return;
        }
        session.drain_batch(&self.service);
        self.service.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use super::*;
    use crate::devices::vmbus::proto::le64;
    use crate::devices::vmbus::{InMemoryVmbusChannel, VmbusPacket};

    struct Clock;

    impl VmClock for Clock {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            Ok(0)
        }
        fn resume_clock(&self, _: u64) -> Result<(), VmmError> {
            Ok(())
        }
        fn clock_offset(&self) -> u64 {
            123_456_789
        }
    }

    fn packet(payload: Vec<u8>) -> VmbusPacket {
        VmbusPacket { kind: VmbusPacketKind::Inband, flags: 0, transaction_id: 456, ranges: vec![], payload }
    }

    fn request(header: usize, versions: &[u32]) -> Vec<u8> {
        let mut data = vec![0; header];
        data[0] = 1;
        data[4] = (header + 8 + versions.len() * 4) as u8;
        data[18] = (16 + versions.len() * 4) as u8;
        data[24] = 17;
        data[25] = 3;
        data.extend([2, 0, versions.len() as u8, 0, 0, 0, 0, 0]);
        for v in [1u32, 3].iter().chain(versions) {
            data.extend(v.to_le_bytes());
        }
        data
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn v4_reference_ticks_advance_with_guest_time_and_freeze_across_pause() {
        use crate::hypervisor::kvm::ClockOffsetTracker;
        use std::sync::atomic::AtomicU64;

        struct GuestClock {
            host_ns: AtomicU64,
            tracker: ClockOffsetTracker,
        }

        impl VmClock for GuestClock {
            fn pause_clock(&self) -> Result<u64, VmmError> {
                let guest = self.guest_time_ns();
                self.tracker.record_pause(guest, self.host_ns.load(Ordering::Relaxed));
                Ok(guest)
            }
            fn resume_clock(&self, guest: u64) -> Result<(), VmmError> {
                self.tracker.record_resume(guest, self.host_ns.load(Ordering::Relaxed));
                Ok(())
            }
            fn clock_offset(&self) -> u64 {
                self.tracker.clock_offset()
            }
            fn guest_time_ns(&self) -> u64 {
                self.tracker.guest_time_ns(self.host_ns.load(Ordering::Relaxed))
            }
        }

        let clock = GuestClock { host_ns: AtomicU64::new(1_099), tracker: ClockOffsetTracker::new(1_000) };
        let versions = Versions { layout: Layout::Packed, frame: 3, message: 4 };
        let ticks = || le64(&versions.time(&clock, SAMPLE), 28 + 8);
        assert_eq!(ticks(), 0);
        clock.host_ns.store(1_300, Ordering::Relaxed);
        assert_eq!(ticks(), 3);
        let paused = clock.pause_clock().unwrap();
        clock.host_ns.store(20_000, Ordering::Relaxed);
        assert_eq!(ticks(), 3);
        clock.resume_clock(paused).unwrap();
        assert_eq!(ticks(), 3);
        clock.host_ns.store(20_700, Ordering::Relaxed);
        assert_eq!(ticks(), 10);
    }

    #[test]
    fn notification_yields_after_one_batch_and_worker_finishes_without_a_second_kick() {
        let (send, receive) = mpsc::channel();
        let device = HvTimeSync::new(
            Arc::new(Clock),
            Arc::new(move || {
                send.send(()).unwrap();
                false
            }),
        );
        let chan = InMemoryVmbusChannel::new(1, 2048);
        device.on_open(chan.handle(), &[0; 120]).unwrap();
        // Disable the independent host offer so only inbound work can negotiate.
        device.service.state.lock().unwrap().session.as_mut().unwrap().deadline = None;
        for _ in 0..2 * NOTIFY_BATCH {
            chan.push_from_guest(packet(Vec::new()));
        }
        chan.push_from_guest(packet(request(28, &[4])));
        device.on_notify(&chan.handle());
        assert_eq!(chan.guest_to_host.lock().unwrap().len(), NOTIFY_BATCH + 1);
        assert!(chan.pop_to_guest().is_none());
        device.start_worker().unwrap();
        receive.recv_timeout(Duration::from_secs(2)).unwrap();
        device.shutdown();
        assert!(chan.guest_to_host.lock().unwrap().is_empty());
        assert_eq!(chan.pop_to_guest().unwrap().transaction_id, 456);
        assert_eq!(chan.pop_to_guest().unwrap().payload[44], SYNC);
        assert!(chan.pop_to_guest().is_none());
    }

    #[test]
    fn guest_negotiates_best_match_and_receives_immediate_sync() {
        for (header, versions, selected) in
            [(32, &[1, 3, 4][..], 4), (32, &[1, 3, 0x10004], 3), (28, &[4, 3, 1], 4), (28, &[1], 1)]
        {
            let device = HvTimeSync::new(Arc::new(Clock), Arc::new(|| false));
            assert!(device.worker.lock().unwrap().is_none());
            let cfg = device.config();
            assert_eq!(cfg.class_id, HV_TIMESYNC_CLASS_GUID);
            assert_eq!(cfg.instance_id, HV_TIMESYNC_INSTANCE_GUID);
            assert_eq!(
                cfg.channel_flags,
                VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE | VMBUS_CHANNEL_NAMED_PIPE_MODE
            );
            assert_eq!(le32(&cfg.user_data, 0), 4);
            let chan = InMemoryVmbusChannel::new(1, 2048);
            device.on_open(chan.handle(), &[0; 120]).unwrap();
            chan.push_from_guest(packet(request(header, versions)));
            device.on_notify(&chan.handle());
            let reply = chan.pop_to_guest().unwrap();
            assert_eq!(reply.transaction_id, 456);
            assert_eq!(reply.payload.len(), header + 16);
            let data = &reply.payload;
            assert_eq!(le32(data, 4) as usize, data.len() - 8);
            assert_eq!(le16(data, 12), 0);
            assert_eq!(le16(data, 18), 16);
            assert_eq!(le32(data, 20), 0);
            assert_eq!(data[24], 17);
            assert_eq!(data[25], if header == 28 { 5 } else { 3 });
            assert_eq!(le32(data, header), 0x10001);
            assert_eq!(le32(data, header + 8), 3);
            assert_eq!(le32(data, header + 12), selected);

            let mut sync = chan.pop_to_guest().unwrap();
            let data = &sync.payload;
            assert_eq!(le32(data, 8), 3);
            assert_eq!(le16(data, 12), if header == 28 { 4 } else { 2 });
            assert_eq!(le32(data, 14), selected);
            assert!(le64(data, header) > 116_444_736_000_000_000);
            if selected == 4 {
                assert_eq!(le64(data, header + 8), 1_234_567);
                assert_eq!(&data[header + 16..], &[1, 0, 0, 0, 0, 0, 0, 0]);
            } else {
                assert_eq!(&data[header + 8..header + 24], &[0; 16]);
                assert_eq!(&data[header + 24..], &[1, 0, 0, 0]);
            }
            sync.payload[25] = 5;
            chan.push_from_guest(sync);
            device.on_notify(&chan.handle());
            assert!(chan.handle().try_recv_packet().unwrap().is_none());
            assert!(chan.pop_to_guest().is_none());
            device.on_close();
        }
    }

    #[test]
    fn a_resume_asks_the_guest_to_set_its_clock_once() {
        let device = HvTimeSync::new(Arc::new(Clock), Arc::new(|| false));
        device.resumed(); // No channel yet.
        let chan = InMemoryVmbusChannel::new(1, 2048);
        device.on_open(chan.handle(), &[0; 120]).unwrap();
        let offer_at = device.service.state.lock().unwrap().session.as_ref().unwrap().deadline;
        device.resumed();
        // Not negotiated yet: the offer still goes out first, at its own time.
        assert_eq!(device.service.state.lock().unwrap().session.as_ref().unwrap().deadline, offer_at);

        chan.push_from_guest(packet(request(28, &[4])));
        device.on_notify(&chan.handle());
        assert_eq!(chan.pop_to_guest().unwrap().transaction_id, 456);
        assert_eq!(chan.pop_to_guest().unwrap().payload[44], SYNC);

        // The period between samples has just begun, so only `resumed` can cause these.
        device.start_worker().unwrap();
        for _ in 0..2 {
            assert!(chan.pop_to_guest().is_none());
            device.resumed();
            let until = Instant::now() + Duration::from_secs(2);
            let sample = loop {
                if let Some(sample) = chan.pop_to_guest() {
                    break sample;
                }
                assert!(Instant::now() < until, "no sample after a resume");
                thread::sleep(Duration::from_millis(1));
            };
            assert_eq!(sample.payload[44], SYNC);
        }

        // From here on it is back to periodic samples.
        device.service.state.lock().unwrap().session.as_mut().unwrap().send(&device.service, true);
        assert_eq!(chan.pop_to_guest().unwrap().payload[44], SAMPLE);
        device.shutdown();
    }

    #[test]
    fn negotiate_rejects_bad_counts_and_retries_blocked_sync_in_order() {
        let device = HvTimeSync::new(Arc::new(Clock), Arc::new(|| false));
        let chan = InMemoryVmbusChannel::new(1, 60);
        let handle = chan.handle();
        device.on_open(handle.clone(), &[0; 120]).unwrap();
        let mut bad = request(32, &[3]);
        bad[32..34].copy_from_slice(&u16::MAX.to_le_bytes());
        for data in [vec![0; 35], request(32, &[7]), request(28, &[4])[..40].to_vec(), bad] {
            chan.push_from_guest(packet(data));
        }
        device.on_notify(&handle);
        assert!(chan.pop_to_guest().is_none());
        assert!(handle.send_inband(&[0; 60], 123, false).unwrap());
        chan.push_from_guest(packet(request(32, &[4])));
        device.on_notify(&handle);
        assert_eq!(chan.pop_to_guest().unwrap().transaction_id, 123);
        device.on_notify(&handle);
        assert_eq!(chan.pop_to_guest().unwrap().transaction_id, 456);
        device.on_notify(&handle);
        assert_eq!(chan.pop_to_guest().unwrap().payload[48], SYNC);
        assert!(chan.pop_to_guest().is_none());
    }

    #[test]
    fn host_offers_versions_paused_timer_skips_sample_and_shutdown_joins() {
        let paused = Arc::new(AtomicBool::new(false));
        let flag = paused.clone();
        let (send, receive) = mpsc::channel();
        let device = HvTimeSync::new(
            Arc::new(Clock),
            Arc::new(move || {
                let paused = flag.load(Ordering::Acquire);
                send.send(paused).unwrap();
                paused
            }),
        );
        let chan = InMemoryVmbusChannel::new(1, 2048);
        device.start_worker().unwrap();
        device.start_worker().unwrap();
        assert_eq!(Arc::strong_count(&device.service), 2);
        device.on_open(chan.handle(), &[0; 120]).unwrap();
        let timeout = Duration::from_secs(2);
        let until = Instant::now() + timeout;
        let mut offer = loop {
            if let Some(offer) = chan.pop_to_guest() {
                break offer;
            }
            assert!(Instant::now() < until, "no host IC offer");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(le16(&offer.payload, 12), 0);
        assert_eq!(offer.payload[25], 3);
        assert_eq!(le32(&offer.payload, 28), 0x30002);
        assert_eq!([36, 40, 44, 48, 52].map(|i| le32(&offer.payload, i)), [3, 1, 4, 3, 1]);
        assert!(device.service.state.lock().unwrap().session.as_ref().unwrap().deadline.is_none());

        // hv_utils answers the host offer in the original, larger buffer.
        offer.payload[25] = 5;
        offer.payload[18] = 16;
        offer.payload[28..32].copy_from_slice(&[1, 0, 1, 0]);
        offer.payload[36..44].copy_from_slice(&[3, 0, 0, 0, 4, 0, 0, 0]);
        chan.push_from_guest(offer);
        device.on_notify(&chan.handle());
        assert!(!receive.recv_timeout(timeout).unwrap());
        assert_eq!(chan.pop_to_guest().unwrap().payload[44], SYNC);
        assert!(chan.pop_to_guest().is_none());

        // Advance the deadline instead of sleeping for two sampling periods.
        for pause in [true, false] {
            paused.store(pause, Ordering::Release);
            {
                let mut state = device.service.state.lock().unwrap();
                let session = state.session.as_mut().unwrap();
                assert!(session.deadline.unwrap() <= Instant::now() + Duration::from_secs(5));
                session.deadline = Some(Instant::now());
                device.service.wake.notify_one();
            }
            assert_eq!(receive.recv_timeout(timeout).unwrap(), pause);
            let _guard = device.service.state.lock().unwrap();
            if !pause {
                assert_eq!(chan.pop_to_guest().unwrap().payload[44], SAMPLE);
            }
            assert!(chan.pop_to_guest().is_none());
        }
        device.on_close();
        assert!(device.service.state.lock().unwrap().session.is_none());
        device.shutdown();
        device.shutdown();
        assert_eq!(Arc::strong_count(&device.service), 1);
        assert!(device.worker.lock().unwrap().is_none());
    }
}
