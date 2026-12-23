// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host USB passthrough via a single lazy worker per xHCI controller.
//!
//! The Mac's helper answers each transfer before it takes the next, and is asked again while a device has
//! nothing to say. The Linux one leaves a transfer open for as long as the guest does, and the worker waits
//! with it for the first of them to end, for a device to be unplugged, or for the guest to want something.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kosm_bus_host::usb::proto::MAX_USB_TRANSFER_PAYLOAD_BYTES;
use kosm_bus_host::{UsbControlReply, UsbEvent, UsbHelperClient, UsbTransferReply};

use super::device::{REQ_SET_ADDRESS, TransferResult};
use super::regs::{EP_STATE_RUNNING, MAX_RING_STEPS, USBSTS_HCH, dci_to_ep_addr};
use super::ring_exec::{Transfer, drain};
use super::trb::RingCursor;
use super::{XhciCore, XhciState};

/// Metadata describing one attached host USB passthrough device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedUsbInfo {
    pub device_id: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub port_id: u8,
}

/// Whether the helper has events, and says when a device is unplugged.
pub(super) const HELPER_TELLS: bool = cfg!(target_os = "linux");
/// It ends at once for anything the guest or the helper has.
const LONGEST_WAIT: Duration = Duration::from_secs(10);
/// With helpers in turn, how long the events of the others wait.
const SHARED_WAIT: Duration = Duration::from_millis(25);

pub(super) struct UsbPassthroughDevice {
    pub(super) client: Arc<UsbHelperClient>,
    pub(super) handle: u32,
    pub(super) info: AttachedUsbInfo,
}

impl UsbPassthroughDevice {
    pub(super) fn new(client: Arc<UsbHelperClient>, handle: u32, info: AttachedUsbInfo) -> Self {
        Self { client, handle, info }
    }

    fn is(&self, client: &Arc<UsbHelperClient>, handle: u32) -> bool {
        self.handle == handle && Arc::ptr_eq(&self.client, client)
    }

    fn execute(&self, td: &Transfer) -> Executed {
        if let Some(setup) = td.setup() {
            // xHCI owns the guest address. Never change the physical device address.
            if setup[0] & 0x60 == 0 && setup[1] == REQ_SET_ADDRESS {
                return Executed::Ended(TransferResult::Complete(Vec::new()));
            }
            return match self.client.control(self.handle, setup, &td.data_out) {
                Ok(UsbControlReply::DataIn(bytes)) => Executed::Ended(TransferResult::Complete(bytes)),
                Ok(UsbControlReply::Ack) => Executed::Ended(TransferResult::Complete(Vec::new())),
                Ok(UsbControlReply::Pending) => Executed::Open,
                Ok(UsbControlReply::Gone) => Executed::Gone,
                Ok(UsbControlReply::Stall) | Err(_) => Executed::Ended(TransferResult::Stall),
            };
        }
        let ep_addr = dci_to_ep_addr(td.dci);
        match self.client.transfer(self.handle, ep_addr, &td.data_out, td.total_bytes) {
            Ok(UsbTransferReply::Pending) => Executed::Open,
            Ok(UsbTransferReply::Gone) => Executed::Gone,
            // Even a helper that reports an ambiguous OUT timeout as a NAK must
            // never cause us to send the same guest bytes a second time.
            Ok(UsbTransferReply::Nak) if ep_addr & 0x80 != 0 => Executed::Ended(TransferResult::Nak),
            Ok(reply) => Executed::Ended(ended(reply)),
            Err(_) => Executed::Ended(TransferResult::Stall),
        }
    }
}

enum Executed {
    Ended(TransferResult),
    /// The helper has it, and an event will say how it ended.
    Open,
    Gone,
}

fn ended(reply: UsbTransferReply) -> TransferResult {
    match reply {
        UsbTransferReply::Data(bytes) => TransferResult::Complete(bytes),
        _ => TransferResult::Stall,
    }
}

impl Drop for UsbPassthroughDevice {
    fn drop(&mut self) {
        self.client.close(self.handle);
    }
}

struct Pending {
    td: Transfer,
    remaining: usize,
}

/// A transfer that is open at the helper.
struct Open {
    client: Arc<UsbHelperClient>,
    handle: u32,
    job: Pending,
}

impl Open {
    fn endpoint(&self) -> (usize, usize) {
        (self.job.td.slot_i, self.job.td.dci)
    }
}

