// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared macOS and Linux Kosm-Bus v1.0 host core (`staticlib` + `rlib`).
//!
//! Usable identically from QEMU (`hw/misc/kosm-bus.c`) via the C FFI in
//! `include/kosm_bus_host.h` and natively from `guesthouse-vmm` in Rust.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod ffi;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod audio;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod fs;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod input;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod mmio;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod net;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod os_fd;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod os_poll;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod shm;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod stream;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod usb;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod vdec_bridge;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod worker;

use std::ffi::{c_int, c_void};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::Mutex;

use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_DEFAULT_CHANNELS, KOSM_AUDIO_DEFAULT_RATE, KOSM_AUDIO_DEFAULT_VOLUME, KOSM_NET_DEFAULT_MTU,
    KOSM_NET_DEFAULT_QUEUES,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_NUM_QUEUES, KOSM_BUS_BAR4_ADMIN_OFFSET, KOSM_BUS_BAR4_ADMIN_SIZE, KOSM_BUS_BAR4_AUDIO_OFFSET,
    KOSM_BUS_BAR4_AUDIO_SIZE, KOSM_BUS_BAR4_FS_OFFSET, KOSM_BUS_BAR4_FS_SIZE, KOSM_BUS_BAR4_INPUT_OFFSET,
    KOSM_BUS_BAR4_INPUT_SIZE, KOSM_BUS_BAR4_NET_OFFSET, KOSM_BUS_BAR4_NET_SIZE, KOSM_BUS_BAR4_STREAM_OFFSET,
    KOSM_BUS_BAR4_STREAM_SIZE, KOSM_BUS_BAR4_VDEC_OFFSET, KOSM_BUS_BAR4_VDEC_SIZE, KOSM_BUS_DOORBELL_BASE,
    KOSM_BUS_DOORBELL_END, KOSM_BUS_DOORBELL_STRIDE, KOSM_BUS_MSIX_ADMIN, KOSM_BUS_PAGE_SIZE,
    KOSM_BUS_SVC_ADMIN, KOSM_BUS_SVC_AUDIO, KOSM_BUS_SVC_FS, KOSM_BUS_SVC_INPUT, KOSM_BUS_SVC_NET,
    KOSM_BUS_SVC_STREAM, KOSM_FS_NUM_QUEUES, KOSM_NET_MAX_DOORBELL_QUEUES, KOSM_STREAM_NUM_QUEUES,
    doorbell_offset,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::audio::AudioService;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::fs::FsService;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::input::InputService;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::mmio::{MmioServices, MmioState, MmioWriteAction};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::net::NetService;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::shm::{ShmRegion, c_path};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::stream::StreamService;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use audio::helper::{AudioHelperConfig, AudioHelperServer, AudioHelperStop, BoundAudioHelper};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use fs::supervisor::{BoundFsdSupervisor, FsdSupervisor, FsdSupervisorConfig};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use net::helper::{BoundNetHelper, NetHelperConfig, NetHelperServer, NetHelperStopHandle};
#[cfg(target_os = "macos")]
pub use usb::IokitUsbBackend;
#[cfg(target_os = "linux")]
pub use usb::UsbFsBackend;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use usb::{
    BoundUsbHelper, UsbControlReply, UsbDeviceSpeed, UsbEvent, UsbHelperClient, UsbHelperConfig,
    UsbHelperServer, UsbHelperStop, UsbHostBackend, UsbTransferReply,
};

/// Service enablement bitmask constants (matching `KOSM_BUS_HOST_SVC_*` in `kosm_bus_host.h`).
pub const KOSM_BUS_HOST_SVC_INPUT: u32 = 1 << 2;
pub const KOSM_BUS_HOST_SVC_FS: u32 = 1 << 3;
pub const KOSM_BUS_HOST_SVC_STREAM: u32 = 1 << 4;
pub const KOSM_BUS_HOST_SVC_NET: u32 = 1 << 5;
pub const KOSM_BUS_HOST_SVC_AUDIO: u32 = 1 << 6;
pub const KOSM_BUS_HOST_SVC_MEMCTRL: u32 = 1 << 7;

