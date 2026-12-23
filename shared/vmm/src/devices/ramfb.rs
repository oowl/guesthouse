// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lightweight `ramfb` (`etc/ramfb` over `fw_cfg`) boot framebuffer device for OVMF Secure Boot
//! and pre-GPU setup screens, delivering frames to `guesthouse-screen` via `guesthouse-frame-socket`.

use crate::devices::fw_cfg::FwCfg;
use crate::mem::GuestMemory;
#[cfg(unix)]
use crate::os::{EventPoller, PollEvent, WakePipe};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(not(unix))]
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Standard QEMU/OVMF `fw_cfg` path for `ramfb` configuration writes.
pub const RAMFB_FW_CFG_FILE: &str = "etc/ramfb";

/// Wire size of `RAMFBCfg` in bytes (big-endian).
pub const RAMFB_CFG_SIZE: usize = 28;

/// Maximum supported framebuffer width (8K UHD).
pub const MAX_RAMFB_WIDTH: u32 = 7680;

/// Maximum supported framebuffer height (8K UHD).
pub const MAX_RAMFB_HEIGHT: u32 = 4320;

/// Maximum accepted framebuffer byte footprint (`stride * height`).
pub const MAX_RAMFB_BYTES: usize = 128 * 1024 * 1024;

/// DRM FourCC `XR24` (`[B, G, R, X]` in little-endian memory).
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

/// DRM FourCC `AR24` (`[B, G, R, A]` in little-endian memory).
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

/// DRM FourCC `XB24` (`[R, G, B, X]` in little-endian memory).
pub const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

/// DRM FourCC `AB24` (`[R, G, B, A]` in little-endian memory).
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");

/// Guest-written `RAMFBCfg` structure (all fields encoded big-endian on the wire).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RamFbConfig {
    pub addr: u64,
    pub fourcc: u32,
    pub flags: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

impl RamFbConfig {
    /// Encode this configuration in big-endian QEMU/OVMF `etc/ramfb` wire format.
    pub fn encode(&self) -> [u8; RAMFB_CFG_SIZE] {
        let mut out = [0u8; RAMFB_CFG_SIZE];
        out[0..8].copy_from_slice(&self.addr.to_be_bytes());
        out[8..12].copy_from_slice(&self.fourcc.to_be_bytes());
        out[12..16].copy_from_slice(&self.flags.to_be_bytes());
        out[16..20].copy_from_slice(&self.width.to_be_bytes());
        out[20..24].copy_from_slice(&self.height.to_be_bytes());
        out[24..28].copy_from_slice(&self.stride.to_be_bytes());
        out
    }

    /// Decode a big-endian QEMU/OVMF `etc/ramfb` wire buffer.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != RAMFB_CFG_SIZE {
            return None;
        }
        Some(Self {
            addr: u64::from_be_bytes(bytes[0..8].try_into().ok()?),
            fourcc: u32::from_be_bytes(bytes[8..12].try_into().ok()?),
            flags: u32::from_be_bytes(bytes[12..16].try_into().ok()?),
            width: u32::from_be_bytes(bytes[16..20].try_into().ok()?),
            height: u32::from_be_bytes(bytes[20..24].try_into().ok()?),
            stride: u32::from_be_bytes(bytes[24..28].try_into().ok()?),
        })
    }
}

/// Returns `true` when `fourcc` is one of the supported 32-bpp DRM pixel formats.
pub const fn is_supported_fourcc(fourcc: u32) -> bool {
    matches!(fourcc, DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 | DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888)
}

/// Result of validating a guest-supplied [`RamFbConfig`] against guest RAM bounds.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ValidatedRamFb {
    /// `addr == 0`: guest disabled the framebuffer.
    Disabled,
    /// Valid active framebuffer layout whose entire backing range resides in `GuestMemory`.
    Active { addr: u64, fourcc: u32, width: u32, height: u32, stride: u32, byte_len: usize },
}

