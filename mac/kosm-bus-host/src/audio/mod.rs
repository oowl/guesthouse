// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Service 6 (`KOSM_BUS_SVC_AUDIO`): On-demand PCM playback and capture.
//!
//! - Linux uses a paced software sink for playback.
//! - macOS uses CoreAudio `AudioUnit` (`kAudioUnitType_Output` /
//!   `kAudioUnitSubType_DefaultOutput`) reading interleaved `S16_LE` or `F32_LE`
//!   PCM directly from the BAR 4 Write-Back shared-memory playback ring.
//! - Real-time render callback performs zero locks, zero heap allocations, and
//!   zero blocking syscalls while applying lock-free atomic mixer gain/mute.
//! - Playback stops after 500 ms of silence or an empty ring. The idle manager
//!   waits indefinitely for a doorbell, microphone activity, or a control request.
//! - Host-gated microphone capture via `<run_dir>/mic.sock` delivers real PCM
//!   only when capture is enabled, an authenticated same-UID host viewer holds
//!   `mic.sock` open, and guest `capture_active == 1`; otherwise emits exact `+0`
//!   silence.
//! - Supports out-of-process execution via [`AudioService::start_with_helper`]
//!   and [`helper::AudioHelperServer`] so `guesthouse-vmm` needs zero CoreAudio
//!   Mach lookups and zero `mic.sock` binds inside strict Seatbelt.

#[cfg(target_os = "macos")]
mod coreaudio;
pub mod helper;
mod helper_client;
mod helper_proto;
#[cfg(test)]
mod helper_tests;
mod manager;
mod mic;
#[cfg(target_os = "macos")]
mod peer_identity;
#[cfg(target_os = "linux")]
mod peer_identity {
    pub(super) fn verify_mic_peer(fd: std::os::fd::RawFd, uid: libc::uid_t) -> std::io::Result<()> {
        crate::shm::verify_peer_uid(fd, uid).map(|_| ())
    }
}
mod render;
#[cfg(test)]
mod tests;

use self::helper_client::AudioHelperClient;
use self::manager::{
    BackendPreference, ControlSync, ManagerRuntime, SILENCE_TIMEOUT_NS, TAG_CTRL, TAG_DB_CAPTURE,
    TAG_DB_PLAYBACK, TAG_MIC_LISTENER, TAG_PB_IRQ, TAG_STOP, audio_manager_loop,
};
use self::mic::MicIngest;
use self::render::{AudioShm, MonotonicClock, PlaybackRenderState, clamp_audio_rate, init_audio_ring};
use crate::os_poll::Poller;
use crate::shm::{Doorbell, PipePair, ShmRegion};
use crate::worker::ServiceWorker;
use crate::{AudioConfig, HostCallbacks};
use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_CAP_CAPTURE, KOSM_AUDIO_CAP_FMT_F32_LE, KOSM_AUDIO_CAP_FMT_S16_LE, KOSM_AUDIO_CAP_PLAYBACK,
    KOSM_AUDIO_CAPTURE_REGION_SIZE, KOSM_AUDIO_CAPTURE_RING_CAP, KOSM_AUDIO_CAPTURE_RING_OFF,
    KOSM_AUDIO_DEFAULT_CHANNELS, KOSM_AUDIO_DEFAULT_PERIOD_FRAMES, KOSM_AUDIO_DEFAULT_RATE,
    KOSM_AUDIO_FMT_S16_LE, KOSM_AUDIO_MAGIC, KOSM_AUDIO_MAX_VOLUME, KOSM_AUDIO_NUM_QUEUES,
    KOSM_AUDIO_PLAYBACK_REGION_SIZE, KOSM_AUDIO_PLAYBACK_RING_CAP, KOSM_AUDIO_PLAYBACK_RING_OFF,
    KOSM_AUDIO_QUEUE_CAPTURE, KOSM_AUDIO_QUEUE_PLAYBACK, KOSM_AUDIO_VERSION, KOSM_BUS_BAR4_AUDIO_SIZE,
    KOSM_BUS_MSIX_AUDIO_CAPTURE, KOSM_BUS_MSIX_AUDIO_PLAYBACK, KOSM_BUS_PAGE_SIZE,
    KOSM_BUS_RING_F_GUEST_TO_HOST, KOSM_BUS_RING_F_HOST_TO_GUEST,
};
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::thread;