/// What the helper has to forget of an endpoint, before it gets anything else for it.
struct Cancelled {
    endpoint: (usize, usize),
    client: Arc<UsbHelperClient>,
    handle: u32,
    ep_addr: u8,
    /// The guest only stopped the endpoint, and may go on with the same transfer.
    keep: bool,
    /// What was stopped, as the helper may have told already how it ended, or may have a part of its answer
    /// that is for no other transfer. `None` once the guest or `kept` has all there is of it.
    td: Option<Transfer>,
}

impl Cancelled {
    /// Whether the helper may have something for the guest to go on with.
    fn can_go_on(&self) -> bool {
        self.keep && self.td.as_ref().map_or(self.ep_addr & 0x80 != 0, |td| !td.is_non_replayable())
    }

    fn told(&self) -> Self {
        Self { client: Arc::clone(&self.client), td: None, ..*self }
    }
}

/// What a read got just as the guest stopped it. The device won't send that again.
struct Kept {
    td: Transfer,
    bytes: Vec<u8>,
}

impl Kept {
    fn endpoint(&self) -> (usize, usize) {
        (self.td.slot_i, self.td.dci)
    }
}

struct Scheduled {
    endpoint: (usize, usize),
    ready: Instant,
    // None resumes a bounded drain after the previous turn exhausted its budget.
    transfer: Option<Pending>,
}

struct Active {
    endpoint: (usize, usize),
    doorbell_pending: bool,
    /// Post-TD cursor for an already-dispatched OUT / host-to-device transfer whose
    /// physical progress is uncertain if cancelled before completion.
    dispatched_out_post_cursor: Option<RingCursor>,
}

// One queued or active TD per endpoint. Also bound the aggregate memory occupied
// by snapshots across all slots, including the OUT buffer of an in-flight RPC.
const MAX_BUFFERED_BYTES: usize = 4 * MAX_USB_TRANSFER_PAYLOAD_BYTES;
/// The same for what devices may answer. Four times what the Linux helper leaves open, so that only a guest
/// that stops endpoints and never goes on with them comes near it.
const MAX_ANSWER_BYTES: usize = 16 * MAX_USB_TRANSFER_PAYLOAD_BYTES;
const RETRY_DELAY: Duration = Duration::from_millis(10);

#[derive(Default)]
pub(super) struct PassthroughWorker {
    thread: Option<JoinHandle<()>>,
    wake: Arc<Condvar>,
    stopping: bool,
    resets: u32,
    queue: VecDeque<Scheduled>,
    // Only the worker can set active. Clearing it invalidates a dispatched RPC
    // even if the guest immediately recreates the same slot, endpoint and cursor.
    active: Option<Active>,
    /// What the transfer of an RPC holds.
    active_bytes: usize,
    /// Its endpoint, and the most the device may answer to it.
    active_answer: Option<((usize, usize), usize)>,
    /// The endpoint of an RPC that was invalidated, while the guest has only stopped it.
    active_stopped: Option<(usize, usize)>,
    // One per endpoint, as in `queue`.
    open: Vec<Open>,
    cancelled: VecDeque<Cancelled>,
    /// Endpoints of which the helper may still have what a stopped transfer got.
    stopped: Vec<Cancelled>,
    // One per endpoint, as in `queue`.
    kept: Vec<Kept>,
    /// Whose events the worker waits for now.
    waiting: Option<Arc<UsbHelperClient>>,
    turn: usize,
    busy_client: Option<Arc<UsbHelperClient>>,
    closing: Vec<Arc<UsbPassthroughDevice>>,
}

type Retired = Vec<((usize, usize), RingCursor)>;

impl PassthroughWorker {
    pub(super) fn start(&mut self, core: &Arc<XhciCore>) -> io::Result<()> {
        if self.thread.is_none() {
            let core = Arc::clone(core);
            let wake = Arc::clone(&self.wake);
            self.thread = Some(thread::Builder::new().name("xhci-usb".into()).spawn(move || {
                run(&core, &wake);
            })?);
        }
        Ok(())
    }

    pub(super) fn stop(&mut self) -> Option<JoinHandle<()>> {
        self.stopping = true;
        let _ = self.cancel_all(false);
        if HELPER_TELLS && let Some(client) = self.busy_client.as_ref().or(self.waiting.as_ref()) {
            // Whatever the helper is still at, nobody needs the answer. It closes its devices by itself.
            client.hang_up();
        }
        self.thread.take()
    }