/// Validate a guest-written [`RamFbConfig`] against format, dimension, stride, size, and RAM bounds.
pub fn validate_config(cfg: &RamFbConfig, mem: &GuestMemory) -> Result<ValidatedRamFb, &'static str> {
    if cfg.addr == 0 {
        return Ok(ValidatedRamFb::Disabled);
    }
    if cfg.flags != 0 {
        return Err("unsupported ramfb flags");
    }
    if !is_supported_fourcc(cfg.fourcc) {
        return Err("unsupported ramfb pixel format");
    }
    if cfg.width == 0 || cfg.width > MAX_RAMFB_WIDTH {
        return Err("ramfb width out of range");
    }
    if cfg.height == 0 || cfg.height > MAX_RAMFB_HEIGHT {
        return Err("ramfb height out of range");
    }
    let min_stride = cfg.width.checked_mul(4).ok_or("ramfb row stride overflow")?;
    let stride = if cfg.stride == 0 { min_stride } else { cfg.stride };
    if stride < min_stride {
        return Err("ramfb stride smaller than row width");
    }
    if !stride.is_multiple_of(4) {
        return Err("ramfb stride is not 4-byte aligned");
    }
    let byte_len_u64 =
        u64::from(stride).checked_mul(u64::from(cfg.height)).ok_or("ramfb framebuffer size overflow")?;
    if byte_len_u64 > MAX_RAMFB_BYTES as u64 {
        return Err("ramfb framebuffer exceeds maximum size");
    }
    let byte_len = usize::try_from(byte_len_u64).map_err(|_| "ramfb framebuffer size overflows usize")?;
    if mem.checked_offset(cfg.addr, byte_len).is_none() {
        return Err("ramfb framebuffer lies outside guest RAM");
    }
    Ok(ValidatedRamFb::Active {
        addr: cfg.addr,
        fourcc: cfg.fourcc,
        width: cfg.width,
        height: cfg.height,
        stride,
        byte_len,
    })
}

/// Sink receiving dirty framebuffer snapshots captured by [`RamFb`].
pub trait RamFbFrameSink: Send + Sync {
    /// Publish a tightly packed 32-bpp framebuffer snapshot (`pixels.len() >= stride * height`).
    fn publish_frame(&self, width: u32, height: u32, stride: u32, fourcc: u32, pixels: &[u8]);

    /// Unix descriptors (listener + active viewer sockets) monitored by the quiescent `ramfb`
    /// publisher thread so incoming viewer connections, `Hello`/`Release` packets, and disconnects
    /// wake the publisher immediately without periodic polling.
    #[cfg(unix)]
    fn poll_fds(&self) -> Vec<RawFd> {
        Vec::new()
    }

    /// Each descriptor is watched for reads. The second field enables write
    /// readiness only while a nonblocking send needs to be retried.
    #[cfg(unix)]
    fn poll_interests(&self) -> Vec<(RawFd, bool)> {
        self.poll_fds().into_iter().map(|fd| (fd, false)).collect()
    }

    /// Whether at least one viewer is ready to receive frames. When `false`, the publisher parks
    /// indefinitely (`timeout = None`, 0 idle wakeups/s) even if `etc/ramfb` is configured.
    fn has_viewers(&self) -> bool {
        true
    }

    /// Non-blocking socket/session maintenance invoked on wake or socket readiness (accept pending
    /// viewers, enforce peer credentials, process `Hello`/`Release`/disconnects, and push any
    /// cached frame to newly ready viewers).
    fn service(&self) {}
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct ActiveRamFb {
    addr: u64,
    fourcc: u32,
    width: u32,
    height: u32,
    stride: u32,
    byte_len: usize,
}

impl ActiveRamFb {
    fn to_config(self) -> RamFbConfig {
        RamFbConfig {
            addr: self.addr,
            fourcc: self.fourcc,
            flags: 0,
            width: self.width,
            height: self.height,
            stride: self.stride,
        }
    }
}

struct RamFbState {
    active: Option<ActiveRamFb>,
    generation: u64,
    paused: bool,
    #[cfg(unix)]
    wake_pipe: Option<Arc<WakePipe>>,
}

struct CaptureState {
    last_generation: u64,
    last_hash: Option<u64>,
    buf: Vec<u8>,
}

/// Fast, SipHash-free 64-bit FNV-1a content hash operating on 8-byte chunks.
fn fast_hash_64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    let (chunks, tail) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        h ^= word;
        h = h.wrapping_mul(FNV_PRIME);
    }
    for &b in tail {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    // Avalanching mix so single-byte tail changes propagate across all 64 bits.
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h
}

