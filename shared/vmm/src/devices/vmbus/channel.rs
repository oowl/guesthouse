// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Channel lifetime and notification dispatch. A device can keep its handle
//! after close, but that handle must never access the released guest pages.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};

use crate::os::{EventPoller, PollEvent, WakePipe};

use super::ring::Rings;
use super::{
    Bus, SynicBackend, VMBUS_MESSAGE_SINT, VmbusBridge, VmbusChannelHandle, VmbusChannelTransport,
    VmbusDevice, VmbusPacket, VmbusPacketKind, VmmError,
};

struct Channel {
    relid: u32,
    open_id: u32,
    vp: AtomicU32,
    synic: Arc<dyn SynicBackend>,
    rings: Mutex<Option<Rings>>,
}

impl Channel {
    fn signal(&self) -> Result<(), VmmError> {
        self.synic.signal_event_flag(self.vp.load(Ordering::Acquire), VMBUS_MESSAGE_SINT, self.relid as u16)
    }
}

fn closed() -> VmmError {
    VmmError::bad_argument("VMBus channel is closed")
}

impl VmbusChannelTransport for Channel {
    fn channel_id(&self) -> u32 {
        self.relid
    }

    fn connection_id(&self) -> u32 {
        self.relid
    }

    fn open_id(&self) -> u32 {
        self.open_id
    }

    fn is_open(&self) -> bool {
        self.rings.lock().unwrap().is_some()
    }

    fn can_send(&self, len: usize) -> bool {
        self.rings.lock().unwrap().as_ref().is_some_and(|r| r.to_guest.can_send(len))
    }

    fn send_packet(
        &self,
        kind: VmbusPacketKind,
        flags: u16,
        transaction_id: u64,
        payload: &[u8],
    ) -> Result<bool, VmmError> {
        let guard = self.rings.lock().unwrap();
        let ring = &guard.as_ref().ok_or_else(closed)?.to_guest;
        let Some(signal) = ring.send(kind, flags, transaction_id, payload)? else {
            return Ok(false);
        };
        if signal {
            self.signal()?;
        }
        Ok(true)
    }

    fn try_recv_packet(&self) -> Result<Option<VmbusPacket>, VmmError> {
        let guard = self.rings.lock().unwrap();
        let ring = &guard.as_ref().ok_or_else(closed)?.from_guest;
        let Some((packet, signal)) = ring.recv()? else {
            return Ok(None);
        };
        if signal {
            self.signal()?;
        }
        Ok(Some(packet))
    }

    fn notify_guest(&self) -> Result<(), VmmError> {
        let guard = self.rings.lock().unwrap();
        guard.as_ref().ok_or_else(closed)?;
        self.signal()
    }

    fn set_host_interrupt_mask(&self, masked: bool) {
        if let Some(rings) = self.rings.lock().unwrap().as_ref() {
            let _ = rings.from_guest.mask(masked);
        }
    }
}

pub(super) struct Offer {
    pub device: Arc<dyn VmbusDevice>,
    pub offered: bool,
    pub open: Option<Arc<Binding>>,
}

pub(super) struct Binding {
    pub gpadl: u32,
    channel: Arc<Channel>,
    device: Arc<dyn VmbusDevice>,
    event: Option<File>,
    // Serialize synchronous hypercalls and eventfd callbacks with on_close.
    callback: Mutex<()>,
}

pub(super) struct OpenRequest<'a> {
    pub relid: u32,
    pub open_id: u32,
    pub gpadl: u32,
    pub vp: u32,
    pub user_data: &'a [u8; 120],
}

