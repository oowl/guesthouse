// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VirtIO 1.2 GPU transport. Rendering and resource management live in the
//! virgl worker. This side owns the split rings and host-visible SHM aperture.

use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use guesthouse_gpu_worker_proto::MAX_GPU_WORKER_PAYLOAD;
use guesthouse_gpu_worker_proto::virgl::*;

use crate::mem::GuestMemory;
use crate::os::{EventPoller, PollEvent, WakePipe};
use crate::pci::nvfwd::mapping::{HostmemBacking, Overlay, OverlayError};
use crate::pci::nvfwd::worker::{self, Frame, MAX_NESTED_MAP_OPS, Worker, malformed};
use crate::traits::Stage2Mapper;
use crate::virtio::pci::VirtioShmSlot;
use crate::virtio::{
    Descriptor, VIRTIO_COMMON_FEATURES, VirtioActivateContext, VirtioDevice, VirtioShmRegion,
};

const GPU_FEATURES: u64 =
    VIRTIO_GPU_F_VIRGL | VIRTIO_GPU_F_EDID | VIRTIO_GPU_F_RESOURCE_BLOB | VIRTIO_GPU_F_CONTEXT_INIT;
const CMD_PREFIX: usize = 6; // queue_id: u16, resp_cap: u32

/// Configuration for [`VirtioGpuDevice`].
#[derive(Clone, Debug)]
pub struct VirtioGpuConfig {
    pub socket_path: PathBuf,
    pub hostmem_size: u64,
    pub width: u32,
    pub height: u32,
    pub connect_timeout: Duration,
}

impl VirtioGpuConfig {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            hostmem_size: VIRTIO_GPU_DEFAULT_HOSTMEM_SIZE,
            width: VIRTIO_GPU_DEFAULT_WIDTH,
            height: VIRTIO_GPU_DEFAULT_HEIGHT,
            connect_timeout: Duration::from_secs(5),
        }
    }

    fn validate_dimensions(&self) -> io::Result<()> {
        let dimensions = VIRGL_MIN_DIM..=VIRGL_MAX_DIM;
        if !dimensions.contains(&self.width) || !dimensions.contains(&self.height) {
            return Err(io::Error::new(ErrorKind::InvalidInput, "invalid virgl display dimensions"));
        }
        Ok(())
    }
}

#[derive(Debug)]
enum DispatchError {
    DeviceFault,
    Transport(io::Error),
}

impl From<io::Error> for DispatchError {
    fn from(error: io::Error) -> Self {
        Self::Transport(error)
    }
}

/// The thread holds no reference to the device or its join handle.
struct Dispatch {
    worker: Worker,
    hostmem: Arc<HostmemBacking>,
    slot: Arc<VirtioShmSlot>,
    doorbell: WakePipe,
    activation: Mutex<Option<VirtioActivateContext>>,
    stopping: AtomicBool,
    closing: AtomicBool,
    failed: AtomicBool,
}

impl Dispatch {
    fn run(&self, poller: EventPoller) {
        let mut active = None;
        if let Err(err) = self.dispatch_queues(&poller, &mut active) {
            // Shutdown interrupts a blocked read to send SHUTDOWN. A
            // concurrent guest reset must still discard a partial frame.
            if self.closing.load(Ordering::Acquire) {
                return;
            }
            if matches!(err, DispatchError::Transport(_)) {
                self.worker.disconnect();
            }
            self.failed.store(true, Ordering::Release);
            if !self.stopping.load(Ordering::Acquire)
                && let Some(ctx) = active
            {
                ctx.interrupt.notify_config();
            }
            if let DispatchError::Transport(err) = err {
                eprintln!("guesthouse-vmm: virgl transport failed: {err}");
            }
        }
    }

    fn dispatch_queues(
        &self,
        poller: &EventPoller,
        active: &mut Option<VirtioActivateContext>,
    ) -> Result<(), DispatchError> {
        let mut events = [PollEvent::default(); 2];
        while !self.stopping.load(Ordering::Acquire) {
            let n = match poller.wait(&mut events, None) {
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                result => result?,
            };
            // All worker replies are synchronous. Even readability without
            // HUP here means EOF or unsolicited data between commands.
            if events[..n].iter().any(|e| e.error_or_hup || e.token == 1) {
                return Err(io::Error::from(ErrorKind::ConnectionAborted).into());
            }
            self.doorbell.drain();
            if active.is_none() {
                *active = self.activation.lock().unwrap().take();
                if active.is_some() {
                    // SET_FEATURES_DONE has already been consumed by activate().
                    poller.register(self.worker.as_raw_fd(), 1, true, false)?;
                }
            }
            if let Some(ctx) = active {
                self.drain(ctx)?;
            }
        }
        Ok(())
    }