enum AudioBackend {
    Local {
        worker: ServiceWorker,
        doorbells: Arc<[Doorbell; KOSM_AUDIO_NUM_QUEUES as usize]>,
        ctrl_pipe: Arc<PipePair>,
        ctrl_sync: Arc<ControlSync>,
        render_state: Arc<PlaybackRenderState>,
    },
    Helper(AudioHelperClient),
}

pub struct AudioService {
    backend: AudioBackend,
    shm: Arc<ShmRegion>,
}

fn init_audio_shm(run_dir: &Path, cfg: &AudioConfig) -> io::Result<(Arc<ShmRegion>, u32, u16)> {
    let rate = clamp_audio_rate(cfg.sample_rate, KOSM_AUDIO_DEFAULT_RATE);
    let channels = match cfg.channels {
        0 => KOSM_AUDIO_DEFAULT_CHANNELS,
        1 | 2 => cfg.channels,
        _ => KOSM_AUDIO_DEFAULT_CHANNELS,
    };

    let shm = Arc::new(ShmRegion::create_anonymous_unlinked(
        run_dir,
        "kosm-audio",
        KOSM_BUS_BAR4_AUDIO_SIZE as usize,
    )?);

    // Zero Page 0 header and the two ring header pages (keep PCM buffers sparse).
    shm.zero_range(0, KOSM_BUS_PAGE_SIZE as usize);
    shm.zero_range(KOSM_AUDIO_PLAYBACK_RING_OFF as usize, KOSM_BUS_PAGE_SIZE as usize);
    shm.zero_range(KOSM_AUDIO_CAPTURE_RING_OFF as usize, KOSM_BUS_PAGE_SIZE as usize);

    init_audio_ring(
        shm.ring_hdr_at(KOSM_AUDIO_PLAYBACK_RING_OFF as usize),
        KOSM_AUDIO_QUEUE_PLAYBACK,
        KOSM_AUDIO_PLAYBACK_RING_CAP,
        KOSM_AUDIO_PLAYBACK_REGION_SIZE,
        KOSM_BUS_RING_F_GUEST_TO_HOST,
        KOSM_BUS_MSIX_AUDIO_PLAYBACK,
    );
    init_audio_ring(
        shm.ring_hdr_at(KOSM_AUDIO_CAPTURE_RING_OFF as usize),
        KOSM_AUDIO_QUEUE_CAPTURE,
        KOSM_AUDIO_CAPTURE_RING_CAP,
        KOSM_AUDIO_CAPTURE_REGION_SIZE,
        KOSM_BUS_RING_F_HOST_TO_GUEST,
        KOSM_BUS_MSIX_AUDIO_CAPTURE,
    );

    let mut caps = KOSM_AUDIO_CAP_PLAYBACK | KOSM_AUDIO_CAP_FMT_S16_LE | KOSM_AUDIO_CAP_FMT_F32_LE;
    if cfg.enable_capture {
        caps |= KOSM_AUDIO_CAP_CAPTURE;
    }

    let hdr = shm.audio_header();
    hdr.version.store(KOSM_AUDIO_VERSION, Ordering::Relaxed);
    hdr.capabilities.store(caps, Ordering::Relaxed);
    hdr.playback_rate.store(rate, Ordering::Relaxed);
    hdr.playback_channels.store(channels, Ordering::Relaxed);
    hdr.playback_format.store(KOSM_AUDIO_FMT_S16_LE, Ordering::Relaxed);
    hdr.playback_period_frames.store(KOSM_AUDIO_DEFAULT_PERIOD_FRAMES, Ordering::Relaxed);
    hdr.capture_rate.store(rate, Ordering::Relaxed);
    hdr.capture_channels.store(channels, Ordering::Relaxed);
    hdr.capture_format.store(KOSM_AUDIO_FMT_S16_LE, Ordering::Relaxed);
    hdr.capture_period_frames.store(KOSM_AUDIO_DEFAULT_PERIOD_FRAMES, Ordering::Relaxed);
    hdr.mixer_volume.store(u32::from(cfg.initial_volume), Ordering::Relaxed);
    hdr.mixer_muted.store(u32::from(cfg.initial_muted), Ordering::Relaxed);
    hdr.playback_active.store(0, Ordering::Relaxed);
    hdr.capture_active.store(0, Ordering::Relaxed);
    hdr.host_playback_running.store(0, Ordering::Relaxed);
    hdr.host_capture_running.store(0, Ordering::Relaxed);
    hdr.playback_ring_off.store(KOSM_AUDIO_PLAYBACK_RING_OFF, Ordering::Relaxed);
    hdr.playback_ring_cap.store(KOSM_AUDIO_PLAYBACK_RING_CAP, Ordering::Relaxed);
    hdr.capture_ring_off.store(KOSM_AUDIO_CAPTURE_RING_OFF, Ordering::Relaxed);
    hdr.capture_ring_cap.store(KOSM_AUDIO_CAPTURE_RING_CAP, Ordering::Relaxed);
    hdr.playback_frames_consumed.store(0, Ordering::Relaxed);
    hdr.playback_underruns.store(0, Ordering::Relaxed);
    hdr.capture_frames_produced.store(0, Ordering::Relaxed);
    hdr.capture_overruns.store(0, Ordering::Relaxed);
    hdr.magic.store(KOSM_AUDIO_MAGIC, Ordering::Release);

    Ok((shm, rate, channels))
}