/// MSI-X delivery callback invoked from worker threads or `vm_state_change`.
pub enum RaiseMsixHandler {
    None,
    Rust(Arc<dyn Fn(u32) + Send + Sync>),
    C { func: unsafe extern "C" fn(*mut c_void, u32), opaque: usize },
}

/// Optional host vTimer offset callback (`host_counter - guest_cntvct`).
pub enum ClockOffsetHandler {
    None,
    Rust(Arc<dyn Fn() -> u64 + Send + Sync>),
    C { func: unsafe extern "C" fn(*mut c_void) -> u64, opaque: usize },
}

/// Callback bundle shared across `MmioState` and background service threads.
pub struct HostCallbacks {
    pub raise_msix: RaiseMsixHandler,
    pub clock_offset: ClockOffsetHandler,
}

impl Default for HostCallbacks {
    fn default() -> Self {
        Self { raise_msix: RaiseMsixHandler::None, clock_offset: ClockOffsetHandler::None }
    }
}

impl HostCallbacks {
    #[inline]
    pub fn raise_msix(&self, vector: u32) {
        match &self.raise_msix {
            RaiseMsixHandler::None => {}
            RaiseMsixHandler::Rust(f) => f(vector),
            RaiseMsixHandler::C { func, opaque } => {
                // SAFETY: caller guarantees the C callback and opaque pointer remain valid
                // and thread-safe until `kosm_bus_host_destroy` finishes.
                unsafe { func((*opaque) as *mut c_void, vector) };
            }
        }
    }

    #[inline]
    pub fn clock_offset(&self) -> u64 {
        match &self.clock_offset {
            ClockOffsetHandler::None => 0,
            ClockOffsetHandler::Rust(f) => f(),
            ClockOffsetHandler::C { func, opaque } => {
                // SAFETY: caller guarantees the C callback and opaque pointer remain valid
                // and thread-safe until `kosm_bus_host_destroy` finishes.
                unsafe { func((*opaque) as *mut c_void) }
            }
        }
    }
}

/// Configuration for Service 3 (`KOSM_BUS_SVC_FS`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsConfig {
    pub share_path: PathBuf,
    pub fsd_bin: Option<PathBuf>,
    pub tag: String,
    pub cache_ms: u32,
    pub writable: bool,
    pub project: bool,
    pub noflush: bool,
    pub quarantine: bool,
    /// Optional Unix control socket of an external out-of-process `FsdSupervisor`.
    /// When `Some`, `FsService` runs zero `posix_spawn` and zero `FSEvents` calls in-process.
    pub fs_supervisor_socket: Option<PathBuf>,
}

/// Host-to-guest port forward rule for Service 5 (`KOSM_BUS_SVC_NET`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetHostFwd {
    pub host_port: u16,
    pub guest_port: u16,
    pub udp: bool,
}

/// Guest-to-host Unix socket forward rule for Service 5 (`KOSM_BUS_SVC_NET`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetGuestFwd {
    pub guest_ipv4: u32,
    pub guest_port: u16,
    pub unix_path: PathBuf,
}

/// Configuration for Service 5 (`KOSM_BUS_SVC_NET`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetConfig {
    pub mac: [u8; 6],
    pub num_queues: u16,
    pub mtu: u32,
    pub host_loopback: bool,
    pub host_fwds: Vec<NetHostFwd>,
    pub guest_fwds: Vec<NetGuestFwd>,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            num_queues: KOSM_NET_DEFAULT_QUEUES as u16,
            mtu: KOSM_NET_DEFAULT_MTU,
            host_loopback: false,
            host_fwds: Vec::new(),
            guest_fwds: Vec::new(),
        }
    }
}

