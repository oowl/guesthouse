// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lock-free PCM ring conversion, real-time render state, and pacing helpers.

use super::mic::MicIngest;
use crate::HostCallbacks;
use crate::shm::{PipePair, ShmRegion, shm_read_bytes, shm_write_bytes, shm_zero_bytes};
use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_CAPTURE_RING_CAP, KOSM_AUDIO_CAPTURE_RING_OFF, KOSM_AUDIO_DEFAULT_PERIOD_FRAMES,
    KOSM_AUDIO_FMT_F32_LE, KOSM_AUDIO_HDR_OFF, KOSM_AUDIO_MAX_VOLUME, KOSM_AUDIO_PLAYBACK_RING_CAP,
    KOSM_AUDIO_PLAYBACK_RING_OFF, KOSM_AUDIO_RING_DATA_OFF, KOSM_BUS_BAR4_AUDIO_SIZE,
    KOSM_BUS_MSIX_AUDIO_CAPTURE, KOSM_BUS_MSIX_AUDIO_PLAYBACK, KOSM_BUS_PAGE_SIZE,
    KOSM_BUS_RING_F_IRQ_COALESCE, KOSM_BUS_RING_MAGIC, KOSM_BUS_RING_VERSION, KOSM_BUS_SVC_AUDIO,
    KOSM_IRQ_ALWAYS, KOSM_STREAM_RING_ENTRY_SIZE, KosmAudioHeader, KosmRingHdr, RingGeometry,
    doorbell_offset, irq_try_fire,
};
use std::io;
use std::mem::{align_of, size_of};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub(super) const MIN_AUDIO_RATE: u32 = 8_000;
pub(super) const MAX_AUDIO_RATE: u32 = 192_000;
pub(super) const MIN_AUDIO_PERIOD_FRAMES: u32 = 64;
pub(super) const MAX_AUDIO_PERIOD_FRAMES: u32 = 16_384;
const PCM_CHUNK_BYTES: usize = 4096;
const CAPTURE_CHUNK_FRAMES: usize = 512;

/// Self-contained `MAP_SHARED` mapping of a received SHM descriptor used by
/// `AudioHelperServer` without modifying `crate::shm`.
pub(super) struct MappedAudioShm {
    _fd: OwnedFd,
    base: NonNull<u8>,
    size: usize,
}

// SAFETY: `MappedAudioShm` owns its mapping and descriptor; concurrent guest/host access to
// mapped headers and ring buffers uses atomic operations.
unsafe impl Send for MappedAudioShm {}
unsafe impl Sync for MappedAudioShm {}

impl MappedAudioShm {
    pub(super) fn from_owned_fd(fd: OwnedFd, size: usize) -> io::Result<Self> {
        let page = KOSM_BUS_PAGE_SIZE as usize;
        if size == 0 || !size.is_multiple_of(page) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "audio SHM size must be non-zero and 16 KiB aligned",
            ));
        }
        // SAFETY: `fd` has been validated as a SHM descriptor of exact `size` bytes.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let base = NonNull::new(ptr.cast::<u8>()).ok_or_else(|| {
            // SAFETY: `ptr` was returned by `mmap`.
            unsafe { libc::munmap(ptr, size) };
            io::Error::other("mmap returned null")
        })?;
        Ok(Self { _fd: fd, base, size })
    }

    #[inline]
    fn ptr_at(&self, offset: usize, len: usize) -> Option<*mut u8> {
        let end = offset.checked_add(len)?;
        if end > self.size {
            return None;
        }
        // SAFETY: `offset <= end <= self.size` within the mapped region.
        Some(unsafe { self.base.as_ptr().add(offset) })
    }

    #[inline]
    fn audio_header(&self) -> &KosmAudioHeader {
        let ptr = self
            .ptr_at(KOSM_AUDIO_HDR_OFF as usize, size_of::<KosmAudioHeader>())
            .expect("MappedAudioShm smaller than KosmAudioHeader");
        // SAFETY: `self.base` is page-aligned, mapped for `&self`, and fields are atomics.
        unsafe { &*ptr.cast::<KosmAudioHeader>() }
    }

    #[inline]
    fn ring_hdr_at(&self, offset: usize) -> &KosmRingHdr {
        assert!(offset.is_multiple_of(align_of::<KosmRingHdr>()));
        let ptr = self
            .ptr_at(offset, size_of::<KosmRingHdr>())
            .expect("KosmRingHdr offset out of MappedAudioShm bounds");
        // SAFETY: `self.base` is page-aligned, `offset` is 8-byte aligned, fields are atomics.
        unsafe { &*ptr.cast::<KosmRingHdr>() }
    }
}