impl AudioService {
    /// Starts Kosm-Audio in local in-process mode, auto-binding `<run_dir>/mic.sock` when
    /// `cfg.enable_capture == true` and `run_dir` is non-empty.
    pub fn start(run_dir: &Path, cfg: &AudioConfig, callbacks: Arc<HostCallbacks>) -> io::Result<Self> {
        let service = Self::prepare(run_dir, cfg, None, callbacks)?;
        service.start_workers()?;
        Ok(service)
    }

    /// Starts Kosm-Audio in local in-process mode with an explicit optional `mic.sock` path.
    pub fn start_with_mic(
        run_dir: &Path,
        cfg: &AudioConfig,
        mic_socket: Option<&Path>,
        callbacks: Arc<HostCallbacks>,
    ) -> io::Result<Self> {
        let mic_path = if cfg.enable_capture { mic_socket.map(Path::to_path_buf) } else { None };
        Self::start_internal(
            run_dir,
            cfg,
            mic_path,
            callbacks,
            BackendPreference::default(),
            SILENCE_TIMEOUT_NS,
        )
    }

    /// Starts Kosm-Audio backed by an external out-of-process [`helper::AudioHelperServer`] at
    /// `helper_socket`. Performs zero CoreAudio Mach lookups and zero `mic.sock` binds in-process.
    pub fn start_with_helper(
        run_dir: &Path,
        cfg: &AudioConfig,
        helper_socket: &Path,
        callbacks: Arc<HostCallbacks>,
    ) -> io::Result<Self> {
        let service = Self::prepare(run_dir, cfg, Some(helper_socket), callbacks)?;
        service.start_workers()?;
        Ok(service)
    }