/// Configuration for Service 6 (`KOSM_BUS_SVC_AUDIO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub initial_volume: u8,
    pub initial_muted: bool,
    pub enable_capture: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: KOSM_AUDIO_DEFAULT_RATE,
            channels: KOSM_AUDIO_DEFAULT_CHANNELS,
            initial_volume: KOSM_AUDIO_DEFAULT_VOLUME as u8,
            initial_muted: false,
            enable_capture: false,
        }
    }
}

/// Configuration for creating a [`KosmBusHost`] natively from Rust.
pub struct HostConfig {
    pub run_dir: PathBuf,
    pub service_mask: u32,
    pub callbacks: HostCallbacks,
    pub fs: Option<FsConfig>,
    pub net: Option<NetConfig>,
    pub audio: Option<AudioConfig>,
}

/// BAR 4 SHM slice descriptor returned by [`KosmBusHost::slices`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceInfo {
    pub fd: c_int,
    pub bar4_offset: u64,
    pub size: u64,
    pub service_id: u32,
    pub slice_id: u32,
}

/// Borrowed queue wake descriptor (Linux eventfd or macOS pipe write end) returned by [`KosmBusHost::doorbells`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoorbellInfo {
    pub fd: c_int,
    pub service_id: u32,
    pub queue_id: u32,
    pub bar0_offset: u32,
}