impl Drop for MappedAudioShm {
    fn drop(&mut self) {
        // SAFETY: `self.base` and `self.size` were returned by `mmap`.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.size) };
    }
}

/// Shared-memory backing used by `PlaybackRenderState` and `ManagerRuntime` in both
/// in-process (`Region`) and out-of-process helper (`Mapped`) modes.
#[derive(Clone)]
pub(super) enum AudioShm {
    Region(Arc<ShmRegion>),
    Mapped(Arc<MappedAudioShm>),
}

impl AudioShm {
    #[inline]
    pub(super) fn ptr_at(&self, offset: usize, len: usize) -> Option<*mut u8> {
        match self {
            Self::Region(r) => r.ptr_at(offset, len),
            Self::Mapped(m) => m.ptr_at(offset, len),
        }
    }

    #[inline]
    pub(super) fn audio_header(&self) -> &KosmAudioHeader {
        match self {
            Self::Region(r) => r.audio_header(),
            Self::Mapped(m) => m.audio_header(),
        }
    }

    #[inline]
    pub(super) fn ring_hdr_at(&self, offset: usize) -> &KosmRingHdr {
        match self {
            Self::Region(r) => r.ring_hdr_at(offset),
            Self::Mapped(m) => m.ring_hdr_at(offset),
        }
    }
}

#[inline]
pub(super) fn clamp_audio_rate(raw: u32, fallback: u32) -> u32 {
    let base = if raw == 0 { fallback } else { raw };
    base.clamp(MIN_AUDIO_RATE, MAX_AUDIO_RATE)
}