/// QEMU-compatible `ramfb` boot framebuffer device registered on `fw_cfg` as `"etc/ramfb"`.
pub struct RamFb {
    mem: Arc<GuestMemory>,
    sink: Arc<dyn RamFbFrameSink>,
    state: Mutex<RamFbState>,
    #[cfg(not(unix))]
    wake: Condvar,
    capture: Mutex<CaptureState>,
}

impl RamFb {
    /// Install `"etc/ramfb"` on `fw_cfg` and return the shared `RamFb` controller.
    pub fn install(fw_cfg: &FwCfg, mem: Arc<GuestMemory>, sink: Arc<dyn RamFbFrameSink>) -> Arc<Self> {
        let ramfb = Arc::new(Self {
            mem,
            sink,
            state: Mutex::new(RamFbState {
                active: None,
                generation: 0,
                paused: false,
                #[cfg(unix)]
                wake_pipe: None,
            }),
            #[cfg(not(unix))]
            wake: Condvar::new(),
            capture: Mutex::new(CaptureState { last_generation: 0, last_hash: None, buf: Vec::new() }),
        });
        let weak = Arc::downgrade(&ramfb);
        fw_cfg.add_writable_file(
            RAMFB_FW_CFG_FILE,
            vec![0u8; RAMFB_CFG_SIZE],
            Arc::new(move |bytes: &[u8]| {
                if let Some(dev) = weak.upgrade() {
                    dev.apply_wire_config(bytes);
                }
            }),
        );
        ramfb
    }

    fn apply_wire_config(&self, bytes: &[u8]) {
        let Some(cfg) = RamFbConfig::decode(bytes) else {
            return;
        };
        let Ok(validated) = validate_config(&cfg, &self.mem) else {
            return;
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match validated {
            ValidatedRamFb::Disabled => {
                st.active = None;
                st.generation = st.generation.wrapping_add(1);
            }
            ValidatedRamFb::Active { addr, fourcc, width, height, stride, byte_len } => {
                st.active = Some(ActiveRamFb { addr, fourcc, width, height, stride, byte_len });
                st.generation = st.generation.wrapping_add(1);
            }
        }
        #[cfg(unix)]
        if let Some(ref wp) = st.wake_pipe {
            wp.wake();
        }
        #[cfg(not(unix))]
        self.wake.notify_all();
    }

    /// Forget the guest framebuffer. Viewers keep the last picture until firmware
    /// configures the next one.
    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active = None;
        st.generation = st.generation.wrapping_add(1);
        #[cfg(unix)]
        if let Some(ref wp) = st.wake_pipe {
            wp.wake();
        }
        #[cfg(not(unix))]
        self.wake.notify_all();
    }