    fn drain(&self, ctx: &mut VirtioActivateContext) -> Result<(), DispatchError> {
        // Alternate queues so a busy controlq cannot starve the cursor. Arm
        // EVENT_IDX before rechecking avail.idx, including on the last pass.
        let mut descs = Vec::new();
        loop {
            let mut progress = false;
            for (id, q) in ctx.queues.iter_mut().enumerate() {
                if self.stopping.load(Ordering::Acquire) {
                    return Ok(());
                }
                q.arm_notification(&ctx.mem);
                let before = q.next_avail;
                let Some(head) = q.pop_avail_into(&ctx.mem, &mut descs) else {
                    progress |= q.next_avail != before;
                    continue;
                };
                progress = true;
                // A failed command may still have an outstanding hardware fence.
                // Leave its descriptor pending and let run() signal a config change.
                let written = self.command(id as u16, &ctx.mem, &descs)?;
                if self.stopping.load(Ordering::Acquire) {
                    return Ok(());
                }
                if q.push_used(&ctx.mem, head, written) {
                    ctx.interrupt.notify_queue(id as u16);
                }
            }
            if !progress {
                return Ok(());
            }
        }
    }

    fn command(&self, queue: u16, mem: &GuestMemory, descs: &[Descriptor]) -> Result<u32, DispatchError> {
        // Guest memory operations also check the current SMRAM exclusions.
        // Never keep a guest pointer across worker I/O.
        let split = descs.iter().position(|d| d.write).unwrap_or(descs.len());
        let (input, output) = descs.split_at(split);
        let mut request = Vec::new();
        let mut resp_cap = 0usize;
        {
            let _dma = mem.begin_dma();
            let mut total = CMD_PREFIX;
            for d in input {
                let len = d.len as usize;
                if len > MAX_GPU_WORKER_PAYLOAD - total || mem.checked_offset(d.addr, len).is_none() {
                    return Ok(0);
                }
                total += len;
            }
            if total == CMD_PREFIX {
                return Ok(0);
            }
            for d in output {
                if !d.write || mem.checked_offset(d.addr, d.len as usize).is_none() {
                    return Ok(0);
                }
                resp_cap = resp_cap.saturating_add(d.len as usize).min(MAX_GPU_WORKER_PAYLOAD);
            }
            request.reserve_exact(total);
            request.extend_from_slice(&queue.to_le_bytes());
            request.extend_from_slice(&(resp_cap as u32).to_le_bytes());
            for d in input {
                let start = request.len();
                request.resize(start + d.len as usize, 0);
                if mem.read_bytes(d.addr, &mut request[start..]).is_none() {
                    return Ok(0);
                }
            }
        }
        self.worker.send(VIRGL_OP_CMD, &request)?;
        let reply = self.receive_command()?;
        if reply.len() > resp_cap {
            return Err(malformed().into());
        }
        if self.stopping.load(Ordering::Acquire) {
            return Ok(0);
        }
        let _dma = mem.begin_dma();
        let mut written = 0;
        for d in output {
            if written == reply.len() {
                break;
            }
            let n = (d.len as usize).min(reply.len() - written);
            if mem.write_bytes(d.addr, &reply[written..written + n]).is_none() {
                break;
            }
            written += n;
        }
        Ok(written as u32)
    }

    fn receive_command(&self) -> Result<Vec<u8>, DispatchError> {
        let mut maps = 0;
        loop {
            let frame = self.worker.recv()?;
            if frame.opcode == VIRGL_OP_DEVICE_FAULT {
                // Only a complete, empty, descriptor-free fault frame leaves
                // the stream synchronized for the guest's RESET handshake.
                if !frame.expect(VIRGL_OP_DEVICE_FAULT)?.is_empty() {
                    return Err(malformed().into());
                }
                return Err(DispatchError::DeviceFault);
            }
            if !matches!(frame.opcode, VIRGL_OP_BLOB_MAP | VIRGL_OP_BLOB_UNMAP) {
                return Ok(frame.expect(VIRGL_OP_CMD_REPLY)?);
            }
            if maps == MAX_NESTED_MAP_OPS {
                return Err(malformed().into());
            }
            maps += 1;
            let result = self.blob_request(frame);
            if let Err(OverlayError::Fatal) = result {
                self.revoke_hostmem();
                return Err(io::Error::from(OverlayError::Fatal).into());
            }
            self.worker.reply(VIRGL_OP_BLOB_REPLY, result.map_err(Into::into))?;
        }
    }

    fn revoke_hostmem(&self) {
        self.slot.revoke();
        self.failed.store(true, Ordering::Release);
        self.worker.disconnect();
    }