    pub(crate) fn prepare(
        run_dir: &Path,
        cfg: &AudioConfig,
        helper_socket: Option<&Path>,
        callbacks: Arc<HostCallbacks>,
    ) -> io::Result<Self> {
        let Some(helper_socket) = helper_socket else {
            let mic_path =
                (cfg.enable_capture && !run_dir.as_os_str().is_empty()).then(|| run_dir.join("mic.sock"));
            return Self::prepare_local(
                run_dir,
                cfg,
                mic_path,
                callbacks,
                BackendPreference::default(),
                SILENCE_TIMEOUT_NS,
            );
        };
        let (shm, rate, channels) = init_audio_shm(run_dir, cfg)?;
        let client =
            AudioHelperClient::connect(helper_socket, shm.as_raw_fd(), rate, channels, cfg, callbacks)?;
        Ok(Self { shm, backend: AudioBackend::Helper(client) })
    }

    fn start_internal(
        run_dir: &Path,
        cfg: &AudioConfig,
        mic_socket_path: Option<PathBuf>,
        callbacks: Arc<HostCallbacks>,
        backend_pref: BackendPreference,
        silence_timeout_ns: u64,
    ) -> io::Result<Self> {
        let service =
            Self::prepare_local(run_dir, cfg, mic_socket_path, callbacks, backend_pref, silence_timeout_ns)?;
        service.start_workers()?;
        Ok(service)
    }

    fn prepare_local(
        run_dir: &Path,
        cfg: &AudioConfig,
        mic_socket_path: Option<PathBuf>,
        callbacks: Arc<HostCallbacks>,
        backend_pref: BackendPreference,
        silence_timeout_ns: u64,
    ) -> io::Result<Self> {
        let (shm, rate, channels) = init_audio_shm(run_dir, cfg)?;

        let mic_ingest = if cfg.enable_capture {
            match mic_socket_path {
                Some(path) if !path.as_os_str().is_empty() => Some(MicIngest::bind(path)?),
                _ => None,
            }
        } else {
            None
        };

        let doorbells = Arc::new([Doorbell::new()?, Doorbell::new()?]);
        let stop_pipe = Arc::new(PipePair::new()?);
        let ctrl_pipe = Arc::new(PipePair::new()?);
        let pb_irq_pipe = Arc::new(PipePair::new()?);
        let ctrl_sync = Arc::new(ControlSync::new());

        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        kq.add_read(ctrl_pipe.read_fd(), TAG_CTRL)?;
        kq.add_read(doorbells[KOSM_AUDIO_QUEUE_PLAYBACK as usize].read_fd(), TAG_DB_PLAYBACK)?;
        kq.add_read(doorbells[KOSM_AUDIO_QUEUE_CAPTURE as usize].read_fd(), TAG_DB_CAPTURE)?;
        kq.add_read(pb_irq_pipe.read_fd(), TAG_PB_IRQ)?;
        if let Some(ref mic) = mic_ingest {
            kq.add_read(mic.listener_fd(), TAG_MIC_LISTENER)?;
        }

        let audio_shm = AudioShm::Region(Arc::clone(&shm));
        let clock = MonotonicClock::new();
        let render_state = Arc::new(PlaybackRenderState::new(
            audio_shm.clone(),
            Arc::clone(&callbacks),
            pb_irq_pipe,
            clock,
            rate,
            u32::from(channels),
            cfg.initial_volume,
            cfg.initial_muted,
        ));

        let w_render = Arc::clone(&render_state);
        let w_dbs = Arc::clone(&doorbells);
        let w_stop = Arc::clone(&stop_pipe);
        let w_ctrl = Arc::clone(&ctrl_pipe);
        let w_sync = Arc::clone(&ctrl_sync);
        let enable_capture = cfg.enable_capture;

        let worker = ServiceWorker::new("kosm-audio-mgr", stop_pipe, move || {
            let now_ns = w_render.now_ns();
            let rt = ManagerRuntime::new(
                audio_shm,
                callbacks,
                w_render,
                enable_capture,
                backend_pref,
                silence_timeout_ns,
                now_ns,
            );
            audio_manager_loop(kq, w_dbs, w_stop, w_ctrl, w_sync, mic_ingest, rt);
        });

        Ok(Self {
            shm,
            backend: AudioBackend::Local { doorbells, ctrl_pipe, ctrl_sync, render_state, worker },
        })
    }