#[cfg(target_os = "linux")]
fn bind_event(synic: &dyn SynicBackend, relid: u32) -> Result<Option<File>, VmmError> {
    let event = super::synic::new_eventfd()?;
    match synic.register_eventfd(relid, event.as_raw_fd()) {
        Ok(()) => Ok(Some(event)),
        Err(VmmError::Unsupported(_) | VmmError::NoDevice | VmmError::Os(libc::ENOTTY)) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(not(target_os = "linux"))]
fn bind_event(_: &dyn SynicBackend, _: u32) -> Result<Option<File>, VmmError> {
    Ok(None)
}

impl Binding {
    pub fn open(
        request: OpenRequest<'_>,
        rings: Rings,
        device: Arc<dyn VmbusDevice>,
        synic: Arc<dyn SynicBackend>,
        worker: Option<&Worker>,
    ) -> Result<Arc<Self>, VmmError> {
        let event = bind_event(synic.as_ref(), request.relid)?;
        let channel = Arc::new(Channel {
            relid: request.relid,
            open_id: request.open_id,
            vp: AtomicU32::new(request.vp),
            synic,
            rings: Mutex::new(Some(rings)),
        });
        let binding =
            Arc::new(Self { gpadl: request.gpadl, channel, device, event, callback: Mutex::new(()) });
        if let Some(worker) = worker
            && let Err(e) = worker.register(&binding)
        {
            binding.unbind(None);
            return Err(e.into());
        }
        let handle = VmbusChannelHandle::from_transport(binding.channel.clone());
        if let Err(e) = binding.device.on_open(handle, request.user_data) {
            binding.close(worker, false);
            return Err(e);
        }
        Ok(binding)
    }

    pub fn set_vp(&self, vp: u32) {
        self.channel.vp.store(vp, Ordering::Release);
    }

    pub fn notify(&self) {
        let _callback = self.callback.lock().unwrap();
        if self.channel.is_open() {
            self.device.on_notify(&VmbusChannelHandle::from_transport(self.channel.clone()));
        }
    }

    fn unbind(&self, worker: Option<&Worker>) {
        if let Some(event) = &self.event {
            let fd = event.as_raw_fd();
            if let Some(worker) = worker {
                let _ = worker.dispatch.poller.deregister(fd);
                worker.dispatch.wake.wake();
            }
            let _ = self.channel.synic.unregister_eventfd(self.channel.relid, fd);
        }
    }

    pub fn close(&self, worker: Option<&Worker>, reset: bool) {
        // Stop further reads before waiting for a callback that may still
        // be draining a ring the guest continuously refills.
        self.channel.rings.lock().unwrap().take();
        let _callback = self.callback.lock().unwrap();
        self.unbind(worker);
        if reset {
            self.device.on_reset();
        } else {
            self.device.on_close();
        }
    }
}

// Token zero wakes the worker. Channel relids occupy only the low 32 bits.
const EOM_TAG: u64 = 1 << 63;

struct Dispatch {
    poller: EventPoller,
    wake: WakePipe,
    stop: AtomicBool,
}

pub(super) struct Worker {
    dispatch: Arc<Dispatch>,
    thread: JoinHandle<()>,
}

impl Worker {
    pub fn start(bus: Weak<Mutex<Bus>>, synic: Arc<dyn SynicBackend>, offers: &[Offer]) -> io::Result<Self> {
        let dispatch = Arc::new(Dispatch {
            poller: EventPoller::new()?,
            wake: WakePipe::new()?,
            stop: AtomicBool::new(false),
        });
        dispatch.poller.register(dispatch.wake.read_raw(), 0, true, false)?;
        // All VPs share one FIFO, so only the fd is needed to retry delivery.
        for (_, fd) in synic.eom_resample_fds() {
            dispatch.poller.register(fd, EOM_TAG | fd as u64, true, false)?;
        }
        for binding in offers.iter().filter_map(|offer| offer.open.as_ref()) {
            dispatch.register(binding)?;
        }
        let runner = dispatch.clone();
        let thread = thread::Builder::new()
            .name("vmbus-evfd".into())
            .spawn(move || runner.run(bus, synic.as_ref()))?;
        Ok(Self { dispatch, thread })
    }

    fn register(&self, binding: &Binding) -> io::Result<()> {
        self.dispatch.register(binding)?;
        self.dispatch.wake.wake();
        Ok(())
    }

    pub fn shutdown(self) {
        self.dispatch.stop.store(true, Ordering::Release);
        self.dispatch.wake.force_wake();
        let _ = self.thread.join();
    }
}

impl Dispatch {
    fn register(&self, binding: &Binding) -> io::Result<()> {
        if let Some(event) = &binding.event {
            self.poller.register(event.as_raw_fd(), u64::from(binding.channel.relid), true, false)?;
        }
        Ok(())
    }

    fn run(&self, bus: Weak<Mutex<Bus>>, synic: &dyn SynicBackend) {
        let mut events = [PollEvent::default(); 32];
        while !self.stop.load(Ordering::Acquire) {
            let count = match self.poller.wait(&mut events, None) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            for event in &events[..count] {
                if event.token == 0 {
                    self.wake.drain();
                    continue;
                }
                let Some(bus) = bus.upgrade() else { return };
                if event.token & EOM_TAG != 0 {
                    let fd = event.token as RawFd;
                    let mut counter = [0u8; 8];
                    // SAFETY: the worker holds the backend owning this nonblocking
                    // eventfd. One eight-byte read consumes all coalesced EOMs.
                    if unsafe { libc::read(fd, counter.as_mut_ptr().cast(), 8) } == 8 {
                        VmbusBridge::retry_pending(&bus, synic);
                    }
                    continue;
                }
                let binding = bus.lock().unwrap().binding(event.token as u32);
                // A stale event from an earlier open can't notify a new channel:
                // the new eventfd must itself contain a counter.
                if let Some(binding) = binding
                    && let Some(mut fd) = binding.event.as_ref()
                    && fd.read_exact(&mut [0; 8]).is_ok()
                {
                    binding.notify();
                }
            }
        }
    }
}
