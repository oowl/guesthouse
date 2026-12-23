// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native Rust Hyper-V VMBus bus, channel transport traits, and Integration Services devices.

mod channel;
mod gpadl;
mod proto;
mod ring;
pub mod synic;
#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(crate) use tests::check_resampled_offers;
pub mod timesync;

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::VmmError;
use crate::mem::GuestMemory;

use channel::{Binding, Offer, Worker};
use gpadl::Gpadls;
use proto::{Contact, MAX_PENDING};
pub use proto::{
    VMBUS_VERSION_WIN8_1, VMBUS_VERSION_WIN10, VMBUS_VERSION_WIN10_V4_1, VMBUS_VERSION_WIN10_V5,
    VMBUS_VERSION_WIN10_V5_1, VMBUS_VERSION_WIN10_V5_2, VMBUS_VERSION_WIN10_V5_3,
};
pub use synic::{
    HV_EVENT_FLAGS_BYTE_COUNT, HV_MESSAGE_SIZE, HV_MESSAGE_TYPE_NONE, HV_MESSAGE_TYPE_VMBUS,
    HV_STATUS_ACCESS_DENIED, HV_STATUS_INSUFFICIENT_BUFFERS, HV_STATUS_INVALID_ALIGNMENT,
    HV_STATUS_INVALID_CONNECTION_ID, HV_STATUS_INVALID_HYPERCALL_CODE, HV_STATUS_INVALID_HYPERCALL_INPUT,
    HV_STATUS_INVALID_PARAMETER, HV_STATUS_SUCCESS, HV_SYNIC_MAX_MSG_PAYLOAD, HV_SYNIC_SINT_COUNT,
    HV_X64_MSR_EOM, HV_X64_MSR_SCONTROL, HV_X64_MSR_SIEFP, HV_X64_MSR_SIMP, HV_X64_MSR_SINT0,
    HV_X64_MSR_SINT15, HV_X64_MSR_SVERSION, HVCALL_POST_MESSAGE, HVCALL_SIGNAL_EVENT, HypercallInfo,
    NoopSynicBackend, SynicBackend, SynicMsrUpdate, VMBUS_EVENT_CONNECTION_ID, VMBUS_MESSAGE_CONNECTION_ID,
    VMBUS_MESSAGE_CONNECTION_ID_4, VMBUS_MESSAGE_SINT, VmbusExitHandler,
};
pub use timesync::{HV_TIMESYNC_CLASS_GUID, HV_TIMESYNC_INSTANCE_GUID, HvTimeSync};

/// Default Q35 IRQ advertised in DSDT `VMBS._CRS`.
pub const VMBUS_DEFAULT_IRQ: u8 = 7;

/// VMBus channel offer flag: expose device interface to PnP / guest drivers.
pub const VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE: u16 = 0x2000;
/// VMBus channel offer flag: named pipe mode (used by Integration Services such as `hv-timesync`).
pub const VMBUS_CHANNEL_NAMED_PIPE_MODE: u16 = 0x0010;
/// `user_data[0..4]` pipe mode value for message-oriented named pipe channels.
pub const VMBUS_PIPE_MODE_MESSAGE: u32 = 0x0004;

/// Mixed-endian 16-byte Windows/Hyper-V GUID (`Data1` LE, `Data2` LE, `Data3` LE, `Data4` BE).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct VmbusGuid(pub [u8; 16]);

impl VmbusGuid {
    /// Construct a mixed-endian Hyper-V GUID from its standard Windows fields.
    pub const fn from_fields(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        let b1 = d1.to_le_bytes();
        let b2 = d2.to_le_bytes();
        let b3 = d3.to_le_bytes();
        Self([
            b1[0], b1[1], b1[2], b1[3], b2[0], b2[1], b3[0], b3[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5],
            d4[6], d4[7],
        ])
    }