    fn set_features(&self, features: u64) -> io::Result<()> {
        self.worker.send(VIRGL_OP_SET_FEATURES, &features.to_le_bytes())?;
        if !self.worker.recv()?.expect(VIRGL_OP_SET_FEATURES_DONE)?.is_empty() {
            return Err(malformed());
        }
        Ok(())
    }

    fn blob_request(&self, frame: Frame) -> Result<(), OverlayError> {
        if frame.opcode == VIRGL_OP_BLOB_MAP {
            let r = VirglBlobMapReq::decode(&frame.payload)?;
            self.hostmem.overlay(r.offset, r.len, r.prot, Overlay::Blob, frame.one_fd()?)
        } else {
            let r = VirglBlobUnmapReq::decode(&frame.expect(VIRGL_OP_BLOB_UNMAP)?)?;
            self.hostmem.restore(r.offset, r.len)
        }
    }
}

/// Modern GPU backend with one post-jail dispatcher for controlq and cursorq.
pub struct VirtioGpuDevice {
    ready: VirglReady,
    mem: Arc<GuestMemory>,
    events: AtomicU32,
    dispatch: Arc<Dispatch>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl VirtioGpuDevice {
    pub fn connect_deferred(
        cfg: VirtioGpuConfig,
        mem: Arc<GuestMemory>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Arc<Self>> {
        cfg.validate_dimensions()?;
        let stream = worker::connect(&cfg.socket_path, cfg.connect_timeout)?;
        Self::from_stream_deferred(stream, cfg, mem, stage2)
    }

    pub fn from_stream_deferred(
        stream: UnixStream,
        cfg: VirtioGpuConfig,
        mem: Arc<GuestMemory>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Arc<Self>> {
        cfg.validate_dimensions()?;
        let mut worker = Worker::new(stream, cfg.connect_timeout)?;
        let hostmem = Arc::new(HostmemBacking::new_aperture(cfg.hostmem_size)?);
        let hello = VirglHello {
            magic: VIRGL_PROXY_MAGIC,
            version: VIRGL_PROXY_VERSION,
            hostmem_size: cfg.hostmem_size,
            width: cfg.width,
            height: cfg.height,
            ram_spans: worker::ram_spans(&mem),
        };
        let ready = VirglReady::decode(&worker.handshake(
            VIRGL_OP_HELLO,
            &hello.encode(),
            &mem,
            &[],
            VIRGL_OP_READY,
        )?)?;
        if !(1..=VIRTIO_GPU_MAX_SCANOUTS).contains(&ready.num_scanouts) {
            return Err(malformed());
        }
        let dispatch = Arc::new(Dispatch {
            worker,
            hostmem,
            slot: Arc::new(VirtioShmSlot::new(stage2)),
            doorbell: WakePipe::new()?,
            activation: Mutex::new(None),
            stopping: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        Ok(Arc::new(Self { ready, mem, dispatch, events: AtomicU32::new(0), thread: Mutex::new(None) }))
    }

    fn start(&self, handle: &mut Option<JoinHandle<()>>) -> io::Result<()> {
        if self.dispatch.closing.load(Ordering::Acquire) || self.needs_reset() {
            return Err(ErrorKind::NotConnected.into());
        }
        if handle.is_none() {
            let dispatch = Arc::clone(&self.dispatch);
            let poller = EventPoller::new()?;
            poller.register(dispatch.doorbell.read_raw(), 0, true, false)?;
            dispatch.stopping.store(false, Ordering::Release);
            *handle =
                Some(thread::Builder::new().name("virtio-gpu".into()).spawn(move || dispatch.run(poller))?);
        }
        Ok(())
    }

    pub fn start_worker(self: &Arc<Self>) -> io::Result<()> {
        self.start(&mut self.thread.lock().unwrap())
    }

    fn stop(&self, handle: &mut Option<JoinHandle<()>>) {
        self.dispatch.stopping.store(true, Ordering::Release);
        if let Some(thread) = handle.take() {
            self.dispatch.doorbell.force_wake();
            let _ = thread.join();
        }
        self.dispatch.doorbell.drain();
        self.dispatch.activation.lock().unwrap().take();
        self.events.store(0, Ordering::Release);
    }

    fn restore_hostmem(&self) -> io::Result<()> {
        let backing = &self.dispatch.hostmem;
        // A single remap also handles partially released and overlapping blobs.
        let result = backing.restore(0, backing.size() as u64);
        if backing.is_poisoned() {
            self.dispatch.revoke_hostmem();
        }
        result.map_err(Into::into)
    }

    pub fn shutdown(&self) {
        if !self.dispatch.closing.swap(true, Ordering::AcqRel) {
            self.dispatch.stopping.store(true, Ordering::Release);
            self.dispatch.worker.interrupt_read();
            let mut handle = self.thread.lock().unwrap_or_else(|e| e.into_inner());
            self.stop(&mut handle);
            self.dispatch.worker.shutdown(VIRGL_OP_SHUTDOWN);
            if let Err(e) = self.restore_hostmem() {
                eprintln!("guesthouse-vmm: failed to restore virgl hostmem: {e}");
            }
        }
    }
}

impl Drop for VirtioGpuDevice {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl VirtioDevice for VirtioGpuDevice {
    fn device_id(&self) -> u16 {
        VIRTIO_GPU_DEVICE_ID
    }

    fn pci_class(&self) -> u32 {
        VIRTIO_GPU_PCI_CLASS
    }

    fn device_features(&self) -> u64 {
        VIRTIO_COMMON_FEATURES | (self.ready.features & GPU_FEATURES)
    }

    fn num_queues(&self) -> u16 {
        2
    }

    fn queue_max_size(&self, q: u16) -> u16 {
        if q == 0 { 256 } else { 64 }
    }

    fn shm_region(&self) -> Option<VirtioShmRegion> {
        let backing = &self.dispatch.hostmem;
        if backing.is_poisoned() {
            return None;
        }
        // SAFETY: HostmemBacking owns this non-null page-aligned reservation
        // through the last Stage-2 owner. The dispatcher serializes overlays,
        // exposing only shared RW pages or anonymous guards, never Rust references
        // into concurrently accessible bytes. A failed restore revokes the slot.
        let region = unsafe {
            VirtioShmRegion::new(
                VIRTIO_GPU_SHM_ID_HOST_VISIBLE,
                backing.ptr(),
                backing.size(),
                backing.clone(),
            )
        };
        Some(region.with_slot(self.dispatch.slot.clone()))
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[..4].copy_from_slice(&self.events.load(Ordering::Acquire).to_le_bytes());
        cfg[8..12].copy_from_slice(&self.ready.num_scanouts.to_le_bytes());
        cfg[12..].copy_from_slice(&self.ready.num_capsets.to_le_bytes());
        data.fill(0);
        if let Some(bytes) = cfg.get(offset as usize..) {
            let n = bytes.len().min(data.len());
            data[..n].copy_from_slice(&bytes[..n]);
        }
    }

    fn write_config(&self, offset: u64, data: &[u8]) {
        // events_clear is write-one-to-clear. All other fields are read-only.
        let mut clear = [0u8; 4];
        for (i, dst) in clear.iter_mut().enumerate() {
            if let Some(pos) = (4 + i).checked_sub(offset as usize) {
                *dst = data.get(pos).copied().unwrap_or(0);
            }
        }
        self.events.fetch_and(!u32::from_le_bytes(clear), Ordering::AcqRel);
    }

    fn activate(&self, ctx: VirtioActivateContext) {
        let mut handle = self.thread.lock().unwrap();
        if !Arc::ptr_eq(&ctx.mem, &self.mem) || ctx.queues.len() != 2 || self.start(&mut handle).is_err() {
            self.dispatch.failed.store(true, Ordering::Release);
            return;
        }
        // The dispatcher has no active queues until the worker has acknowledged
        // exactly the GPU features negotiated by this guest, including on reset.
        let features = ctx.features & self.ready.features & GPU_FEATURES;
        if let Err(err) = self.dispatch.set_features(features) {
            self.dispatch.failed.store(true, Ordering::Release);
            self.dispatch.worker.disconnect();
            eprintln!("guesthouse-vmm: virgl feature negotiation failed: {err}");
            return;
        }
        *self.dispatch.activation.lock().unwrap() = Some(ctx);
        self.dispatch.doorbell.wake();
    }

    fn notify_queue(&self, queue_idx: u16) {
        if queue_idx < 2 && !self.dispatch.stopping.load(Ordering::Acquire) {
            self.dispatch.doorbell.wake();
        }
    }

    fn needs_reset(&self) -> bool {
        self.dispatch.failed.load(Ordering::Acquire)
    }

    fn reset(&self) {
        let mut handle = self.thread.lock().unwrap();
        if self.dispatch.closing.load(Ordering::Acquire) {
            return;
        }
        self.stop(&mut handle);
        let reset = self
            .dispatch
            .worker
            .send(VIRGL_OP_RESET, &[])
            .and_then(|_| self.dispatch.worker.recv()?.expect(VIRGL_OP_RESET_DONE))
            .and_then(|reply| if reply.is_empty() { Ok(()) } else { Err(malformed()) });
        let restored = self.restore_hostmem();
        self.dispatch.failed.store(reset.is_err() || restored.is_err(), Ordering::Release);
        if let Err(err) = reset.and(restored) {
            self.dispatch.worker.disconnect();
            eprintln!("guesthouse-vmm: virtio-gpu reset failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests;