#[inline]
pub(super) fn clamp_audio_period(raw: u32) -> u32 {
    if raw == 0 {
        KOSM_AUDIO_DEFAULT_PERIOD_FRAMES
    } else {
        raw.clamp(MIN_AUDIO_PERIOD_FRAMES, MAX_AUDIO_PERIOD_FRAMES)
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::c_int;
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub(super) struct MonotonicClock {
    numer: u64,
    denom: u64,
}

#[cfg(target_os = "macos")]
impl MonotonicClock {
    pub(super) fn new() -> Self {
        let mut tb = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: `tb` is a valid mutable `MachTimebaseInfo` struct.
        let rc = unsafe { mach_timebase_info(&mut tb) };
        if rc == 0 && tb.numer > 0 && tb.denom > 0 {
            Self { numer: u64::from(tb.numer), denom: u64::from(tb.denom) }
        } else {
            Self { numer: 1, denom: 1 }
        }
    }

    /// Lock-free, zero-syscall monotonic nanoseconds safe on the CoreAudio RT thread.
    #[inline]
    pub(super) fn now_ns(&self) -> u64 {
        // SAFETY: `mach_absolute_time` is a lock-free userspace counter read on macOS.
        let ticks = unsafe { mach_absolute_time() };
        ((u128::from(ticks) * u128::from(self.numer)) / u128::from(self.denom)) as u64
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) struct MonotonicClock;

#[cfg(target_os = "linux")]
impl MonotonicClock {
    pub(super) fn new() -> Self {
        Self
    }

    pub(super) fn now_ns(&self) -> u64 {
        crate::shm::monotonic_ns()
    }
}

pub(super) struct PlaybackRenderState {
    pub(super) shm: AudioShm,
    pub(super) callbacks: Arc<HostCallbacks>,
    pub(super) pb_irq_pipe: Arc<PipePair>,
    clock: MonotonicClock,
    pub(super) channels: u32,
    pub(super) sample_rate: u32,
    // Host-private authoritative mixer state (mirrored one-way to BAR 4 header).
    pub(super) mixer_volume: AtomicU32,
    pub(super) mixer_muted: AtomicBool,
    // Host-private authoritative playback ring consumer state (never reloaded from SHM).
    pub(super) pb_tail: AtomicU64,
    pub(super) pb_frames_consumed: AtomicU64,
    pub(super) pb_underruns: AtomicU64,
    pub(super) pb_cons_batches: AtomicU64,
    pub(super) pb_cons_irqs: AtomicU64,
    pub(super) pb_irq_pending: AtomicBool,
    pub(super) last_audio_ns: AtomicU64,
    pub(super) frames_since_irq: AtomicU64,
    pub(super) vm_paused: AtomicBool,
    pub(super) reset_requested: AtomicBool,
}

impl PlaybackRenderState {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        shm: AudioShm,
        callbacks: Arc<HostCallbacks>,
        pb_irq_pipe: Arc<PipePair>,
        clock: MonotonicClock,
        sample_rate: u32,
        channels: u32,
        initial_volume: u8,
        initial_muted: bool,
    ) -> Self {
        Self {
            shm,
            callbacks,
            pb_irq_pipe,
            clock,
            channels,
            sample_rate,
            mixer_volume: AtomicU32::new(u32::from(initial_volume)),
            mixer_muted: AtomicBool::new(initial_muted),
            pb_tail: AtomicU64::new(0),
            pb_frames_consumed: AtomicU64::new(0),
            pb_underruns: AtomicU64::new(0),
            pb_cons_batches: AtomicU64::new(0),
            pb_cons_irqs: AtomicU64::new(0),
            pb_irq_pending: AtomicBool::new(false),
            last_audio_ns: AtomicU64::new(0),
            frames_since_irq: AtomicU64::new(0),
            vm_paused: AtomicBool::new(false),
            reset_requested: AtomicBool::new(false),
        }
    }

    #[inline]
    pub(super) fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    /// Signals `kosm-audio-mgr` to raise `KOSM_BUS_MSIX_AUDIO_PLAYBACK` off the RT thread.
    #[inline]
    pub(super) fn notify_playback_irq_async(&self) {
        if !self.pb_irq_pending.swap(true, Ordering::AcqRel) {
            self.pb_irq_pipe.kick();
        }
    }

    #[inline]
    pub(super) fn take_playback_irq_pending(&self) -> bool {
        self.pb_irq_pending.swap(false, Ordering::AcqRel)
    }

    #[cfg(test)]
    pub(super) fn set_playback_tail_for_test(&self, tail: u64) {
        self.pb_tail.store(tail, Ordering::Release);
    }
}

/// Host-private authoritative state for the capture ring (host producer -> guest consumer).
#[derive(Default)]
pub(super) struct CaptureRingState {
    pub(super) head: u64,
    pub(super) frames_produced: u64,
    pub(super) overruns: u64,
    pub(super) cons_irqs: u64,
    pub(super) frames_since_irq: u64,
}

pub(super) struct PacingClock {
    last_ns: u64,
    frac_ns: u128,
}

impl PacingClock {
    pub(super) fn new(now_ns: u64) -> Self {
        Self { last_ns: now_ns, frac_ns: 0 }
    }

    pub(super) fn reset(&mut self, now_ns: u64) {
        self.last_ns = now_ns;
        self.frac_ns = 0;
    }

    pub(super) fn take_frames(&mut self, now_ns: u64, sample_rate: u32) -> usize {
        let elapsed_ns = u128::from(now_ns.saturating_sub(self.last_ns));
        self.last_ns = now_ns;
        let scaled = elapsed_ns * u128::from(sample_rate) + self.frac_ns;
        let frames = (scaled / 1_000_000_000u128) as usize;
        self.frac_ns = scaled % 1_000_000_000u128;
        frames
    }
}

/// Renders interleaved Float32 audio from the BAR 4 playback ring into `out`,
/// raising playback MSI-X inline (safe for `SoftwareSink` on `kosm-audio-mgr` and tests).
pub(super) fn render_playback_frames(state: &PlaybackRenderState, out: &mut [f32]) -> bool {
    render_playback_frames_inner(state, out, false)
}

/// Real-time variant invoked from the CoreAudio HAL render callback: offloads
/// playback MSI-X delivery to `kosm-audio-mgr` so the RT thread never traps into HVF GIC.
#[cfg(any(test, target_os = "macos"))]
pub(super) fn render_playback_frames_rt(state: &PlaybackRenderState, out: &mut [f32]) -> bool {
    render_playback_frames_inner(state, out, true)
}

/// Renders interleaved Float32 audio from the BAR 4 playback ring into `out`.
///
/// Returns `true` when the rendered output buffer is all zeros (silence).
/// Completely lock-free, allocation-free, and panic-free.
fn render_playback_frames_inner(state: &PlaybackRenderState, out: &mut [f32], offload_irq: bool) -> bool {
    let out_ch = state.channels.max(1) as usize;
    let frames_needed = out.len() / out_ch;
    if frames_needed == 0 {
        return true;
    }

    if state.vm_paused.load(Ordering::Acquire) {
        out.fill(0.0);
        return true;
    }

    let hdr = state.shm.audio_header();
    let ring = state.shm.ring_hdr_at(KOSM_AUDIO_PLAYBACK_RING_OFF as usize);
    let cap = KOSM_AUDIO_PLAYBACK_RING_CAP as usize;
    let mask = cap - 1;
    let data_off = KOSM_AUDIO_PLAYBACK_RING_OFF as usize + KOSM_AUDIO_RING_DATA_OFF as usize;
    let Some(data_ptr) = state.shm.ptr_at(data_off, cap) else {
        out.fill(0.0);
        return true;
    };

    // Enforce host-private mixer state exclusively (guest writes to BAR 4 are ignored).
    let vol = state.mixer_volume.load(Ordering::Acquire).min(KOSM_AUDIO_MAX_VOLUME);
    let muted = state.mixer_muted.load(Ordering::Acquire) || vol == 0;
    let gain: f32 = if muted { 0.0 } else { (vol as f32) / (KOSM_AUDIO_MAX_VOLUME as f32) };

    let active = hdr.playback_active.load(Ordering::Acquire) != 0;
    let fmt = hdr.playback_format.load(Ordering::Acquire);
    let raw_guest_ch = usize::from(hdr.playback_channels.load(Ordering::Acquire));
    let guest_ch = if raw_guest_ch == 1 || raw_guest_ch == 2 { raw_guest_ch } else { out_ch };
    let is_f32 = fmt == KOSM_AUDIO_FMT_F32_LE;
    let sample_bytes = if is_f32 { 4usize } else { 2usize };
    let bytes_per_frame = sample_bytes * guest_ch;

    // Use host-private playback tail instead of reloading `ring.tail` from guest-writable SHM.
    let tail = state.pb_tail.load(Ordering::Relaxed);
    let head = ring.head.load(Ordering::Acquire);
    let avail = head.wrapping_sub(tail);

    if avail > cap as u64 {
        // Reject untrusted out-of-bounds ring indices without panicking.
        state.pb_tail.store(head, Ordering::Release);
        ring.tail.store(head, Ordering::Release);
        out.fill(0.0);
        return true;
    }

    let avail_frames = (avail as usize) / bytes_per_frame;
    let frames_to_read = avail_frames.min(frames_needed);
    let bytes_to_read = frames_to_read * bytes_per_frame;

    let mut source_has_nonzero = false;
    let mut output_has_nonzero = false;
    let data_const = data_ptr as *const u8;
    let mut pos = (tail as usize) & mask;
    let mut pcm_buf = [0u8; PCM_CHUNK_BYTES];
    let max_frames_per_chunk = PCM_CHUNK_BYTES / bytes_per_frame;
    let mut frames_done = 0usize;

    while frames_done < frames_to_read {
        let chunk_frames = (frames_to_read - frames_done).min(max_frames_per_chunk);
        let chunk_bytes = chunk_frames * bytes_per_frame;
        let first = chunk_bytes.min(cap - pos);
        let second = chunk_bytes - first;

        // SAFETY: `pos + first <= cap` and `second <= cap` inside the mapped playback ring.
        unsafe {
            shm_read_bytes(data_const.add(pos), &mut pcm_buf[..first]);
            if second > 0 {
                shm_read_bytes(data_const, &mut pcm_buf[first..chunk_bytes]);
            }
        }
        pos = pos.wrapping_add(chunk_bytes) & mask;

        let chunk = &pcm_buf[..chunk_bytes];
        for local_idx in 0..chunk_frames {
            let off = local_idx * bytes_per_frame;
            let (s_left, s_right) = if is_f32 {
                let raw0 = f32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
                let clamped0 = if raw0.is_finite() { raw0.clamp(-1.0, 1.0) } else { 0.0 };
                if clamped0 != 0.0 {
                    source_has_nonzero = true;
                }
                let left = if muted { 0.0 } else { clamped0 * gain };

                let right = if guest_ch == 2 {
                    let raw1 =
                        f32::from_le_bytes([chunk[off + 4], chunk[off + 5], chunk[off + 6], chunk[off + 7]]);
                    let clamped1 = if raw1.is_finite() { raw1.clamp(-1.0, 1.0) } else { 0.0 };
                    if clamped1 != 0.0 {
                        source_has_nonzero = true;
                    }
                    if muted { 0.0 } else { clamped1 * gain }
                } else {
                    left
                };
                (left, right)
            } else {
                let raw0 = i16::from_le_bytes([chunk[off], chunk[off + 1]]);
                if raw0 != 0 {
                    source_has_nonzero = true;
                }
                let left = if muted { 0.0 } else { (f32::from(raw0) / 32768.0_f32) * gain };

                let right = if guest_ch == 2 {
                    let raw1 = i16::from_le_bytes([chunk[off + 2], chunk[off + 3]]);
                    if raw1 != 0 {
                        source_has_nonzero = true;
                    }
                    if muted { 0.0 } else { (f32::from(raw1) / 32768.0_f32) * gain }
                } else {
                    left
                };
                (left, right)
            };

            let base = (frames_done + local_idx) * out_ch;
            if out_ch == 2 {
                if let Some(slot) = out.get_mut(base..base + 2) {
                    slot[0] = s_left;
                    slot[1] = s_right;
                }
                if s_left != 0.0 || s_right != 0.0 {
                    output_has_nonzero = true;
                }
            } else {
                let mono = if guest_ch == 2 { (s_left + s_right) * 0.5_f32 } else { s_left };
                if let Some(slot) = out.get_mut(base) {
                    *slot = mono;
                }
                if mono != 0.0 {
                    output_has_nonzero = true;
                }
            }
        }
        frames_done += chunk_frames;
    }

    // Zero-fill remainder on underrun or trailing drain.
    let filled_samples = frames_to_read * out_ch;
    if filled_samples < out.len() {
        out[filled_samples..].fill(0.0);
    }

    if frames_to_read < frames_needed && active {
        let underruns = state.pb_underruns.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        hdr.playback_underruns.store(underruns, Ordering::Relaxed);
    }

    if frames_to_read > 0 {
        let new_tail = tail.wrapping_add(bytes_to_read as u64);
        state.pb_tail.store(new_tail, Ordering::Release);
        ring.tail.store(new_tail, Ordering::Release);
        let batches = state.pb_cons_batches.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        ring.cons_batches.store(batches, Ordering::Relaxed);
        let consumed = state
            .pb_frames_consumed
            .fetch_add(frames_to_read as u64, Ordering::Relaxed)
            .wrapping_add(frames_to_read as u64);
        hdr.playback_frames_consumed.store(consumed, Ordering::Release);

        // Refresh activity timestamp when real PCM audio was consumed or guest playback is active.
        // All-zero PCM with `playback_active == 0` intentionally does NOT extend the 500 ms timer.
        if source_has_nonzero || active {
            state.last_audio_ns.store(state.now_ns(), Ordering::Release);
        }

        let period = u64::from(clamp_audio_period(hdr.playback_period_frames.load(Ordering::Acquire)));
        let prev_since = state.frames_since_irq.fetch_add(frames_to_read as u64, Ordering::Relaxed);
        let new_since = prev_since.saturating_add(frames_to_read as u64);
        let drained_to_empty = avail_frames == frames_to_read;

        if new_since >= period || drained_to_empty {
            let next_since = if new_since >= period { new_since % period } else { 0 };
            state.frames_since_irq.store(next_since, Ordering::Relaxed);
            if irq_try_fire(&ring.irq_state) {
                let irqs = state.pb_cons_irqs.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                ring.cons_irqs.store(irqs, Ordering::Relaxed);
                if offload_irq {
                    state.notify_playback_irq_async();
                } else {
                    state.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_AUDIO_PLAYBACK));
                }
            }
        }
    }

    !output_has_nonzero
}