    /// Parse a canonical hyphenated RFC 4122 GUID (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`)
    /// into mixed-endian Windows/Hyper-V wire byte order.
    pub fn parse(s: &str) -> Result<Self, VmmError> {
        let parts: Vec<&str> = s.trim().split('-').collect();
        if parts.len() != 5
            || parts[0].len() != 8
            || parts[1].len() != 4
            || parts[2].len() != 4
            || parts[3].len() != 4
            || parts[4].len() != 12
            || !parts.iter().all(|part| part.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(VmmError::bad_argument(format!("invalid VMBus GUID '{s}'")));
        }
        let d1 = u32::from_str_radix(parts[0], 16)
            .map_err(|_| VmmError::bad_argument(format!("invalid VMBus GUID '{s}'")))?;
        let d2 = u16::from_str_radix(parts[1], 16)
            .map_err(|_| VmmError::bad_argument(format!("invalid VMBus GUID '{s}'")))?;
        let d3 = u16::from_str_radix(parts[2], 16)
            .map_err(|_| VmmError::bad_argument(format!("invalid VMBus GUID '{s}'")))?;
        let mut d4 = [0u8; 8];
        for i in 0..2 {
            d4[i] = u8::from_str_radix(&parts[3][i * 2..i * 2 + 2], 16)
                .map_err(|_| VmmError::bad_argument(format!("invalid VMBus GUID '{s}'")))?;
        }
        for i in 0..6 {
            d4[2 + i] = u8::from_str_radix(&parts[4][i * 2..i * 2 + 2], 16)
                .map_err(|_| VmmError::bad_argument(format!("invalid VMBus GUID '{s}'")))?;
        }
        Ok(Self::from_fields(d1, d2, d3, d4))
    }

    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// Hyper-V VMBus ring packet type (`vmpacket_descriptor.type`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum VmbusPacketKind {
    Inband = 0x0006,
    GpaDirect = 0x0009,
    Completion = 0x000B,
}

impl VmbusPacketKind {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            0x0006 => Some(Self::Inband),
            0x0009 => Some(Self::GpaDirect),
            0x000B => Some(Self::Completion),
            _ => None,
        }
    }
}

/// Guest physical memory range carried by a `VmbusPacketKind::GpaDirect` packet.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct GpaRange {
    pub base: u64,
    pub len: u64,
}

/// Decoded VMBus ring packet exchanged between guest and host device backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmbusPacket {
    pub kind: VmbusPacketKind,
    pub flags: u16,
    pub transaction_id: u64,
    pub ranges: Vec<GpaRange>,
    pub payload: Vec<u8>,
}

/// Static offer descriptor returned by a [`VmbusDevice`].
#[derive(Clone, Debug)]
pub struct VmbusChannelConfig {
    pub class_id: VmbusGuid,
    pub instance_id: VmbusGuid,
    pub channel_flags: u16,
    pub mmio_size_mb: u16,
    pub user_data: [u8; 120],
    pub subchannel_count: u16,
    pub monitor_allocated: bool,
}

/// Abstract open-channel transport behind [`VmbusChannelHandle`], allowing both real GPADL
/// ring-buffer channels and lightweight in-memory test channels.
pub trait VmbusChannelTransport: Send + Sync {
    fn channel_id(&self) -> u32;
    fn connection_id(&self) -> u32;
    fn open_id(&self) -> u32;
    fn is_open(&self) -> bool;
    fn can_send(&self, payload_len: usize) -> bool;
    fn send_packet(
        &self,
        kind: VmbusPacketKind,
        flags: u16,
        transaction_id: u64,
        payload: &[u8],
    ) -> Result<bool, VmmError>;
    fn try_recv_packet(&self) -> Result<Option<VmbusPacket>, VmmError>;
    fn notify_guest(&self) -> Result<(), VmmError>;
    fn set_host_interrupt_mask(&self, masked: bool);
}

/// Cloneable handle to an open VMBus channel passed to [`VmbusDevice::on_open`].
#[derive(Clone)]
pub struct VmbusChannelHandle(Arc<dyn VmbusChannelTransport>);

impl VmbusChannelHandle {
    pub fn from_transport(transport: Arc<dyn VmbusChannelTransport>) -> Self {
        Self(transport)
    }