/// Host-side Kosm-Bus v1.0 PCIe hub core.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub struct KosmBusHost {
    mmio: Arc<Mutex<MmioState>>,
    callbacks: Arc<HostCallbacks>,
    input: Option<InputService>,
    fs: Option<FsService>,
    stream: Option<StreamService>,
    net: Option<NetService>,
    audio: Option<AudioService>,
    _admin_shm: Arc<ShmRegion>,
    slices: Vec<SliceInfo>,
    doorbells: Vec<DoorbellInfo>,
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub struct KosmBusHost {
    slices: Vec<SliceInfo>,
    doorbells: Vec<DoorbellInfo>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn validate_run_dir(run_dir: &Path) -> io::Result<()> {
    let c_p = c_path(run_dir)?;
    // SAFETY: `c_p` is NUL-terminated; O_DIRECTORY|O_NOFOLLOW rejects symlinks and non-dirs.
    let raw_fd = unsafe {
        libc::open(c_p.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!("kosm-bus run_dir {} unavailable: {err}", run_dir.display()),
        ));
    }
    // SAFETY: `raw_fd` was just returned by `open`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: zero-initialized `stat` filled by `fstat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `geteuid` is always safe to call.
    let my_uid = unsafe { libc::geteuid() };
    if st.st_uid != my_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("kosm-bus run_dir {} owned by uid {}, expected {}", run_dir.display(), st.st_uid, my_uid),
        ));
    }
    let mode = st.st_mode & 0o7777;
    if (mode & libc::S_ISVTX) != 0 || (mode & 0o002) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("kosm-bus run_dir {} has unsafe shared permissions {:04o}", run_dir.display(), mode),
        ));
    }
    if (mode & 0o077) != 0 {
        // Atomically tighten owned private run_dir to 0700 via the open non-symlink directory FD.
        // SAFETY: `fd` is an open directory owned by `my_uid`.
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl KosmBusHost {
    /// Creates and starts all configured Kosm-Bus host services rooted in `cfg.run_dir`.
    pub fn create(cfg: HostConfig) -> io::Result<Self> {
        Self::create_with_helpers(cfg, None, None)
    }

    /// Creates and starts all configured Kosm-Bus host services, delegating Kosm-Net and/or
    /// Kosm-Audio to out-of-process helpers over `SCM_RIGHTS` when their sockets are provided.
    pub fn create_with_helpers(
        cfg: HostConfig,
        net_helper_socket: Option<&Path>,
        audio_helper_socket: Option<&Path>,
    ) -> io::Result<Self> {
        let host = Self::create_deferred_with_helpers(cfg, net_helper_socket, audio_helper_socket)?;
        host.start_workers()?;
        Ok(host)
    }

    /// Prepare all mappings, doorbells, listeners and helper handshakes without starting
    /// any host threads. The caller can register [`Self::slices`] and [`Self::doorbells`]
    /// and enter its sandbox before calling [`Self::start_workers`].
    pub fn create_deferred_with_helpers(
        cfg: HostConfig,
        net_helper_socket: Option<&Path>,
        audio_helper_socket: Option<&Path>,
    ) -> io::Result<Self> {
        validate_run_dir(&cfg.run_dir)?;

        let callbacks = Arc::new(cfg.callbacks);
        let input_enabled = (cfg.service_mask & KOSM_BUS_HOST_SVC_INPUT) != 0;
        let fs_enabled = (cfg.service_mask & KOSM_BUS_HOST_SVC_FS) != 0;
        let stream_enabled = (cfg.service_mask & KOSM_BUS_HOST_SVC_STREAM) != 0;
        let net_enabled = (cfg.service_mask & KOSM_BUS_HOST_SVC_NET) != 0;
        let audio_enabled = (cfg.service_mask & KOSM_BUS_HOST_SVC_AUDIO) != 0;

        let admin_shm = Arc::new(ShmRegion::create_anonymous_unlinked(
            &cfg.run_dir,
            "kosm-admin",
            KOSM_BUS_BAR4_ADMIN_SIZE as usize,
        )?);

        let mmio = Arc::new(Mutex::new(MmioState::new(
            MmioServices {
                input: input_enabled,
                fs: fs_enabled,
                stream: stream_enabled,
                net: net_enabled,
                audio: audio_enabled,
            },
            Arc::clone(&admin_shm),
            Arc::clone(&callbacks),
        )));

        let input = if input_enabled {
            Some(InputService::prepare(&cfg.run_dir, Arc::clone(&callbacks))?)
        } else {
            None
        };

        let fs = if fs_enabled {
            let fs_cfg = cfg.fs.as_ref().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "KOSM_BUS_HOST_SVC_FS enabled without FsConfig")
            })?;
            let mmio_for_fs = Arc::clone(&mmio);
            let on_fs_epoch_bump: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                if let Ok(mut guard) = mmio_for_fs.lock() {
                    let _ = guard.bump_service_epoch(KOSM_BUS_SVC_FS);
                }
            });
            Some(FsService::prepare(fs_cfg, Arc::clone(&callbacks), Some(on_fs_epoch_bump))?)
        } else {
            None
        };

        let stream = if stream_enabled {
            Some(StreamService::prepare(&cfg.run_dir, Arc::clone(&callbacks))?)
        } else {
            None
        };

        let net = if net_enabled {
            Some(NetService::prepare(
                &cfg.run_dir,
                &cfg.net.unwrap_or_default(),
                net_helper_socket,
                Arc::clone(&callbacks),
            )?)
        } else {
            None
        };

        let audio = if audio_enabled {
            Some(AudioService::prepare(
                &cfg.run_dir,
                &cfg.audio.unwrap_or_default(),
                audio_helper_socket,
                Arc::clone(&callbacks),
            )?)
        } else {
            None
        };

        let mut slices = Vec::new();
        if let Some(ref inp) = input {
            slices.push(SliceInfo {
                fd: inp.shm_fd(),
                bar4_offset: KOSM_BUS_BAR4_INPUT_OFFSET,
                size: KOSM_BUS_BAR4_INPUT_SIZE,
                service_id: KOSM_BUS_SVC_INPUT,
                slice_id: 0,
            });
        }
        if let Some(ref fs_svc) = fs {
            slices.push(SliceInfo {
                fd: fs_svc.shm_fd(),
                bar4_offset: KOSM_BUS_BAR4_FS_OFFSET,
                size: KOSM_BUS_BAR4_FS_SIZE,
                service_id: KOSM_BUS_SVC_FS,
                slice_id: 0,
            });
        }
        if let Some(ref st) = stream {
            slices.push(SliceInfo {
                fd: st.vdec_shm_fd(),
                bar4_offset: KOSM_BUS_BAR4_VDEC_OFFSET,
                size: KOSM_BUS_BAR4_VDEC_SIZE,
                service_id: KOSM_BUS_SVC_STREAM,
                slice_id: 0,
            });
            slices.push(SliceInfo {
                fd: st.stream_shm_fd(),
                bar4_offset: KOSM_BUS_BAR4_STREAM_OFFSET,
                size: KOSM_BUS_BAR4_STREAM_SIZE,
                service_id: KOSM_BUS_SVC_STREAM,
                slice_id: 1,
            });
        }
        if let Some(ref net_svc) = net {
            slices.push(SliceInfo {
                fd: net_svc.shm_fd(),
                bar4_offset: KOSM_BUS_BAR4_NET_OFFSET,
                size: KOSM_BUS_BAR4_NET_SIZE,
                service_id: KOSM_BUS_SVC_NET,
                slice_id: 0,
            });
        }
        if let Some(ref audio_svc) = audio {
            slices.push(SliceInfo {
                fd: audio_svc.shm_fd(),
                bar4_offset: KOSM_BUS_BAR4_AUDIO_OFFSET,
                size: KOSM_BUS_BAR4_AUDIO_SIZE,
                service_id: KOSM_BUS_SVC_AUDIO,
                slice_id: 0,
            });
        }
        slices.push(SliceInfo {
            fd: admin_shm.as_raw_fd(),
            bar4_offset: KOSM_BUS_BAR4_ADMIN_OFFSET,
            size: KOSM_BUS_BAR4_ADMIN_SIZE,
            service_id: KOSM_BUS_SVC_ADMIN,
            slice_id: 0,
        });

        let mut doorbells = Vec::new();
        if let Some(ref fs_svc) = fs {
            for q in 0..KOSM_FS_NUM_QUEUES {
                if let (Some(fd), Some(bar0_off)) =
                    (fs_svc.doorbell_write_fd(q), doorbell_offset(KOSM_BUS_SVC_FS, q))
                {
                    doorbells.push(DoorbellInfo {
                        fd,
                        service_id: KOSM_BUS_SVC_FS,
                        queue_id: q,
                        bar0_offset: bar0_off,
                    });
                }
            }
        }
        if let Some(ref st) = stream {
            for q in 0..KOSM_STREAM_NUM_QUEUES {
                if let (Some(fd), Some(bar0_off)) =
                    (st.doorbell_write_fd(q), doorbell_offset(KOSM_BUS_SVC_STREAM, q))
                {
                    doorbells.push(DoorbellInfo {
                        fd,
                        service_id: KOSM_BUS_SVC_STREAM,
                        queue_id: q,
                        bar0_offset: bar0_off,
                    });
                }
            }
        }
        if let Some(ref net_svc) = net {
            for q in 0..KOSM_NET_MAX_DOORBELL_QUEUES {
                if let (Some(fd), Some(bar0_off)) =
                    (net_svc.doorbell_write_fd(q), doorbell_offset(KOSM_BUS_SVC_NET, q))
                {
                    doorbells.push(DoorbellInfo {
                        fd,
                        service_id: KOSM_BUS_SVC_NET,
                        queue_id: q,
                        bar0_offset: bar0_off,
                    });
                }
            }
        }
        if let Some(ref audio_svc) = audio {
            for q in 0..KOSM_AUDIO_NUM_QUEUES {
                if let (Some(fd), Some(bar0_off)) =
                    (audio_svc.doorbell_write_fd(q), doorbell_offset(KOSM_BUS_SVC_AUDIO, q))
                {
                    doorbells.push(DoorbellInfo {
                        fd,
                        service_id: KOSM_BUS_SVC_AUDIO,
                        queue_id: q,
                        bar0_offset: bar0_off,
                    });
                }
            }
        }

        Ok(Self { mmio, callbacks, input, fs, stream, net, audio, _admin_shm: admin_shm, slices, doorbells })
    }

    /// Start each prepared worker once. Repeated calls after success are harmless.
    /// On a spawn error, drop the host to stop any workers already started.
    pub fn start_workers(&self) -> io::Result<()> {
        if let Some(input) = &self.input {
            input.start_workers()?;
        }
        if let Some(fs) = &self.fs {
            fs.start_workers()?;
        }
        if let Some(stream) = &self.stream {
            stream.start_workers()?;
        }
        if let Some(net) = &self.net {
            net.start_workers()?;
        }
        if let Some(audio) = &self.audio {
            audio.start_workers()?;
        }
        Ok(())
    }

    /// Resets MMIO registers, Service Directory state, and per-service ring epochs.
    pub fn reset(&self) {
        if let Ok(mut guard) = self.mmio.lock() {
            guard.reset();
        }
        self.reset_service_backends(None);
    }

    /// Updates VM running/paused state, refreshing the Admin Page clock seqlock and
    /// asserting Admin MSI-X vector 0 on resume (`running == true`).
    pub fn vm_state_change(&self, running: bool) {
        if let Some(ref audio_svc) = self.audio {
            audio_svc.vm_state_change(running);
        }
        let should_notify = self.mmio.lock().map(|mut guard| guard.vm_state_change(running)).unwrap_or(false);
        if should_notify {
            self.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_ADMIN));
        }
    }

    /// Handles BAR 0 MMIO read (`Page 0` registers and Service Directory).
    pub fn mmio_read(&self, offset: u64, size: u32) -> u64 {
        self.mmio.lock().map(|mut guard| guard.read(offset, size)).unwrap_or(0)
    }

    /// Handles BAR 0 MMIO write (`Page 0` registers and Doorbell Pages `1..16`).
    pub fn mmio_write(&self, offset: u64, value: u64, size: u32) {
        let db_base = u64::from(KOSM_BUS_DOORBELL_BASE);
        let db_end = u64::from(KOSM_BUS_DOORBELL_END);
        if (db_base..db_end).contains(&offset) {
            let rel = offset - db_base;
            let service_id = (rel / u64::from(KOSM_BUS_PAGE_SIZE)) as u32;
            let page_off = (rel % u64::from(KOSM_BUS_PAGE_SIZE)) as u32;
            let queue_id = page_off / KOSM_BUS_DOORBELL_STRIDE;
            self.doorbell_kick(service_id, queue_id, value);
            return;
        }

        let action = self
            .mmio
            .lock()
            .map(|mut guard| guard.write(offset, value, size))
            .unwrap_or(MmioWriteAction::None);

        match action {
            MmioWriteAction::None => {}
            MmioWriteAction::ResetDevice => self.reset_service_backends(None),
            MmioWriteAction::ResetService(svc) => self.reset_service_backends(Some(svc)),
        }
    }

    /// Lock-free non-blocking doorbell kick for `(service_id, queue_id)`.
    pub fn doorbell_kick(&self, service_id: u32, queue_id: u32, _value: u64) {
        match service_id {
            KOSM_BUS_SVC_FS => {
                if let Some(ref fs_svc) = self.fs {
                    fs_svc.kick_doorbell(queue_id);
                }
            }
            KOSM_BUS_SVC_STREAM => {
                if let Some(ref st) = self.stream {
                    st.kick_doorbell(queue_id);
                }
            }
            KOSM_BUS_SVC_NET => {
                if let Some(ref net_svc) = self.net {
                    net_svc.kick_doorbell(queue_id);
                }
            }
            KOSM_BUS_SVC_AUDIO => {
                if let Some(ref audio_svc) = self.audio {
                    audio_svc.kick_doorbell(queue_id);
                }
            }
            _ => {}
        }
    }

    /// Reads and/or updates the atomic Kosm-Audio mixer volume (`0..=255`) and mute state.
    /// Returns `None` if the audio service is not enabled.
    #[inline]
    pub fn audio_mixer(&self, set: bool, level: u8, muted: bool) -> Option<(u8, bool)> {
        self.audio.as_ref().map(|a| a.mixer(set, level, muted))
    }

    /// Returns the immutable list of BAR 4 SHM slices owned by this host.
    #[inline]
    pub fn slices(&self) -> &[SliceInfo] {
        &self.slices
    }

    /// Returns the immutable list of doorbell write-end descriptors owned by this host.
    #[inline]
    pub fn doorbells(&self) -> &[DoorbellInfo] {
        &self.doorbells
    }

    fn reset_service_backends(&self, target_svc: Option<u32>) {
        if (target_svc.is_none() || target_svc == Some(KOSM_BUS_SVC_INPUT))
            && let Some(ref inp) = self.input
        {
            inp.reset();
        }
        if (target_svc.is_none() || target_svc == Some(KOSM_BUS_SVC_FS))
            && let Some(ref fs_svc) = self.fs
        {
            fs_svc.reset();
        }
        if (target_svc.is_none() || target_svc == Some(KOSM_BUS_SVC_STREAM))
            && let Some(ref st) = self.stream
        {
            st.reset();
        }
        if (target_svc.is_none() || target_svc == Some(KOSM_BUS_SVC_NET))
            && let Some(ref net_svc) = self.net
        {
            net_svc.reset();
        }
        if (target_svc.is_none() || target_svc == Some(KOSM_BUS_SVC_AUDIO))
            && let Some(ref audio_svc) = self.audio
        {
            audio_svc.reset();
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for KosmBusHost {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.mmio.lock() {
            guard.mark_host_gone();
        }
        // Explicitly stop services before `_admin_shm` drops.
        self.input.take();
        self.fs.take();
        self.stream.take();
        self.net.take();
        self.audio.take();
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl KosmBusHost {
    pub fn create(_cfg: HostConfig) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "guesthouse-kosm-bus-host is only supported on macOS and Linux",
        ))
    }

    pub fn create_with_helpers(
        cfg: HostConfig,
        _net_helper_socket: Option<&std::path::Path>,
        _audio_helper_socket: Option<&std::path::Path>,
    ) -> io::Result<Self> {
        Self::create(cfg)
    }

    pub fn create_deferred_with_helpers(
        cfg: HostConfig,
        net_helper_socket: Option<&std::path::Path>,
        audio_helper_socket: Option<&std::path::Path>,
    ) -> io::Result<Self> {
        Self::create_with_helpers(cfg, net_helper_socket, audio_helper_socket)
    }

    pub fn start_workers(&self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported Kosm-Bus host platform"))
    }

    pub fn reset(&self) {}
    pub fn vm_state_change(&self, _running: bool) {}
    pub fn mmio_read(&self, _offset: u64, _size: u32) -> u64 {
        0
    }
    pub fn mmio_write(&self, _offset: u64, _value: u64, _size: u32) {}
    pub fn doorbell_kick(&self, _service_id: u32, _queue_id: u32, _value: u64) {}
    pub fn audio_mixer(&self, _set: bool, _level: u8, _muted: bool) -> Option<(u8, bool)> {
        None
    }
    pub fn has_input_service(&self) -> bool {
        false
    }
    pub fn input_guest_ready(&self) -> bool {
        false
    }
    pub fn input_active_pointer(&self) -> u32 {
        0
    }
    pub fn push_input_batch(
        &self,
        _events: &[guesthouse_kosm_bus_proto::KosmInputEvent],
    ) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "kosm-input host service is not active"))
    }
    pub fn push_whole_input(
        &self,
        _events: &[guesthouse_kosm_bus_proto::KosmInputEvent],
    ) -> io::Result<bool> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "kosm-input host service is not active"))
    }
    pub fn push_input_events(
        &self,
        _events: &[guesthouse_kosm_bus_proto::KosmInputEvent],
    ) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "kosm-input host service is not active"))
    }
    pub fn slices(&self) -> &[SliceInfo] {
        &self.slices
    }
    pub fn doorbells(&self) -> &[DoorbellInfo] {
        &self.doorbells
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;