    /// Has the worker look at what there is to do.
    pub(super) fn wake(&self) {
        self.wake.notify_one();
        if let Some(client) = &self.waiting {
            client.kick();
        }
    }

    pub(super) fn cancel_all(&mut self, keep: bool) -> Retired {
        self.queue.clear();
        let mut retired = Vec::new();
        self.cancel_dispatched(|_| true, keep, &mut retired);
        self.wake();
        retired
    }

    /// With `keep` the guest has stopped the endpoints, and may go on where it was.
    pub(super) fn cancel(&mut self, slot_i: usize, mask: u32, keep: bool) -> Retired {
        let matches = |(s, dci)| s == slot_i && (mask & (1u32 << dci)) != 0;
        let queued = self.queue.len();
        self.queue.retain(|p| !matches(p.endpoint));
        let mut retired = Vec::new();
        let told = self.cancel_dispatched(matches, keep, &mut retired);
        // Recompute any retry deadline. Commands for emulated devices leave
        // an idle passthrough worker asleep.
        if self.queue.len() != queued || told {
            self.wake();
        }
        retired
    }

    /// Of transfers the helper has. Returns whether it has to be told.
    fn cancel_dispatched(
        &mut self,
        matches: impl Fn((usize, usize)) -> bool,
        keep: bool,
        retired: &mut Retired,
    ) -> bool {
        if !keep {
            // The transfer the guest stopped is not the one it goes on with.
            self.active_stopped.take_if(|endpoint| matches(*endpoint));
            self.cancelled.iter_mut().filter(|c| matches(c.endpoint)).for_each(|c| c.keep = false);
            self.kept.retain(|kept| !matches(kept.endpoint()));
        }
        if let Some(active) = self.active.take_if(|a| matches(a.endpoint)) {
            self.active_stopped = keep.then_some(active.endpoint);
            retired.extend(active.dispatched_out_post_cursor.map(|cursor| (active.endpoint, cursor)));
        }
        let told = self.cancelled.len();
        for open in self.open.extract_if(.., |open| matches(open.endpoint())) {
            let endpoint = open.endpoint();
            if open.job.td.is_non_replayable() {
                retired.push((endpoint, open.job.td.post_cursor()));
            }
            self.cancelled.push_back(Cancelled {
                endpoint,
                client: open.client,
                handle: open.handle,
                ep_addr: dci_to_ep_addr(endpoint.1),
                keep,
                td: Some(open.job.td),
            });
        }
        if !keep {
            self.cancelled.extend(
                self.stopped.extract_if(.., |s| matches(s.endpoint)).map(|s| Cancelled { keep: false, ..s }),
            );
        }
        self.cancelled.len() != told
    }

    pub(super) fn reset(&mut self, port_id: u8) {
        self.resets |= 1 << port_id;
        self.wake();
    }

