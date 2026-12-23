// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! C FFI surface for `libkosm_bus_host.a`, matching `include/kosm_bus_host.h`
//! byte-for-byte. All entry points validate pointers and catch Rust panics so
//! unwinding never crosses the FFI boundary into QEMU.

use crate::{
    AudioConfig, ClockOffsetHandler, DoorbellInfo, FsConfig, HostCallbacks, HostConfig, KosmBusHost,
    NetConfig, NetGuestFwd, NetHostFwd, RaiseMsixHandler, SliceInfo,
};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

const MAX_FFI_FWD_RULES: usize = 4096;

pub type KosmBusRaiseMsixFn = Option<unsafe extern "C" fn(opaque: *mut c_void, vector: u32)>;
pub type KosmBusClockOffsetFn = Option<unsafe extern "C" fn(opaque: *mut c_void) -> u64>;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KosmBusFsConfig {
    pub share_path: *const c_char,
    pub fsd_bin: *const c_char,
    pub tag: *const c_char,
    pub cache_ms: u32,
    pub writable: bool,
    pub project: bool,
    pub noflush: bool,
    pub quarantine: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KosmBusNetHostFwd {
    pub host_port: u16,
    pub guest_port: u16,
    pub udp: bool,
    pub _pad: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KosmBusNetGuestFwd {
    pub guest_ipv4: u32,
    pub guest_port: u16,
    pub _pad: u16,
    pub unix_path: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KosmBusNetConfig {
    pub mac: [u8; 6],
    pub num_queues: u16,
    pub mtu: u32,
    pub host_loopback: bool,
    pub _pad: [u8; 3],
    pub host_fwds: *const KosmBusNetHostFwd,
    pub host_fwd_count: usize,
    pub guest_fwds: *const KosmBusNetGuestFwd,
    pub guest_fwd_count: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KosmBusAudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub initial_volume: u8,
    pub initial_muted: bool,
    pub enable_capture: bool,
    pub _pad: [u8; 3],
}

#[repr(C)]
pub struct KosmBusHostConfig {
    pub run_dir: *const c_char,
    pub service_mask: u32,
    pub _reserved: u32,
    pub raise_msix: KosmBusRaiseMsixFn,
    pub clock_offset: KosmBusClockOffsetFn,
    pub opaque: *mut c_void,
    pub fs: *const KosmBusFsConfig,
    pub net: *const KosmBusNetConfig,
    pub audio: *const KosmBusAudioConfig,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KosmBusSliceInfo {
    pub fd: c_int,
    pub bar4_offset: u64,
    pub size: u64,
    pub service_id: u32,
    pub slice_id: u32,
}

impl From<SliceInfo> for KosmBusSliceInfo {
    fn from(s: SliceInfo) -> Self {
        Self {
            fd: s.fd,
            bar4_offset: s.bar4_offset,
            size: s.size,
            service_id: s.service_id,
            slice_id: s.slice_id,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KosmBusDoorbellInfo {
    pub fd: c_int,
    pub service_id: u32,
    pub queue_id: u32,
    pub bar0_offset: u32,
}

impl From<DoorbellInfo> for KosmBusDoorbellInfo {
    fn from(d: DoorbellInfo) -> Self {
        Self { fd: d.fd, service_id: d.service_id, queue_id: d.queue_id, bar0_offset: d.bar0_offset }
    }
}

/// Writes a NUL-terminated UTF-8 error message into `err_buf[0..err_cap]` when provided.
unsafe fn write_c_error(err_buf: *mut c_char, err_cap: usize, msg: &str) {
    if err_buf.is_null() || err_cap == 0 {
        return;
    }
    let max_bytes = err_cap - 1;
    let src = msg.as_bytes();
    let copy_len = src.len().min(max_bytes);
    for (i, &b) in src[..copy_len].iter().enumerate() {
        let sanitized = if b == 0 { b' ' } else { b };
        // SAFETY: caller guarantees `err_buf` is valid for `err_cap` writable bytes and `i < err_cap - 1`.
        unsafe {
            *err_buf.add(i) = sanitized as c_char;
        }
    }
    // SAFETY: `copy_len < err_cap` inside caller-supplied `err_buf`.
    unsafe {
        *err_buf.add(copy_len) = 0;
    }
}

/// Converts a non-null NUL-terminated C string pointer into a `PathBuf`.
unsafe fn c_path_to_pathbuf(ptr: *const c_char, label: &str) -> Result<PathBuf, String> {
    if ptr.is_null() {
        return Err(format!("kosm_bus_host_create: {label} is null"));
    }
    // SAFETY: caller guarantees `ptr` is a valid NUL-terminated C string.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    #[cfg(unix)]
    {
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(cstr.to_bytes())))
    }
    #[cfg(not(unix))]
    {
        cstr.to_str().map(PathBuf::from).map_err(|_| format!("{label} is not valid UTF-8"))
    }
}

unsafe fn parse_fs_config(ptr: *const KosmBusFsConfig) -> Result<Option<FsConfig>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: caller guarantees `ptr` is valid for reading a `KosmBusFsConfig`.
    let raw = unsafe { &*ptr };
    // SAFETY: `raw.share_path` is checked for null inside `c_path_to_pathbuf`.
    let share_path = unsafe { c_path_to_pathbuf(raw.share_path, "cfg->fs->share_path")? };
    let fsd_bin = if raw.fsd_bin.is_null() {
        None
    } else {
        // SAFETY: `raw.fsd_bin` is non-null per caller contract.
        let p = unsafe { c_path_to_pathbuf(raw.fsd_bin, "cfg->fs->fsd_bin")? };
        if p.as_os_str().is_empty() { None } else { Some(p) }
    };
    let tag = if raw.tag.is_null() {
        "guesthouse".to_owned()
    } else {
        // SAFETY: `raw.tag` is a non-null NUL-terminated C string per caller contract.
        let s = unsafe { CStr::from_ptr(raw.tag) }.to_string_lossy().into_owned();
        if s.is_empty() { "guesthouse".to_owned() } else { s }
    };
    Ok(Some(FsConfig {
        share_path,
        fsd_bin,
        tag,
        cache_ms: raw.cache_ms,
        writable: raw.writable,
        project: raw.project,
        noflush: raw.noflush,
        quarantine: raw.quarantine,
        fs_supervisor_socket: None,
    }))
}

unsafe fn parse_net_config(ptr: *const KosmBusNetConfig) -> Result<Option<NetConfig>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: caller guarantees `ptr` is valid for reading a `KosmBusNetConfig`.
    let raw = unsafe { &*ptr };
    if raw.host_fwd_count > MAX_FFI_FWD_RULES {
        return Err(format!("kosm_bus_host_create: host_fwd_count {} exceeds limit", raw.host_fwd_count));
    }
    if raw.guest_fwd_count > MAX_FFI_FWD_RULES {
        return Err(format!("kosm_bus_host_create: guest_fwd_count {} exceeds limit", raw.guest_fwd_count));
    }

    let mut host_fwds = Vec::with_capacity(raw.host_fwd_count);
    if raw.host_fwd_count > 0 {
        if raw.host_fwds.is_null() {
            return Err("kosm_bus_host_create: cfg->net->host_fwds is null with non-zero count".to_owned());
        }
        // SAFETY: caller guarantees `host_fwds` points to `host_fwd_count` valid entries.
        let slice = unsafe { std::slice::from_raw_parts(raw.host_fwds, raw.host_fwd_count) };
        for entry in slice {
            host_fwds.push(NetHostFwd {
                host_port: entry.host_port,
                guest_port: entry.guest_port,
                udp: entry.udp,
            });
        }
    }

    let mut guest_fwds = Vec::with_capacity(raw.guest_fwd_count);
    if raw.guest_fwd_count > 0 {
        if raw.guest_fwds.is_null() {
            return Err("kosm_bus_host_create: cfg->net->guest_fwds is null with non-zero count".to_owned());
        }
        // SAFETY: caller guarantees `guest_fwds` points to `guest_fwd_count` valid entries.
        let slice = unsafe { std::slice::from_raw_parts(raw.guest_fwds, raw.guest_fwd_count) };
        for entry in slice {
            // SAFETY: `entry.unix_path` is validated for null inside `c_path_to_pathbuf`.
            let unix_path =
                unsafe { c_path_to_pathbuf(entry.unix_path, "cfg->net->guest_fwds[].unix_path")? };
            guest_fwds.push(NetGuestFwd {
                guest_ipv4: entry.guest_ipv4,
                guest_port: entry.guest_port,
                unix_path,
            });
        }
    }

    Ok(Some(NetConfig {
        mac: raw.mac,
        num_queues: raw.num_queues,
        mtu: raw.mtu,
        host_loopback: raw.host_loopback,
        host_fwds,
        guest_fwds,
    }))
}

unsafe fn parse_audio_config(ptr: *const KosmBusAudioConfig) -> Option<AudioConfig> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `ptr` is valid for reading a `KosmBusAudioConfig`.
    let raw = unsafe { &*ptr };
    Some(AudioConfig {
        sample_rate: raw.sample_rate,
        channels: raw.channels,
        initial_volume: raw.initial_volume,
        initial_muted: raw.initial_muted,
        enable_capture: raw.enable_capture,
    })
}

/// Creates a new `KosmBusHost` instance. Returns NULL on error and populates `err_buf`.
///
/// # Safety
/// - `cfg` must be a valid non-null pointer to `KosmBusHostConfig` with a NUL-terminated `run_dir`.
/// - Any non-null `fs`, `net`, or `audio` pointers (and referenced arrays/strings) must be valid
///   for the duration of this call.
/// - If `err_buf` is non-null, it must point to at least `err_cap` writable bytes.
/// - Any supplied `raise_msix` / `clock_offset` callbacks and `opaque` must remain thread-safe
///   and valid until `kosm_bus_host_destroy` returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_create(
    cfg: *const KosmBusHostConfig,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut KosmBusHost {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if !err_buf.is_null() && err_cap > 0 {
            // SAFETY: `err_buf` is non-null and `err_cap > 0` per caller contract.
            unsafe { *err_buf = 0 };
        }
        if cfg.is_null() {
            // SAFETY: `err_buf` / `err_cap` validated by caller contract.
            unsafe { write_c_error(err_buf, err_cap, "kosm_bus_host_create: cfg is null") };
            return std::ptr::null_mut();
        }
        // SAFETY: `cfg` was checked non-null and is valid for reading per caller contract.
        let cfg_ref = unsafe { &*cfg };
        // SAFETY: `cfg_ref.run_dir` is checked for null inside `c_path_to_pathbuf`.
        let run_dir = match unsafe { c_path_to_pathbuf(cfg_ref.run_dir, "cfg->run_dir") } {
            Ok(p) => p,
            Err(msg) => {
                // SAFETY: `err_buf` / `err_cap` validated by caller contract.
                unsafe { write_c_error(err_buf, err_cap, &msg) };
                return std::ptr::null_mut();
            }
        };

        // SAFETY: `cfg_ref.fs` is null or points to a valid `KosmBusFsConfig` per caller contract.
        let fs = match unsafe { parse_fs_config(cfg_ref.fs) } {
            Ok(v) => v,
            Err(msg) => {
                // SAFETY: `err_buf` / `err_cap` validated by caller contract.
                unsafe { write_c_error(err_buf, err_cap, &msg) };
                return std::ptr::null_mut();
            }
        };
        // SAFETY: `cfg_ref.net` is null or points to a valid `KosmBusNetConfig` per caller contract.
        let net = match unsafe { parse_net_config(cfg_ref.net) } {
            Ok(v) => v,
            Err(msg) => {
                // SAFETY: `err_buf` / `err_cap` validated by caller contract.
                unsafe { write_c_error(err_buf, err_cap, &msg) };
                return std::ptr::null_mut();
            }
        };
        // SAFETY: `cfg_ref.audio` is null or points to a valid `KosmBusAudioConfig` per caller contract.
        let audio = unsafe { parse_audio_config(cfg_ref.audio) };

        let opaque_addr = cfg_ref.opaque as usize;
        let raise_msix = match cfg_ref.raise_msix {
            Some(func) => RaiseMsixHandler::C { func, opaque: opaque_addr },
            None => RaiseMsixHandler::None,
        };
        let clock_offset = match cfg_ref.clock_offset {
            Some(func) => ClockOffsetHandler::C { func, opaque: opaque_addr },
            None => ClockOffsetHandler::None,
        };

        let host_cfg = HostConfig {
            run_dir,
            service_mask: cfg_ref.service_mask,
            callbacks: HostCallbacks { raise_msix, clock_offset },
            fs,
            net,
            audio,
        };

        match KosmBusHost::create(host_cfg) {
            Ok(host) => Box::into_raw(Box::new(host)),
            Err(err) => {
                // SAFETY: `err_buf` / `err_cap` validated by caller contract.
                unsafe { write_c_error(err_buf, err_cap, &err.to_string()) };
                std::ptr::null_mut()
            }
        }
    }));

    match res {
        Ok(ptr) => ptr,
        Err(_) => {
            // SAFETY: `err_buf` / `err_cap` validated by caller contract.
            unsafe {
                write_c_error(err_buf, err_cap, "internal panic in kosm_bus_host_create");
            }
            std::ptr::null_mut()
        }
    }
}