    #[inline]
    pub fn channel_id(&self) -> u32 {
        self.0.channel_id()
    }

    #[inline]
    pub fn connection_id(&self) -> u32 {
        self.0.connection_id()
    }

    #[inline]
    pub fn open_id(&self) -> u32 {
        self.0.open_id()
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.0.is_open()
    }

    #[inline]
    pub fn can_send(&self, payload_len: usize) -> bool {
        self.0.can_send(payload_len)
    }

    /// Write a VMBus packet into the host->guest ring. Returns `Ok(true)` if enqueued or
    /// `Ok(false)` if the guest ring does not currently have enough free bytes (backpressure).
    #[inline]
    pub fn send_packet(
        &self,
        kind: VmbusPacketKind,
        flags: u16,
        transaction_id: u64,
        payload: &[u8],
    ) -> Result<bool, VmmError> {
        self.0.send_packet(kind, flags, transaction_id, payload)
    }

    /// Convenience helper for `VmbusPacketKind::Inband`.
    #[inline]
    pub fn send_inband(
        &self,
        payload: &[u8],
        transaction_id: u64,
        need_comp: bool,
    ) -> Result<bool, VmmError> {
        let flags = if need_comp { 0x0001 } else { 0 };
        self.send_packet(VmbusPacketKind::Inband, flags, transaction_id, payload)
    }

    /// Convenience helper for `VmbusPacketKind::Completion`.
    #[inline]
    pub fn send_completion(&self, payload: &[u8], transaction_id: u64) -> Result<bool, VmmError> {
        self.send_packet(VmbusPacketKind::Completion, 0, transaction_id, payload)
    }

    /// Pop the next packet from the guest->host ring, or `Ok(None)` when the ring is empty.
    #[inline]
    pub fn try_recv_packet(&self) -> Result<Option<VmbusPacket>, VmmError> {
        self.0.try_recv_packet()
    }

    #[inline]
    pub fn notify_guest(&self) -> Result<(), VmmError> {
        self.0.notify_guest()
    }

    #[inline]
    pub fn set_host_interrupt_mask(&self, masked: bool) {
        self.0.set_host_interrupt_mask(masked);
    }
}

/// Device endpoint attached to [`VmbusBridge`] (e.g. `gpupv-global`, `gpupv-vgpu`, `hv-timesync`).
pub trait VmbusDevice: Send + Sync {
    fn name(&self) -> &'static str;
    fn config(&self) -> VmbusChannelConfig;
    fn on_open(&self, channel: VmbusChannelHandle, user_data: &[u8; 120]) -> Result<(), VmmError>;
    fn on_close(&self);
    fn on_notify(&self, channel: &VmbusChannelHandle);
    fn on_reset(&self) {
        self.on_close();
    }
}

/// In-memory [`VmbusChannelTransport`] test helper for unit-testing [`VmbusDevice`] backends
/// (such as GPU-PV and TimeSync) independently of full GPADL ring buffers.
pub struct InMemoryVmbusChannel {
    channel_id: u32,
    connection_id: u32,
    open_id: u32,
    open: AtomicBool,
    host_masked: AtomicBool,
    max_host_to_guest_bytes: usize,
    guest_to_host: Mutex<VecDeque<VmbusPacket>>,
    host_to_guest: Mutex<VecDeque<VmbusPacket>>,
    host_to_guest_bytes: Mutex<usize>,
    guest_notifies: Mutex<u64>,
}