    pub(crate) fn start_workers(&self) -> io::Result<()> {
        match &self.backend {
            AudioBackend::Local { worker, .. } => worker.start(),
            AudioBackend::Helper(client) => client.start_workers(),
        }
    }

    #[inline]
    pub fn shm_fd(&self) -> RawFd {
        self.shm.as_raw_fd()
    }

    #[inline]
    pub fn doorbell_write_fd(&self, queue_id: u32) -> Option<RawFd> {
        match &self.backend {
            AudioBackend::Local { doorbells, .. } => doorbells.get(queue_id as usize).map(Doorbell::write_fd),
            AudioBackend::Helper(client) => client.doorbell_write_fd(queue_id),
        }
    }

    #[inline]
    pub fn kick_doorbell(&self, queue_id: u32) {
        match &self.backend {
            AudioBackend::Local { doorbells, .. } => {
                if let Some(p) = doorbells.get(queue_id as usize) {
                    p.kick();
                }
            }
            AudioBackend::Helper(client) => client.kick_doorbell(queue_id),
        }
    }

    /// Reads and/or atomically updates the host-private mixer volume (`0..=255`) and mute flag.
    /// Changes are mirrored one-way to BAR 4 `KosmAudioHeader` purely as informational state;
    /// reads never consult guest-writable BAR 4 memory.
    pub fn mixer(&self, set: bool, level: u8, muted: bool) -> (u8, bool) {
        match &self.backend {
            AudioBackend::Local { render_state, .. } => {
                if set {
                    render_state.mixer_volume.store(u32::from(level), Ordering::Release);
                    render_state.mixer_muted.store(muted, Ordering::Release);
                    let hdr = self.shm.audio_header();
                    hdr.mixer_volume.store(u32::from(level), Ordering::Release);
                    hdr.mixer_muted.store(u32::from(muted), Ordering::Release);
                    (level, muted)
                } else {
                    let vol =
                        render_state.mixer_volume.load(Ordering::Acquire).min(KOSM_AUDIO_MAX_VOLUME) as u8;
                    let is_muted = render_state.mixer_muted.load(Ordering::Acquire);
                    (vol, is_muted)
                }
            }
            AudioBackend::Helper(client) => client.mixer(set, level, muted),
        }
    }

    /// Stops audio output immediately when the VM pauses and resumes seamlessly if active.
    pub fn vm_state_change(&self, running: bool) {
        match &self.backend {
            AudioBackend::Local { render_state, ctrl_pipe, ctrl_sync, worker, .. } => {
                render_state.vm_paused.store(!running, Ordering::Release);
                let seq = ctrl_sync.bump_request();
                ctrl_pipe.kick();
                if worker.started() {
                    ctrl_sync.wait_for(seq);
                }
            }
            AudioBackend::Helper(client) => client.vm_state_change(running),
        }
    }

    /// Stops playback/capture, clears active flags, and resets ring pointers.
    pub fn reset(&self) {
        match &self.backend {
            AudioBackend::Local { render_state, ctrl_pipe, ctrl_sync, worker, .. } => {
                let hdr = self.shm.audio_header();
                hdr.playback_active.store(0, Ordering::Release);
                hdr.capture_active.store(0, Ordering::Release);
                render_state.reset_requested.store(true, Ordering::Release);
                let seq = ctrl_sync.bump_request();
                ctrl_pipe.kick();
                if worker.started() {
                    ctrl_sync.wait_for(seq);
                }
            }
            AudioBackend::Helper(client) => client.reset(),
        }
    }

    #[cfg(test)]
    fn render_state(&self) -> &Arc<PlaybackRenderState> {
        match &self.backend {
            AudioBackend::Local { render_state, .. } => render_state,
            AudioBackend::Helper(_) => panic!("render_state() is only available in local mode"),
        }
    }
}