/// Destroys a `KosmBusHost` previously created by `kosm_bus_host_create`. Safe with NULL.
///
/// # Safety
/// `host` must be null or a valid pointer returned by `kosm_bus_host_create` that has not
/// already been destroyed, with no concurrent calls still using `host`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_destroy(host: *mut KosmBusHost) {
    if host.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` was allocated with `Box::into_raw` in `kosm_bus_host_create`.
        drop(unsafe { Box::from_raw(host) });
    }));
}

/// Resets device MMIO state and bumps service epochs. Safe with NULL.
///
/// # Safety
/// `host` must be null or a live `KosmBusHost` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_reset(host: *mut KosmBusHost) {
    if host.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        unsafe { &*host }.reset();
    }));
}

/// Handles VM pause/resume state transitions. Safe with NULL.
///
/// # Safety
/// `host` must be null or a live `KosmBusHost` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_vm_state_change(host: *mut KosmBusHost, running: bool) {
    if host.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        unsafe { &*host }.vm_state_change(running);
    }));
}

/// Handles BAR 0 MMIO read. Returns 0 if `host` is NULL or on internal error.
///
/// # Safety
/// `host` must be null or a live `KosmBusHost` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_mmio_read(host: *mut KosmBusHost, offset: u64, size: u32) -> u64 {
    if host.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        unsafe { &*host }.mmio_read(offset, size)
    }))
    .unwrap_or(0)
}

/// Handles BAR 0 MMIO write (Page 0 registers and Doorbell Pages 1..16). Safe with NULL.
///
/// # Safety
/// `host` must be null or a live `KosmBusHost` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_mmio_write(
    host: *mut KosmBusHost,
    offset: u64,
    value: u64,
    size: u32,
) {
    if host.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        unsafe { &*host }.mmio_write(offset, value, size);
    }));
}

/// Non-blocking doorbell kick for `(service_id, queue_id)` with optional `value`. Safe with NULL.
///
/// # Safety
/// `host` must be null or a live `KosmBusHost` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_doorbell_kick(
    host: *mut KosmBusHost,
    service_id: u32,
    queue_id: u32,
    value: u64,
) {
    if host.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        unsafe { &*host }.doorbell_kick(service_id, queue_id, value);
    }));
}

/// Enumerates BAR 4 SHM slices. If `out` is NULL, returns total slice count;
/// otherwise writes up to `max_count` entries into `out` and returns the count written.
///
/// # Safety
/// - `host` must be null or a live `KosmBusHost` pointer.
/// - If `out` is non-null, it must be valid for writing `max_count` `KosmBusSliceInfo` entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_list_slices(
    host: *const KosmBusHost,
    out: *mut KosmBusSliceInfo,
    max_count: usize,
) -> usize {
    if host.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        let slices = unsafe { &*host }.slices();
        if out.is_null() {
            return slices.len();
        }
        let n = slices.len().min(max_count);
        for (i, &s) in slices[..n].iter().enumerate() {
            // SAFETY: `out` is valid for `max_count` elements and `i < n <= max_count`.
            unsafe {
                out.add(i).write(KosmBusSliceInfo::from(s));
            }
        }
        n
    }))
    .unwrap_or(0)
}

/// Enumerates doorbell FDs (Linux eventfds or macOS pipe write ends). If `out` is NULL, returns total
/// doorbell count; otherwise writes up to `max_count` entries and returns the count written.
///
/// # Safety
/// - `host` must be null or a live `KosmBusHost` pointer.
/// - If `out` is non-null, it must be valid for writing `max_count` `KosmBusDoorbellInfo` entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_list_doorbells(
    host: *const KosmBusHost,
    out: *mut KosmBusDoorbellInfo,
    max_count: usize,
) -> usize {
    if host.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        let dbs = unsafe { &*host }.doorbells();
        if out.is_null() {
            return dbs.len();
        }
        let n = dbs.len().min(max_count);
        for (i, &d) in dbs[..n].iter().enumerate() {
            // SAFETY: `out` is valid for `max_count` elements and `i < n <= max_count`.
            unsafe {
                out.add(i).write(KosmBusDoorbellInfo::from(d));
            }
        }
        n
    }))
    .unwrap_or(0)
}

/// Reads and/or updates the atomic Kosm-Audio mixer volume (`0..=255`) and mute flag.
/// Returns `true` if the audio service is enabled on `host`, `false` otherwise.
///
/// # Safety
/// - `host` must be null or a live `KosmBusHost` pointer.
/// - `out_level` and `out_muted`, if non-null, must point to valid writable memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kosm_bus_host_audio_mixer(
    host: *mut KosmBusHost,
    set: bool,
    level: u8,
    muted: bool,
    out_level: *mut u8,
    out_muted: *mut bool,
) -> bool {
    if host.is_null() {
        return false;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host` is a live `KosmBusHost` pointer per caller contract.
        let Some((cur_level, cur_muted)) = unsafe { &*host }.audio_mixer(set, level, muted) else {
            return false;
        };
        if !out_level.is_null() {
            // SAFETY: `out_level` was checked non-null and is writable per caller contract.
            unsafe { *out_level = cur_level };
        }
        if !out_muted.is_null() {
            // SAFETY: `out_muted` was checked non-null and is writable per caller contract.
            unsafe { *out_muted = cur_muted };
        }
        true
    }))
    .unwrap_or(false)
}