    pub(super) fn detach(&mut self, dev: Arc<UsbPassthroughDevice>) -> Option<Arc<UsbPassthroughDevice>> {
        self.resets &= !(1 << dev.info.port_id);
        // Closing the device cancels them all.
        self.cancelled.retain(|c| !dev.is(&c.client, c.handle));
        self.stopped.retain(|c| !dev.is(&c.client, c.handle));
        self.wake();
        // One client serializes all its handles on one stream. Never make detach
        // wait for another endpoint's (or even another port's) blocking RPC.
        if self.busy_client.as_ref().is_some_and(|client| Arc::ptr_eq(client, &dev.client)) {
            self.closing.push(dev);
            None
        } else {
            Some(dev)
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn open_transfers(&self) -> impl Iterator<Item = &Transfer> {
        self.open.iter().map(|open| &open.job.td)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn kept_reads(&self) -> usize {
        self.kept.len()
    }

    fn rpc_has_ended(&mut self) {
        (self.active_bytes, self.active_answer) = (0, None);
    }

    /// Of a transfer the guest stopped before it could learn how it ended.
    fn keep(&mut self, td: Transfer, result: TransferResult) {
        let TransferResult::Complete(bytes) = result else { return };
        if td.is_non_replayable() {
            // The guest's ring is past it already.
            return;
        }
        // There is room for it since `queue` took the transfer.
        let new = Kept { td, bytes };
        self.kept.retain(|kept| kept.endpoint() != new.endpoint());
        self.kept.push(new);
    }

    /// What was kept for this transfer. Any other at its endpoint means that the guest has given that up.
    fn take_kept(&mut self, td: &Transfer) -> Option<Vec<u8>> {
        let at = self.kept.iter().position(|kept| kept.endpoint() == (td.slot_i, td.dci))?;
        let kept = self.kept.swap_remove(at);
        (kept.td == *td).then_some(kept.bytes)
    }

    /// What the helper has to forget before it gets this transfer, as the guest has put it in the place of the
    /// one it stopped.
    fn take_given_up(&mut self, td: &Transfer) -> Option<Cancelled> {
        let at = self.stopped.iter().position(|stopped| {
            stopped.endpoint == (td.slot_i, td.dci) && stopped.td.as_ref().is_some_and(|other| other != td)
        })?;
        Some(Cancelled { keep: false, ..self.stopped.swap_remove(at) })
    }

    pub(super) fn already_pending(&mut self, slot_i: usize, dci: usize) -> bool {
        if let Some(active) = &mut self.active
            && active.endpoint == (slot_i, dci)
        {
            active.doorbell_pending = true;
            return true;
        }
        if let Some(open) = self.open.iter_mut().find(|open| open.endpoint() == (slot_i, dci)) {
            open.job.remaining = MAX_RING_STEPS;
            return true;
        }
        if let Some(p) = self.queue.iter_mut().find(|p| p.endpoint == (slot_i, dci)) {
            if let Some(job) = &mut p.transfer {
                job.remaining = MAX_RING_STEPS;
            }
            p.ready = Instant::now();
            self.wake();
            return true;
        }
        false
    }

    pub(super) fn resume_drain(&mut self, slot_i: usize, dci: usize) {
        // A cyclic No-Op ring must not busy-loop. A doorbell can expedite this turn.
        self.queue.push_back(Scheduled {
            endpoint: (slot_i, dci),
            ready: Instant::now() + RETRY_DELAY,
            transfer: None,
        });
        self.wake();
    }

    fn schedule(&mut self, job: Pending, ready: Instant) {
        self.queue.push_back(Scheduled { endpoint: (job.td.slot_i, job.td.dci), ready, transfer: Some(job) });
        self.wake();
    }

    /// Return the rejected TD to the ring engine if it exceeds the controller budget.
    ///
    /// An answer has to fit before the device is asked. If the guest stops the endpoint as it comes, it is kept
    /// here for as long as the guest likes, and the device won't say it again.
    pub(super) fn queue(&mut self, td: Transfer, remaining: usize) -> Option<Transfer> {
        let jobs = self.queue.iter().filter_map(|p| p.transfer.as_ref());
        let jobs = || jobs.clone().chain(self.open.iter().map(|open| &open.job)).map(|job| &job.td);
        let queued = jobs().map(Transfer::buffered_bytes).sum::<usize>();
        let stopped = self.cancelled.iter().filter(|c| c.keep).filter_map(|c| c.td.as_ref());
        // An endpoint never has two: a transfer goes on with what was kept or stopped there, or drops it before
        // the device is asked. So what waits there with it takes no more room.
        let mut answers: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        let others = jobs().chain(stopped).chain(self.kept.iter().map(|kept| &kept.td));
        let others = others.map(|other| ((other.slot_i, other.dci), other.answer_bytes()));
        for (endpoint, bytes) in others.chain(self.active_answer) {
            let most = answers.entry(endpoint).or_default();
            *most = bytes.max(*most);
        }
        answers.insert((td.slot_i, td.dci), td.answer_bytes());
        if queued + self.active_bytes + td.buffered_bytes() > MAX_BUFFERED_BYTES
            || answers.values().sum::<usize>() > MAX_ANSWER_BYTES
        {
            return Some(td);
        }
        self.schedule(Pending { td, remaining }, Instant::now());
        None
    }
}

enum Work {
    Cancel(Cancelled),
    Reset(Arc<UsbPassthroughDevice>),
    Submit(Arc<UsbPassthroughDevice>, Pending),
    Wait(Arc<UsbHelperClient>, Duration),
}

impl Work {
    /// Whose stream it takes for as long as the helper needs. A wait makes room for others.
    fn client(&self) -> Option<&Arc<UsbHelperClient>> {
        match self {
            Self::Cancel(cancelled) => Some(&cancelled.client),
            Self::Reset(device) | Self::Submit(device, _) => Some(&device.client),
            Self::Wait(..) => None,
        }
    }
}

/// Which helper to wait for, and for how long at most. `None` with no device whose helper has events.
fn next_wait(st: &mut XhciState, until: Option<Instant>) -> Option<(Arc<UsbHelperClient>, Duration)> {
    if !HELPER_TELLS {
        return None;
    }
    let mut clients: Vec<&Arc<UsbHelperClient>> = Vec::new();
    for device in st.passthrough.iter().flatten() {
        if !clients.iter().any(|client| Arc::ptr_eq(client, &device.client)) {
            clients.push(&device.client);
        }
    }
    let longest = if clients.len() > 1 { SHARED_WAIT } else { LONGEST_WAIT };
    st.worker.turn = st.worker.turn.wrapping_add(1);
    let client = Arc::clone(clients.get(st.worker.turn.checked_rem(clients.len())?)?);
    let left = until.map_or(longest, |until| until.saturating_duration_since(Instant::now()));
    // Rounded up: a wait of no time at all would only spin until the moment comes.
    Some((client, left.min(longest).max(Duration::from_millis(1))))
}

fn run(core: &XhciCore, wake: &Condvar) {
    'worker: loop {
        let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
        let work = loop {
            let worker = &mut st.worker;
            if worker.stopping {
                return;
            }
            // Before anything new for the same endpoints.
            if let Some(cancelled) = worker.cancelled.pop_front() {
                let told = cancelled.told();
                if cancelled.can_go_on() {
                    worker.stopped.push(cancelled);
                }
                break Work::Cancel(told);
            }
            // Coalesce resets by port and order them before any new transfers.
            if worker.resets != 0 {
                let port = worker.resets.trailing_zeros() as u8;
                worker.resets &= !(1 << port);
                if let Some(dev) = st.passthrough_device(port) {
                    break Work::Reset(Arc::clone(dev));
                }
                continue;
            }
            let now = Instant::now();
            if let Some(i) = worker.queue.iter().position(|p| p.ready <= now) {
                let scheduled = worker.queue.remove(i).unwrap();
                let (slot_i, dci) = scheduled.endpoint;
                let slot = &st.slots[slot_i];
                if st.usbsts & USBSTS_HCH != 0 || !slot.enabled || slot.eps[dci].state != EP_STATE_RUNNING {
                    continue;
                }
                let Some(dev) = st.passthrough_device(slot.port_id) else { continue };
                if let Some(job) = scheduled.transfer {
                    let dev = Arc::clone(dev);
                    let Some(bytes) = st.worker.take_kept(&job.td) else {
                        let Some(other) = st.worker.take_given_up(&job.td) else {
                            break Work::Submit(dev, job);
                        };
                        // First, or the helper takes this for the read that was stopped and gives it that data.
                        let endpoint = (slot_i, dci);
                        st.worker.queue.push_front(Scheduled { endpoint, ready: now, transfer: Some(job) });
                        break Work::Cancel(other);
                    };
                    if finish(&mut st, core, job, TransferResult::Complete(bytes)) {
                        core.set_irq(&mut st, true);
                    }
                    continue 'worker;
                }
                if drain(&mut st, &core.mem, slot_i, dci, MAX_RING_STEPS) {
                    core.set_irq(&mut st, true);
                }
                continue 'worker;
            }
            let next = worker.queue.iter().map(|p| p.ready).min();
            if let Some((client, longest)) = next_wait(&mut st, next) {
                break Work::Wait(client, longest);
            }
            st = if let Some(next) = next {
                wake.wait_timeout(st, next.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            } else {
                wake.wait(st).unwrap_or_else(|e| e.into_inner())
            };
        };
        if let Work::Submit(_, job) = &work {
            let endpoint = (job.td.slot_i, job.td.dci);
            st.worker.active = Some(Active {
                endpoint,
                doorbell_pending: false,
                dispatched_out_post_cursor: job.td.is_non_replayable().then_some(job.td.post_cursor()),
            });
            st.worker.active_bytes = job.td.buffered_bytes();
            st.worker.active_answer = Some((endpoint, job.td.answer_bytes()));
            st.worker.active_stopped = None;
            // What a stopped transfer got goes with this one.
            st.worker.stopped.retain(|s| s.endpoint != endpoint);
        }
        st.worker.busy_client = work.client().cloned();
        if let Work::Wait(client, _) = &work {
            st.worker.waiting = Some(Arc::clone(client));
        }
        drop(st);

        match work {
            Work::Cancel(cancelled) => {
                cancelled.client.cancel(cancelled.handle, cancelled.ep_addr, cancelled.keep);
            }
            Work::Reset(device) => {
                let _ = device.client.reset(device.handle);
            }
            Work::Submit(device, job) => {
                let result = device.execute(&job.td);
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                if submitted(&mut st, core, &device, job, result) {
                    core.set_irq(&mut st, true);
                }
            }
            Work::Wait(client, longest) => {
                let event = client.wait(longest);
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.worker.waiting = None;
                if let Ok(UsbEvent::Unplugged { handle }) = event
                    && !st.passthrough.iter().flatten().any(|dev| dev.is(&client, handle))
                {
                    // It is just being attached or closed. The helper tells again.
                    drop(st);
                    thread::sleep(Duration::from_millis(1));
                } else if tell(&mut st, core, &client, event) {
                    core.set_irq(&mut st, true);
                }
            }
        }
        // Draining this list can call client.close. Do it without the state lock.
        loop {
            let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.worker.closing.is_empty() {
                st.worker.busy_client = None;
                break;
            }
            let closing = std::mem::take(&mut st.worker.closing);
            drop(st);
            drop(closing);
        }
    }
}

/// What the helper said to a transfer it was given.
fn submitted(
    st: &mut XhciState,
    core: &XhciCore,
    device: &Arc<UsbPassthroughDevice>,
    mut job: Pending,
    result: Executed,
) -> bool {
    match result {
        Executed::Ended(result) => complete(st, core, device, job, result),
        Executed::Gone => {
            st.worker.rpc_has_ended();
            st.worker.active = None;
            unplug(st, core, &device.client, Some(device.handle));
            false
        }
        Executed::Open => {
            st.worker.rpc_has_ended();
            let endpoint = (job.td.slot_i, job.td.dci);
            let (client, handle) = (Arc::clone(&device.client), device.handle);
            let Some(active) = st.worker.active.take() else {
                // The guest took it back before the helper had it.
                if st.passthrough.iter().flatten().any(|dev| Arc::ptr_eq(dev, device)) {
                    let ep_addr = dci_to_ep_addr(endpoint.1);
                    let keep = st.worker.active_stopped.take() == Some(endpoint);
                    let td = Some(job.td);
                    let cancelled = Cancelled { endpoint, client, handle, ep_addr, keep, td };
                    st.worker.cancelled.push_front(cancelled);
                }
                return false;
            };
            if active.doorbell_pending {
                job.remaining = MAX_RING_STEPS;
            }
            // The helper has its own copy.
            job.td.data_out = Vec::new();
            st.worker.open.push(Open { client, handle, job });
            false
        }
    }
}

/// Takes an event of the helper to the guest.
pub(super) fn tell(
    st: &mut XhciState,
    core: &XhciCore,
    client: &Arc<UsbHelperClient>,
    event: Result<UsbEvent, String>,
) -> bool {
    match event {
        Ok(UsbEvent::Idle) => false,
        Ok(UsbEvent::Unplugged { handle }) => {
            unplug(st, core, client, Some(handle));
            false
        }
        Ok(UsbEvent::Done { handle, ep_addr, reply }) => {
            let found = st.worker.open.iter().position(|open| {
                open.handle == handle
                    && Arc::ptr_eq(&open.client, client)
                    && dci_to_ep_addr(open.job.td.dci) == ep_addr
            });
            let Some(at) = found else {
                // The guest took it back while the event was on its way.
                let stopped = st.worker.cancelled.iter_mut().find(|cancelled| {
                    cancelled.keep
                        && cancelled.handle == handle
                        && Arc::ptr_eq(&cancelled.client, client)
                        && cancelled.ep_addr == ep_addr
                });
                if let Some(td) = stopped.and_then(|stopped| stopped.td.take()) {
                    st.worker.keep(td, ended(reply));
                }
                return false;
            };
            let job = st.worker.open.swap_remove(at).job;
            finish(st, core, job, ended(reply))
        }
        Err(e) => {
            if !st.worker.stopping {
                eprintln!("guesthouse-vmm: USB devices are gone with their helper: {e}");
            }
            unplug(st, core, client, None);
            false
        }
    }
}

/// Takes unplugged devices from the guest: the one with `handle`, or all of a helper that is gone.
fn unplug(st: &mut XhciState, core: &XhciCore, client: &Arc<UsbHelperClient>, handle: Option<u32>) {
    for at in 0..st.passthrough.len() {
        let gone = st.passthrough[at]
            .as_ref()
            .is_some_and(|dev| Arc::ptr_eq(&dev.client, client) && handle.is_none_or(|h| h == dev.handle));
        if gone && let Some(device) = core.take_device(st, at) {
            // Closed by the worker itself, without the state lock.
            st.worker.closing.push(device);
        }
    }
}

fn complete(
    st: &mut XhciState,
    core: &XhciCore,
    device: &Arc<UsbPassthroughDevice>,
    mut job: Pending,
    result: TransferResult,
) -> bool {
    let (slot_i, dci) = (job.td.slot_i, job.td.dci);
    st.worker.rpc_has_ended();
    let Some(active) = st.worker.active.take() else {
        if st.worker.active_stopped.take() == Some((slot_i, dci)) {
            st.worker.keep(job.td, result);
        }
        return false;
    };
    if active.endpoint != (slot_i, dci)
        || !st.passthrough_device(st.slots[slot_i].port_id).is_some_and(|dev| Arc::ptr_eq(dev, device))
    {
        return false;
    }
    if active.doorbell_pending {
        // Start a fresh bounded turn after this TD, even if it needs more IN polls.
        job.remaining = MAX_RING_STEPS;
    }
    if result == TransferResult::Nak && takes_transfers(st, slot_i, dci) {
        st.worker.schedule(job, Instant::now() + RETRY_DELAY);
        return false;
    }
    finish(st, core, job, result)
}

fn takes_transfers(st: &XhciState, slot_i: usize, dci: usize) -> bool {
    let slot = &st.slots[slot_i];
    st.usbsts & USBSTS_HCH == 0 && slot.enabled && slot.eps[dci].state == EP_STATE_RUNNING
}

/// Gives the guest the end of a transfer, and goes on with its ring.
fn finish(st: &mut XhciState, core: &XhciCore, job: Pending, result: TransferResult) -> bool {
    let (slot_i, dci) = (job.td.slot_i, job.td.dci);
    if !takes_transfers(st, slot_i, dci) {
        return false;
    }
    let mut irq = job.td.finish(st, &core.mem, result);
    if st.slots[slot_i].eps[dci].state == EP_STATE_RUNNING {
        irq |= drain(st, &core.mem, slot_i, dci, job.remaining);
    }
    irq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_the_guest_stopped_are_all_kept_and_no_device_is_asked_for_more_than_fits() {
        let mut worker = PassthroughWorker::default();
        let longest = MAX_USB_TRANSFER_PAYLOAD_BYTES;
        let read = |endpoint: usize| Transfer::read_of(endpoint / 8, 3 + 2 * (endpoint % 8), longest);
        let most = MAX_ANSWER_BYTES / longest;
        for endpoint in 0..most {
            assert!(worker.queue(read(endpoint), 1).is_none(), "endpoint {endpoint}");
        }
        for endpoint in 0..most {
            // The worker takes it, the guest stops the endpoint, and the answer comes.
            let job = worker.queue.pop_front().unwrap().transfer.unwrap();
            worker.keep(job.td, TransferResult::Complete(vec![endpoint as u8; longest]));
            assert!(worker.queue(read(most), 1).is_some(), "room for one more with {endpoint} kept");
        }
        // The guest goes on with them all before the worker comes to the first, which needs no more room.
        for endpoint in 0..most {
            assert!(worker.queue(read(endpoint), 1).is_none(), "endpoint {endpoint}");
        }
        assert!(worker.queue(read(most), 1).is_some());
        for endpoint in 0..most {
            let job = worker.queue.pop_front().unwrap().transfer.unwrap();
            let kept = worker.take_kept(&job.td).expect("an answer was lost");
            assert_eq!((kept.len(), kept[0]), (longest, endpoint as u8));
        }
        assert!(worker.queue(read(most), 1).is_none());
    }
}