    /// Return the currently active validated `ramfb` configuration, or `None` when disabled.
    pub fn current_config(&self) -> Option<RamFbConfig> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active.map(ActiveRamFb::to_config)
    }

    /// Pause or resume background frame publishing. Pausing parks the publisher thread with zero
    /// idle wakeups until resumed or stopped.
    pub fn set_paused(&self, paused: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.paused != paused {
            st.paused = paused;
            #[cfg(unix)]
            if let Some(ref wp) = st.wake_pipe {
                wp.wake();
            }
            #[cfg(not(unix))]
            self.wake.notify_all();
        }
    }

    /// Read the active guest framebuffer once, skip publishing if unchanged since the previous
    /// capture of the same configuration generation, and return `true` when a frame was published.
    pub fn capture_once(&self) -> bool {
        let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
        let (active, generation) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.active, st.generation)
        };
        let Some(fb) = active else {
            cap.last_hash = None;
            return false;
        };
        if self.mem.checked_offset(fb.addr, fb.byte_len).is_none() {
            return false;
        }
        let Some(row_bytes) = (fb.width as usize).checked_mul(4) else {
            return false;
        };
        let Some(packed_len) = row_bytes.checked_mul(fb.height as usize) else {
            return false;
        };
        if cap.buf.len() != packed_len {
            cap.buf.resize(packed_len, 0);
        }

        if fb.stride as usize == row_bytes {
            if self.mem.read_bytes(fb.addr, &mut cap.buf).is_none() {
                return false;
            }
        } else {
            let stride = u64::from(fb.stride);
            for y in 0..fb.height as usize {
                let Some(src_off) = (y as u64).checked_mul(stride) else {
                    return false;
                };
                let Some(src_gpa) = fb.addr.checked_add(src_off) else {
                    return false;
                };
                let dst_off = y * row_bytes;
                if self.mem.read_bytes(src_gpa, &mut cap.buf[dst_off..dst_off + row_bytes]).is_none() {
                    return false;
                }
            }
        }

        let hash = fast_hash_64(&cap.buf);
        if cap.last_generation == generation && cap.last_hash == Some(hash) {
            return false;
        }
        cap.last_generation = generation;
        cap.last_hash = Some(hash);
        self.sink.publish_frame(fb.width, fb.height, row_bytes as u32, fb.fourcc, &cap.buf);
        true
    }

    /// Start a quiescent background publisher thread that blocks indefinitely (0 idle wakeups/s)
    /// whenever `ramfb` is unconfigured, paused, or has no active viewers, waking immediately on
    /// `etc/ramfb` DMA writes, pause/resume, viewer connect/handshake/disconnect, or drop.
    #[cfg(unix)]
    pub fn start_publisher(self: &Arc<Self>, refresh_hz: u32) -> RamFbPublisher {
        const WAKE_TOKEN: u64 = 1;
        const SINK_TOKEN: u64 = 2;

        let hz = refresh_hz.clamp(1, 240);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(hz));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let wake_pipe = Arc::new(WakePipe::new().expect("create ramfb WakePipe"));
        let poller = EventPoller::new().expect("create ramfb EventPoller");
        poller.register(wake_pipe.read_raw(), WAKE_TOKEN, true, false).expect("register ramfb WakePipe");

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.wake_pipe = Some(Arc::clone(&wake_pipe));
        }

        let ramfb = Arc::clone(self);
        let thread_stop = Arc::clone(&stop_flag);
        let thread_wake = Arc::clone(&wake_pipe);
        let handle = thread::Builder::new()
            .name("ramfb-publisher".into())
            .spawn(move || {
                let mut events = [PollEvent::default(); 8];
                let mut registered_fds: Vec<RawFd> = Vec::new();
                let mut last_seen_gen: Option<u64> = None;
                let mut next_capture_at: Option<Instant> = None;

                loop {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }

                    // Service sink sockets first so pending viewers are accepted (with peer UID
                    // verification), `Hello`/`Release`/disconnects are handled, and cached static
                    // frames are pushed immediately to newly greeted viewers.
                    ramfb.sink.service();

                    // Drain wake pipe with SeqCst before inspecting state so any concurrent
                    // reconfiguration, pause/resume, or stop writes a fresh wake byte.
                    thread_wake.drain();
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }

                    let (is_active, is_paused, cur_gen) = {
                        let st = ramfb.state.lock().unwrap_or_else(|e| e.into_inner());
                        (st.active.is_some(), st.paused, st.generation)
                    };
                    let has_viewers = ramfb.sink.has_viewers();

                    let timeout = if is_active && !is_paused && has_viewers {
                        let now = Instant::now();
                        let due = last_seen_gen != Some(cur_gen)
                            || next_capture_at.is_none_or(|deadline| now >= deadline);
                        if due {
                            last_seen_gen = Some(cur_gen);
                            ramfb.capture_once();
                            if !ramfb.sink.has_viewers() {
                                next_capture_at = None;
                                None
                            } else {
                                next_capture_at = Some(Instant::now() + period);
                                Some(period)
                            }
                        } else {
                            let deadline = next_capture_at.expect("deadline set when not due");
                            Some(deadline.saturating_duration_since(now))
                        }
                    } else {
                        next_capture_at = None;
                        None
                    };

                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }

                    // Both servicing and capture can change write interest.
                    // Keep Release notifications armed even when capture is parked.
                    let desired = ramfb.sink.poll_interests();
                    sync_poll_fds(&poller, &mut registered_fds, &desired, SINK_TOKEN);
                    match poller.wait(&mut events, timeout) {
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn ramfb-publisher thread");

        RamFbPublisher { ramfb: Arc::clone(self), stop_flag, wake_pipe, thread: Some(handle) }
    }

    /// Start a quiescent background publisher thread that parks on a `Condvar` (0 idle wakeups/s)
    /// whenever `ramfb` is unconfigured or paused, waking immediately on reconfiguration, resume,
    /// or drop.
    #[cfg(not(unix))]
    pub fn start_publisher(self: &Arc<Self>, refresh_hz: u32) -> RamFbPublisher {
        let hz = refresh_hz.clamp(1, 240);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(hz));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ramfb = Arc::clone(self);
        let thread_stop = Arc::clone(&stop_flag);
        let handle = thread::Builder::new()
            .name("ramfb-publisher".into())
            .spawn(move || {
                loop {
                    let seen_gen = {
                        let mut st = ramfb.state.lock().unwrap_or_else(|e| e.into_inner());
                        while !thread_stop.load(Ordering::Acquire)
                            && (st.paused || st.active.is_none() || !ramfb.sink.has_viewers())
                        {
                            st = ramfb.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        st.generation
                    };

                    ramfb.sink.service();
                    ramfb.capture_once();

                    let deadline = Instant::now() + period;
                    let mut st = ramfb.state.lock().unwrap_or_else(|e| e.into_inner());
                    while !thread_stop.load(Ordering::Acquire)
                        && !st.paused
                        && st.active.is_some()
                        && ramfb.sink.has_viewers()
                        && st.generation == seen_gen
                    {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let (guard, timeout) =
                            ramfb.wake.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner());
                        st = guard;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                }
            })
            .expect("spawn ramfb-publisher thread");

        RamFbPublisher { ramfb: Arc::clone(self), stop_flag, thread: Some(handle) }
    }
}