/// Produces capture PCM frames into the BAR 4 capture ring at exact sample-rate cadence.
///
/// Security gate (host authority over microphone capture):
/// Real microphone PCM is written ONLY when ALL THREE hold:
/// 1. `enable_capture == true` (host config),
/// 2. `mic` is `Some` and `mic.is_host_connected() == true` (authenticated host viewer holds
///    `mic.sock` open), AND
/// 3. guest set `hdr.capture_active == 1`.
///
/// Whenever any condition is false — or when `mic` underruns — exact `+0` silence is emitted
/// so guest ALSA/WASAPI capture never stalls while leaking zero microphone audio.
pub(super) fn produce_capture_frames(
    shm: &AudioShm,
    callbacks: &HostCallbacks,
    frames_to_write: usize,
    cap_state: &mut CaptureRingState,
    default_channels: u32,
    enable_capture: bool,
    mut mic: Option<&mut MicIngest>,
) {
    if frames_to_write == 0 {
        return;
    }

    let hdr = shm.audio_header();
    let ring = shm.ring_hdr_at(KOSM_AUDIO_CAPTURE_RING_OFF as usize);
    let cap = KOSM_AUDIO_CAPTURE_RING_CAP as usize;
    let mask = cap - 1;
    let data_off = KOSM_AUDIO_CAPTURE_RING_OFF as usize + KOSM_AUDIO_RING_DATA_OFF as usize;
    let Some(data_ptr) = shm.ptr_at(data_off, cap) else {
        return;
    };

    let fmt = hdr.capture_format.load(Ordering::Acquire);
    let is_f32 = fmt == KOSM_AUDIO_FMT_F32_LE;
    let raw_ch = usize::from(hdr.capture_channels.load(Ordering::Acquire));
    let ch = if raw_ch == 1 || raw_ch == 2 { raw_ch } else { default_channels.max(1) as usize };
    let sample_bytes = if is_f32 { 4usize } else { 2usize };
    let bytes_per_frame = sample_bytes * ch;

    // Use host-private capture head instead of reloading `ring.head` from guest-writable SHM.
    let head = cap_state.head;
    let tail = ring.tail.load(Ordering::Acquire);
    let used = head.wrapping_sub(tail);
    if used > cap as u64 {
        return;
    }

    let free_bytes = cap - used as usize;
    let free_frames = free_bytes / bytes_per_frame;
    let frames = frames_to_write.min(free_frames);
    if frames < frames_to_write {
        cap_state.overruns = cap_state.overruns.wrapping_add(1);
        hdr.capture_overruns.store(cap_state.overruns, Ordering::Relaxed);
    }
    if frames == 0 {
        return;
    }

    let guest_active = hdr.capture_active.load(Ordering::Acquire) != 0;
    let host_mic_allowed =
        enable_capture && guest_active && mic.as_ref().is_some_and(|m| m.is_host_connected());

    let bytes = frames * bytes_per_frame;
    let mut pos = (head as usize) & mask;

    if !host_mic_allowed {
        let first = bytes.min(cap - pos);
        let second = bytes - first;
        // SAFETY: `pos + first <= cap` and `second <= cap` inside the mapped capture PCM buffer.
        unsafe {
            shm_zero_bytes(data_ptr.add(pos), first);
            if second > 0 {
                shm_zero_bytes(data_ptr, second);
            }
        }
    } else {
        let mut mono_buf = [0i16; CAPTURE_CHUNK_FRAMES];
        let mut out_buf = [0u8; CAPTURE_CHUNK_FRAMES * 8];
        let mut remaining = frames;

        while remaining > 0 {
            let chunk_frames = remaining.min(CAPTURE_CHUNK_FRAMES);
            let popped = mic.as_mut().map_or(0, |m| m.pop_mono_s16(&mut mono_buf[..chunk_frames]));
            if popped < chunk_frames {
                mono_buf[popped..chunk_frames].fill(0);
            }

            let chunk_bytes = chunk_frames * bytes_per_frame;
            if is_f32 {
                if ch == 2 {
                    for (i, &s) in mono_buf[..chunk_frames].iter().enumerate() {
                        let sample_bytes = (f32::from(s) / 32768.0_f32).to_le_bytes();
                        let off = i * 8;
                        out_buf[off..off + 4].copy_from_slice(&sample_bytes);
                        out_buf[off + 4..off + 8].copy_from_slice(&sample_bytes);
                    }
                } else {
                    for (i, &s) in mono_buf[..chunk_frames].iter().enumerate() {
                        let sample_bytes = (f32::from(s) / 32768.0_f32).to_le_bytes();
                        let off = i * 4;
                        out_buf[off..off + 4].copy_from_slice(&sample_bytes);
                    }
                }
            } else if ch == 2 {
                for (i, &s) in mono_buf[..chunk_frames].iter().enumerate() {
                    let sample_bytes = s.to_le_bytes();
                    let off = i * 4;
                    out_buf[off..off + 2].copy_from_slice(&sample_bytes);
                    out_buf[off + 2..off + 4].copy_from_slice(&sample_bytes);
                }
            } else {
                for (i, &s) in mono_buf[..chunk_frames].iter().enumerate() {
                    let sample_bytes = s.to_le_bytes();
                    let off = i * 2;
                    out_buf[off..off + 2].copy_from_slice(&sample_bytes);
                }
            }

            let first = chunk_bytes.min(cap - pos);
            let second = chunk_bytes - first;
            // SAFETY: `pos + first <= cap` and `second <= cap` inside the mapped capture buffer.
            unsafe {
                shm_write_bytes(data_ptr.add(pos), &out_buf[..first]);
                if second > 0 {
                    shm_write_bytes(data_ptr, &out_buf[first..chunk_bytes]);
                }
            }
            pos = pos.wrapping_add(chunk_bytes) & mask;
            remaining -= chunk_frames;
        }
    }

    cap_state.head = head.wrapping_add(bytes as u64);
    ring.head.store(cap_state.head, Ordering::Release);
    cap_state.frames_produced = cap_state.frames_produced.wrapping_add(frames as u64);
    hdr.capture_frames_produced.store(cap_state.frames_produced, Ordering::Release);

    let period = u64::from(clamp_audio_period(hdr.capture_period_frames.load(Ordering::Acquire)));
    cap_state.frames_since_irq = cap_state.frames_since_irq.saturating_add(frames as u64);
    if cap_state.frames_since_irq >= period {
        cap_state.frames_since_irq %= period;
        if irq_try_fire(&ring.irq_state) {
            cap_state.cons_irqs = cap_state.cons_irqs.wrapping_add(1);
            ring.cons_irqs.store(cap_state.cons_irqs, Ordering::Relaxed);
            callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_AUDIO_CAPTURE));
        }
    }
}