impl InMemoryVmbusChannel {
    pub fn new(channel_id: u32, max_host_to_guest_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            channel_id,
            connection_id: channel_id,
            open_id: 1,
            open: AtomicBool::new(true),
            host_masked: AtomicBool::new(false),
            max_host_to_guest_bytes,
            guest_to_host: Mutex::new(VecDeque::new()),
            host_to_guest: Mutex::new(VecDeque::new()),
            host_to_guest_bytes: Mutex::new(0),
            guest_notifies: Mutex::new(0),
        })
    }

    pub fn handle(self: &Arc<Self>) -> VmbusChannelHandle {
        VmbusChannelHandle::from_transport(Arc::clone(self) as Arc<dyn VmbusChannelTransport>)
    }

    pub fn push_from_guest(&self, pkt: VmbusPacket) {
        self.guest_to_host.lock().unwrap().push_back(pkt);
    }

    pub fn pop_to_guest(&self) -> Option<VmbusPacket> {
        let pkt = self.host_to_guest.lock().unwrap().pop_front()?;
        let mut bytes = self.host_to_guest_bytes.lock().unwrap();
        *bytes = bytes.saturating_sub(pkt.payload.len());
        Some(pkt)
    }

    pub fn set_open(&self, open: bool) {
        self.open.store(open, Ordering::Release);
    }

    pub fn guest_notify_count(&self) -> u64 {
        *self.guest_notifies.lock().unwrap()
    }
}

impl VmbusChannelTransport for InMemoryVmbusChannel {
    fn channel_id(&self) -> u32 {
        self.channel_id
    }

    fn connection_id(&self) -> u32 {
        self.connection_id
    }

    fn open_id(&self) -> u32 {
        self.open_id
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    fn can_send(&self, payload_len: usize) -> bool {
        let used = *self.host_to_guest_bytes.lock().unwrap();
        used.saturating_add(payload_len) <= self.max_host_to_guest_bytes
    }

    fn send_packet(
        &self,
        kind: VmbusPacketKind,
        flags: u16,
        transaction_id: u64,
        payload: &[u8],
    ) -> Result<bool, VmmError> {
        if !self.is_open() {
            return Err(VmmError::bad_argument("VMBus channel is closed"));
        }
        let mut used = self.host_to_guest_bytes.lock().unwrap();
        if used.saturating_add(payload.len()) > self.max_host_to_guest_bytes {
            return Ok(false);
        }
        *used += payload.len();
        self.host_to_guest.lock().unwrap().push_back(VmbusPacket {
            kind,
            flags,
            transaction_id,
            ranges: Vec::new(),
            payload: payload.to_vec(),
        });
        drop(used);
        *self.guest_notifies.lock().unwrap() += 1;
        Ok(true)
    }

    fn try_recv_packet(&self) -> Result<Option<VmbusPacket>, VmmError> {
        Ok(self.guest_to_host.lock().unwrap().pop_front())
    }

    fn notify_guest(&self) -> Result<(), VmmError> {
        *self.guest_notifies.lock().unwrap() += 1;
        Ok(())
    }

    fn set_host_interrupt_mask(&self, masked: bool) {
        self.host_masked.store(masked, Ordering::Release);
    }
}

/// Control operations from all vCPUs are serialized. Ring I/O and device
/// callbacks from the poller run independently of this lock.
#[derive(Default)]
struct Bus {
    observed_vcpus: u32,
    contact: Option<Contact>,
    offers: Vec<Offer>,
    gpadls: Gpadls,
    pending: VecDeque<(u32, Vec<u8>)>,
    worker: Option<Worker>,
    stopped: bool,
}

impl Bus {
    fn observe_vp(&mut self, vp: u32) {
        // Only a hypervisor-supplied vcpu_idx establishes that a VP exists.
        // Q35 numbers VPs consecutively and has eight-bit APIC IDs.
        if vp < 256 {
            self.observed_vcpus = self.observed_vcpus.max(vp + 1);
        }
    }

    fn binding(&self, relid: u32) -> Option<Arc<Binding>> {
        self.offers.get(relid.checked_sub(1)? as usize)?.open.clone()
    }

    fn close(&mut self, relid: u32) {
        if let Some(offer) = self.offers.get_mut(relid.wrapping_sub(1) as usize)
            && let Some(binding) = offer.open.take()
        {
            binding.close(self.worker.as_ref(), false);
        }
    }