#[cfg(unix)]
fn sync_poll_fds(poller: &EventPoller, registered: &mut Vec<RawFd>, desired: &[(RawFd, bool)], token: u64) {
    for &old_fd in registered.iter() {
        if !desired.iter().any(|&(fd, _)| fd == old_fd) {
            let _ = poller.deregister(old_fd);
        }
    }
    for &(fd, writable) in desired {
        if registered.contains(&fd) {
            // Re-register if the kernel removed an old file description after close+reuse of `fd`.
            if poller.modify(fd, token, true, writable).is_err() {
                let _ = poller.register(fd, token, true, writable);
            }
        } else {
            let _ = poller.register(fd, token, true, writable);
        }
    }
    registered.clear();
    registered.extend(desired.iter().map(|&(fd, _)| fd));
}

/// Handle controlling the quiescent background [`RamFb`] publisher thread. Stops cleanly on drop.
pub struct RamFbPublisher {
    ramfb: Arc<RamFb>,
    stop_flag: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_pipe: Arc<WakePipe>,
    thread: Option<JoinHandle<()>>,
}

impl RamFbPublisher {
    /// Pause or resume publishing. Parked threads incur zero idle wakeups.
    pub fn set_paused(&self, paused: bool) {
        self.ramfb.set_paused(paused);
    }

    /// Stop the publisher thread immediately and wait for it to exit.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        {
            // Serialize with the worker's wait-predicate check to prevent lost wakeups.
            let _guard = self.ramfb.state.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(unix)]
            self.wake_pipe.force_wake();
            #[cfg(not(unix))]
            self.ramfb.wake.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        #[cfg(unix)]
        {
            let mut st = self.ramfb.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.wake_pipe.as_ref().is_some_and(|wp| Arc::ptr_eq(wp, &self.wake_pipe)) {
                st.wake_pipe = None;
            }
        }
    }
}

impl Drop for RamFbPublisher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "linux")]
mod linux_sink;

#[cfg(target_os = "linux")]
pub use linux_sink::FrameSocketRamFbSink;

#[cfg(test)]
mod tests;