#[inline]
pub(super) fn playback_ring_unread_bytes(state: &PlaybackRenderState) -> u64 {
    let ring = state.shm.ring_hdr_at(KOSM_AUDIO_PLAYBACK_RING_OFF as usize);
    let head = ring.head.load(Ordering::Acquire);
    let tail = state.pb_tail.load(Ordering::Acquire);
    let avail = head.wrapping_sub(tail);
    if avail <= u64::from(KOSM_AUDIO_PLAYBACK_RING_CAP) { avail } else { 0 }
}

pub(super) fn init_audio_ring(
    hdr: &KosmRingHdr,
    queue_id: u32,
    cap: u32,
    region_size: u32,
    direction_flag: u32,
    msix_vector: u16,
) {
    let geom = RingGeometry {
        magic: KOSM_BUS_RING_MAGIC,
        version: KOSM_BUS_RING_VERSION,
        service_id: KOSM_BUS_SVC_AUDIO,
        queue_id,
        capacity: cap,
        entry_size: KOSM_STREAM_RING_ENTRY_SIZE,
        desc_offset: 0,
        data_offset: KOSM_AUDIO_RING_DATA_OFF,
        data_size: cap,
        flags: KOSM_BUS_RING_F_IRQ_COALESCE | direction_flag,
        msix_vector: u32::from(msix_vector),
        doorbell_offset: doorbell_offset(KOSM_BUS_SVC_AUDIO, queue_id).expect("audio doorbell offset"),
        region_size: u64::from(region_size),
    };
    debug_assert_eq!(geom.validate_byte_stream_in_slice(KOSM_BUS_BAR4_AUDIO_SIZE), Ok(()));

    hdr.head.store(0, Ordering::Relaxed);
    hdr.prod_sleeping.store(0, Ordering::Relaxed);
    hdr.prod_epoch.store(0, Ordering::Relaxed);
    hdr.prod_kicks.store(0, Ordering::Relaxed);
    hdr.prod_full.store(0, Ordering::Relaxed);

    hdr.tail.store(0, Ordering::Relaxed);
    hdr.cons_sleeping.store(1, Ordering::Relaxed);
    hdr.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Relaxed);
    hdr.epoch.store(1, Ordering::Relaxed);
    hdr.cons_flags.store(0, Ordering::Relaxed);
    hdr.cons_irqs.store(0, Ordering::Relaxed);
    hdr.cons_batches.store(0, Ordering::Relaxed);

    hdr.publish_geometry(&geom);
}