    fn disconnect(&mut self, reset: bool) {
        self.pending.clear();
        for offer in &mut self.offers {
            offer.offered = false;
            if let Some(binding) = offer.open.take() {
                binding.close(self.worker.as_ref(), reset);
            } else if reset {
                offer.device.on_reset();
            }
        }
        self.gpadls = Gpadls::default();
        self.contact = None;
    }
}

/// Top-level Hyper-V VMBus controller managing channel offers, GPADLs, rings, and eventfds.
pub struct VmbusBridge {
    mem: Arc<GuestMemory>,
    synic: Arc<dyn SynicBackend>,
    irq: u8,
    mmio_base: u64,
    mmio_size: u64,
    bus: Arc<Mutex<Bus>>,
}

impl VmbusBridge {
    /// Construct a deferred `VmbusBridge` spawning zero threads (safe before entering the jail).
    pub fn new(
        mem: Arc<GuestMemory>,
        synic: Arc<dyn SynicBackend>,
        irq: u8,
        mmio_base: u64,
        mmio_size: u64,
    ) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self { mem, synic, irq, mmio_base, mmio_size, bus: Arc::default() }))
    }

    /// Register a [`VmbusDevice`] offer and return its 1-based channel `relid`.
    pub fn register_device(&self, device: Arc<dyn VmbusDevice>) -> Result<u32, VmmError> {
        let mut bus = self.bus.lock().unwrap();
        if bus.stopped {
            return Err(VmmError::NoDevice);
        }
        // One REQUESTOFFERS batch, including its terminator, must fit in the FIFO.
        if bus.offers.len() >= MAX_PENDING - 1 {
            return Err(VmmError::NoResources);
        }
        bus.offers.push(Offer { device, offered: false, open: None });
        Ok(bus.offers.len() as u32)
    }

    /// Spawn the post-jail eventfd/epoll dispatch worker (idempotent).
    pub fn start_workers(self: &Arc<Self>) -> io::Result<()> {
        let mut bus = self.bus.lock().unwrap();
        if bus.stopped {
            return Err(io::Error::other("VMBus is shut down"));
        }
        if bus.worker.is_none() {
            bus.worker = Some(Worker::start(Arc::downgrade(&self.bus), self.synic.clone(), &bus.offers)?);
        }
        Ok(())
    }

    // Keep only a weak bus reference on the worker so the bridge can always
    // shut it down and join it when the last owner drops the bridge.
    fn retry_pending(bus: &Mutex<Bus>, synic: &dyn SynicBackend) {
        let _ = bus.lock().unwrap().drain(synic);
    }

    /// Close every channel and forget the guest's contact, keeping devices, worker and offers.
    /// Call with all vCPUs parked.
    pub fn reset(&self) {
        let mut bus = self.bus.lock().unwrap();
        if bus.stopped {
            return;
        }
        bus.disconnect(true);
        // Under the bus lock, so the worker cannot retry a message into a stale page.
        self.synic.reset();
    }

    pub fn shutdown(&self) {
        let mut bus = self.bus.lock().unwrap();
        if bus.stopped {
            return;
        }
        bus.stopped = true;
        bus.disconnect(false);
        let worker = bus.worker.take();
        drop(bus);
        if let Some(worker) = worker {
            worker.shutdown();
        }
    }

    #[inline]
    pub const fn irq(&self) -> u8 {
        self.irq
    }

    #[inline]
    pub const fn mmio_window(&self) -> (u64, u64) {
        (self.mmio_base, self.mmio_size)
    }
}

impl Drop for VmbusBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl VmbusExitHandler for VmbusBridge {
    fn on_synic_msr(&self, update: SynicMsrUpdate) {
        self.synic.on_synic_msr(update);
        let mut bus = self.bus.lock().unwrap();
        bus.observe_vp(update.vcpu_idx);
        if update.msr == HV_X64_MSR_EOM {
            let _ = bus.drain(self.synic.as_ref());
        }
    }

    fn on_hypercall(&self, call: HypercallInfo) -> u64 {
        u64::from(self.hypercall(call).err().unwrap_or(HV_STATUS_SUCCESS))
    }
}
