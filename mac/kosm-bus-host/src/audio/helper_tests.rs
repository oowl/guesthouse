// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `AudioHelperServer` + `BoundAudioHelper` + `AudioService::start_with_helper`
//! end-to-end, security, capture-gate, and macOS Seatbelt regression tests.

use super::helper::{AudioHelperConfig, AudioHelperServer};
use super::helper_proto::{
    ASUP_MSG_BYTES, ASUP_REP_ERROR, AsupRepMsg, AsupReqMsg, RecvMsgOutcome, SendMsgOutcome, poll_fd,
    recv_msg_with_fds, send_msg_with_fds,
};
use super::manager::{BackendPreference, SILENCE_TIMEOUT_NS};
use super::mic::MicIngest;
use super::render::{AudioShm, CaptureRingState, produce_capture_frames};
use super::*;
use crate::RaiseMsixHandler;
use crate::shm::{PipePair, ShmRegion, shm_read_bytes, shm_write_bytes};
use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_CAP_CAPTURE, KOSM_AUDIO_CAPTURE_RING_CAP, KOSM_AUDIO_CAPTURE_RING_OFF, KOSM_AUDIO_FMT_F32_LE,
    KOSM_AUDIO_FMT_S16_LE, KOSM_AUDIO_PLAYBACK_RING_CAP, KOSM_AUDIO_PLAYBACK_RING_OFF,
    KOSM_AUDIO_QUEUE_CAPTURE, KOSM_AUDIO_QUEUE_PLAYBACK, KOSM_AUDIO_RING_DATA_OFF, KOSM_BUS_BAR4_AUDIO_SIZE,
    KOSM_BUS_MSIX_AUDIO_CAPTURE, KOSM_BUS_MSIX_AUDIO_PLAYBACK, KOSM_IRQ_ALWAYS,
};
#[cfg(target_os = "macos")]
use std::ffi::{CString, c_char, c_int, c_void};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const SUBPROC_VMM_SOCK_ENV: &str = "GH_KAUD_VMM_SB_SOCK";
#[cfg(target_os = "macos")]
const SUBPROC_HELPER_DIR_ENV: &str = "GH_KAUD_HLP_SB_DIR";

struct TempHelperDir(PathBuf);

impl TempHelperDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/kaud_hlp_{}_{}_{}",
            label,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp helper dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHelperDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    pred()
}

fn write_playback_bytes(shm: &ShmRegion, bytes: &[u8]) {
    let ring = shm.ring_hdr_at(KOSM_AUDIO_PLAYBACK_RING_OFF as usize);
    let cap = KOSM_AUDIO_PLAYBACK_RING_CAP as usize;
    let mask = cap - 1;
    let data_off = KOSM_AUDIO_PLAYBACK_RING_OFF as usize + KOSM_AUDIO_RING_DATA_OFF as usize;
    let data_ptr = shm.ptr_at(data_off, cap).expect("playback ring data");

    let head = ring.head.load(Ordering::Relaxed);
    let pos = (head as usize) & mask;
    let first = bytes.len().min(cap - pos);
    let second = bytes.len() - first;

    // SAFETY: `pos + first <= cap` and `second <= cap` inside the mapped playback buffer.
    unsafe {
        shm_write_bytes(data_ptr.add(pos), &bytes[..first]);
        if second > 0 {
            shm_write_bytes(data_ptr, &bytes[first..]);
        }
    }
    ring.head.store(head.wrapping_add(bytes.len() as u64), Ordering::Release);
}

fn read_capture_bytes(shm: &ShmRegion, max_bytes: usize) -> Vec<u8> {
    let ring = shm.ring_hdr_at(KOSM_AUDIO_CAPTURE_RING_OFF as usize);
    let cap = KOSM_AUDIO_CAPTURE_RING_CAP as usize;
    let mask = cap - 1;
    let data_off = KOSM_AUDIO_CAPTURE_RING_OFF as usize + KOSM_AUDIO_RING_DATA_OFF as usize;
    let data_ptr = shm.ptr_at(data_off, cap).expect("capture ring data");

    let head = ring.head.load(Ordering::Acquire);
    let tail = ring.tail.load(Ordering::Relaxed);
    let avail = head.wrapping_sub(tail) as usize;
    let to_read = avail.min(max_bytes);
    let mut out = vec![0u8; to_read];
    if to_read == 0 {
        return out;
    }

    let pos = (tail as usize) & mask;
    let first = to_read.min(cap - pos);
    let second = to_read - first;
    // SAFETY: `pos + first <= cap` and `second <= cap` inside the mapped capture buffer.
    unsafe {
        shm_read_bytes(data_ptr.add(pos), &mut out[..first]);
        if second > 0 {
            shm_read_bytes(data_ptr, &mut out[first..]);
        }
    }
    ring.tail.store(tail.wrapping_add(to_read as u64), Ordering::Release);
    out
}

fn recv_raw_reply(sock_fd: RawFd, timeout: Duration) -> AsupRepMsg {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; ASUP_MSG_BYTES];
    let mut used = 0usize;
    while used < ASUP_MSG_BYTES {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for AsupRepMsg");
        assert!(poll_fd(sock_fd, libc::POLLIN, rem).unwrap());
        match recv_msg_with_fds(sock_fd, &mut buf[used..], 0).unwrap() {
            RecvMsgOutcome::WouldBlock => continue,
            RecvMsgOutcome::Eof => panic!("unexpected EOF waiting for AsupRepMsg"),
            RecvMsgOutcome::FatalCtrunc => panic!("unexpected MSG_CTRUNC waiting for AsupRepMsg"),
            RecvMsgOutcome::Data { bytes, .. } => used += bytes,
        }
    }
    AsupRepMsg::from_bytes(&buf)
}

#[cfg(target_os = "macos")]
fn enter_seatbelt_profile(profile: &str) {
    type InitWithParams =
        unsafe extern "C" fn(*const c_char, u64, *const *const c_char, *mut *mut c_char) -> c_int;
    // SAFETY: looking up libSystem's `sandbox_init_with_parameters`.
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_init_with_parameters".as_ptr()) };
    assert!(!sym.is_null(), "sandbox_init_with_parameters unavailable");
    // SAFETY: symbol signature is stable across macOS 10.5–27.
    let init: InitWithParams = unsafe { std::mem::transmute::<*mut c_void, InitWithParams>(sym) };
    let c_prof = CString::new(profile).expect("profile CString");
    let params: [*const c_char; 1] = [std::ptr::null()];
    let mut err_buf: *mut c_char = std::ptr::null_mut();
    // SAFETY: NUL-terminated profile and null-terminated params array.
    let rc = unsafe { init(c_prof.as_ptr(), 0, params.as_ptr(), &raw mut err_buf) };
    assert_eq!(rc, 0, "entering Seatbelt failed");
}

#[cfg(target_os = "macos")]
fn wait_for_stdout_marker(child_out: &mut std::process::ChildStdout, marker: &[u8]) -> bool {
    let mut acc = Vec::new();
    let mut chunk = [0u8; 256];
    while acc.len() < 4096 {
        let n = child_out.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        acc.extend_from_slice(&chunk[..n]);
        if acc.windows(marker.len()).any(|w| w == marker) {
            return true;
        }
    }
    false
}

#[test]
fn produce_capture_frames_formats_wrap_and_three_way_security_gate() {
    let dir = TempHelperDir::new("cap_unit");
    let cfg = AudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 204,
        initial_muted: false,
        enable_capture: true,
    };
    let (shm, _, _) = init_audio_shm(dir.path(), &cfg).unwrap();
    let audio_shm = AudioShm::Region(Arc::clone(&shm));
    let cap_irqs = Arc::new(AtomicU64::new(0));
    let cap_c = Arc::clone(&cap_irqs);
    let callbacks = HostCallbacks {
        raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
            if vec == u32::from(KOSM_BUS_MSIX_AUDIO_CAPTURE) {
                cap_c.fetch_add(1, Ordering::Relaxed);
            }
        })),
        ..HostCallbacks::default()
    };

    let mic_path = dir.path().join("mic.sock");
    let mut mic = MicIngest::bind(mic_path.clone()).unwrap();
    let hdr = shm.audio_header();
    let ring = shm.ring_hdr_at(KOSM_AUDIO_CAPTURE_RING_OFF as usize);
    ring.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Release);
    hdr.capture_period_frames.store(64, Ordering::Release);

    // Position near capture ring wrap boundary.
    let cap = u64::from(KOSM_AUDIO_CAPTURE_RING_CAP);
    let wrap_start = cap - 8;
    ring.head.store(wrap_start, Ordering::Relaxed);
    ring.tail.store(wrap_start, Ordering::Relaxed);
    let mut cap_state = CaptureRingState { head: wrap_start, ..CaptureRingState::default() };

    // Gate check 1: viewer connected + enable_capture=true, but guest capture_active == 0 -> exact +0!
    let mut viewer = UnixStream::connect(&mic_path).unwrap();
    assert!(mic.on_listener_readable().is_some());
    let samples_in = [16384i16, -16384i16, 8192i16, -8192i16];
    let bytes_in: Vec<u8> = samples_in.iter().flat_map(|s| s.to_le_bytes()).collect();
    viewer.write_all(&bytes_in).unwrap();
    assert!(wait_until(Duration::from_secs(1), || {
        let _ = mic.on_client_readable();
        mic.buffered_bytes() == bytes_in.len()
    }));

    hdr.capture_channels.store(1, Ordering::Release);
    hdr.capture_format.store(KOSM_AUDIO_FMT_S16_LE, Ordering::Release);
    hdr.capture_active.store(0, Ordering::Release);
    produce_capture_frames(&audio_shm, &callbacks, 4, &mut cap_state, 2, true, Some(&mut mic));
    assert_eq!(read_capture_bytes(&shm, 64), vec![0u8; 8]);
    assert_eq!(mic.buffered_bytes(), bytes_in.len(), "gated call must not consume mic samples");

    // Gate check 2: capture_active == 1 + viewer connected, but enable_capture == false -> exact +0!
    hdr.capture_active.store(1, Ordering::Release);
    produce_capture_frames(&audio_shm, &callbacks, 4, &mut cap_state, 2, false, Some(&mut mic));
    assert_eq!(read_capture_bytes(&shm, 64), vec![0u8; 8]);
    assert_eq!(mic.buffered_bytes(), bytes_in.len());

    // All 3 gates open: mono S16_LE across wrap boundary + underrun tail padded with +0!
    produce_capture_frames(&audio_shm, &callbacks, 6, &mut cap_state, 2, true, Some(&mut mic));
    let mono_s16 = read_capture_bytes(&shm, 64);
    assert_eq!(mono_s16.len(), 12);
    let got_mono_s16: Vec<i16> = mono_s16.as_chunks::<2>().0.iter().map(|&c| i16::from_le_bytes(c)).collect();
    assert_eq!(got_mono_s16, vec![16384, -16384, 8192, -8192, 0, 0]);

    // Stereo S16_LE (L = R = s):
    viewer.write_all(&bytes_in).unwrap();
    assert!(wait_until(Duration::from_secs(1), || {
        let _ = mic.on_client_readable();
        mic.buffered_bytes() == bytes_in.len()
    }));
    hdr.capture_channels.store(2, Ordering::Release);
    hdr.capture_format.store(KOSM_AUDIO_FMT_S16_LE, Ordering::Release);
    produce_capture_frames(&audio_shm, &callbacks, 4, &mut cap_state, 2, true, Some(&mut mic));
    let stereo_s16 = read_capture_bytes(&shm, 64);
    let got_stereo_s16: Vec<i16> =
        stereo_s16.as_chunks::<2>().0.iter().map(|&c| i16::from_le_bytes(c)).collect();
    assert_eq!(got_stereo_s16, vec![16384, 16384, -16384, -16384, 8192, 8192, -8192, -8192]);

    // Mono F32_LE (`f32::from(s) / 32768.0`):
    viewer.write_all(&bytes_in).unwrap();
    assert!(wait_until(Duration::from_secs(1), || {
        let _ = mic.on_client_readable();
        mic.buffered_bytes() == bytes_in.len()
    }));
    hdr.capture_channels.store(1, Ordering::Release);
    hdr.capture_format.store(KOSM_AUDIO_FMT_F32_LE, Ordering::Release);
    produce_capture_frames(&audio_shm, &callbacks, 4, &mut cap_state, 2, true, Some(&mut mic));
    let mono_f32 = read_capture_bytes(&shm, 64);
    let got_mono_f32: Vec<f32> = mono_f32.as_chunks::<4>().0.iter().map(|&c| f32::from_le_bytes(c)).collect();
    assert_eq!(got_mono_f32, vec![0.5, -0.5, 0.25, -0.25]);

    // Stereo F32_LE (`L = R = f32::from(s) / 32768.0`) + underrun exact +0.0:
    viewer.write_all(&bytes_in).unwrap();
    assert!(wait_until(Duration::from_secs(1), || {
        let _ = mic.on_client_readable();
        mic.buffered_bytes() == bytes_in.len()
    }));
    hdr.capture_channels.store(2, Ordering::Release);
    hdr.capture_format.store(KOSM_AUDIO_FMT_F32_LE, Ordering::Release);
    produce_capture_frames(&audio_shm, &callbacks, 5, &mut cap_state, 2, true, Some(&mut mic));
    let stereo_f32 = read_capture_bytes(&shm, 128);
    let got_stereo_f32: Vec<f32> =
        stereo_f32.as_chunks::<4>().0.iter().map(|&c| f32::from_le_bytes(c)).collect();
    assert_eq!(got_stereo_f32, vec![0.5, 0.5, -0.5, -0.5, 0.25, 0.25, -0.25, -0.25, 0.0, 0.0]);
    assert_eq!(got_stereo_f32[8].to_bits(), 0);
    assert_eq!(got_stereo_f32[9].to_bits(), 0);
}

#[test]
fn helper_e2e_playback_mixer_vm_state_reset_and_mic_capture() {
    let dir = TempHelperDir::new("e2e");
    let helper_sock = dir.path().join("audio-sup.sock");
    let mic_sock = dir.path().join("mic.sock");

    let server = AudioHelperServer::start_with_backend(
        AudioHelperConfig {
            socket_path: helper_sock.clone(),
            mic_socket_path: Some(mic_sock.clone()),
            sample_rate: 48_000,
            channels: 2,
            initial_volume: 180,
            initial_muted: false,
            enable_capture: true,
        },
        BackendPreference::SoftwareSinkOnly,
        150_000_000,
    )
    .expect("start AudioHelperServer");

    assert_eq!(server.socket_path(), helper_sock.as_path());
    assert_eq!(server.mic_socket_path(), Some(mic_sock.as_path()));
    assert_eq!(std::fs::symlink_metadata(&helper_sock).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::symlink_metadata(&mic_sock).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!server.is_vmm_connected());
    assert!(!server.is_mic_connected());

    let pb_irqs = Arc::new(AtomicU64::new(0));
    let cap_irqs = Arc::new(AtomicU64::new(0));
    let pb_c = Arc::clone(&pb_irqs);
    let cap_c = Arc::clone(&cap_irqs);
    let callbacks = Arc::new(HostCallbacks {
        raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
            if vec == u32::from(KOSM_BUS_MSIX_AUDIO_PLAYBACK) {
                pb_c.fetch_add(1, Ordering::Relaxed);
            } else if vec == u32::from(KOSM_BUS_MSIX_AUDIO_CAPTURE) {
                cap_c.fetch_add(1, Ordering::Relaxed);
            }
        })),
        ..HostCallbacks::default()
    });

    let cfg = AudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 180,
        initial_muted: false,
        enable_capture: true,
    };
    let svc = AudioService::start_with_helper(dir.path(), &cfg, &helper_sock, callbacks)
        .expect("start_with_helper");
    assert!(server.is_vmm_connected());
    assert!(svc.doorbell_write_fd(KOSM_AUDIO_QUEUE_PLAYBACK).is_some());
    assert!(svc.doorbell_write_fd(KOSM_AUDIO_QUEUE_CAPTURE).is_some());

    let hdr = svc.shm.audio_header();
    assert_eq!(hdr.host_playback_running.load(Ordering::Acquire), 0);
    assert_eq!(hdr.host_capture_running.load(Ordering::Acquire), 0);

    // 1. Authoritative mixer lives in helper; guest tampering with BAR 4 SHM is ignored!
    assert_eq!(svc.mixer(false, 0, false), (180, false));
    assert_eq!(svc.mixer(true, 96, true), (96, true));
    hdr.mixer_muted.store(0, Ordering::Release);
    hdr.mixer_volume.store(255, Ordering::Release);
    assert_eq!(svc.mixer(false, 0, false), (96, true));

    // 2. Playback doorbell -> helper consumes PCM -> 1-byte IRQ pipe -> MSI-X 24!
    let mut pcm = Vec::with_capacity(1024 * 4);
    for _ in 0..1024 {
        pcm.extend_from_slice(&2048i16.to_le_bytes());
        pcm.extend_from_slice(&(-2048i16).to_le_bytes());
    }
    hdr.playback_period_frames.store(256, Ordering::Release);
    write_playback_bytes(&svc.shm, &pcm);
    hdr.playback_active.store(1, Ordering::Release);
    svc.kick_doorbell(KOSM_AUDIO_QUEUE_PLAYBACK);

    assert!(wait_until(Duration::from_secs(2), || {
        hdr.host_playback_running.load(Ordering::Acquire) == 1
            && hdr.playback_frames_consumed.load(Ordering::Acquire) >= 1024
            && pb_irqs.load(Ordering::Relaxed) >= 1
    }));

    // 3. Synchronous VM pause / resume RPC stops and resumes playback immediately.
    svc.vm_state_change(false);
    assert_eq!(hdr.host_playback_running.load(Ordering::Acquire), 0);
    svc.vm_state_change(true);
    assert_eq!(hdr.host_playback_running.load(Ordering::Acquire), 1);

    // 4. Reset RPC stops playback, clears active flags, and re-mirrors helper mixer to BAR 4.
    svc.reset();
    assert_eq!(hdr.host_playback_running.load(Ordering::Acquire), 0);
    assert_eq!(hdr.playback_active.load(Ordering::Acquire), 0);
    assert_eq!(hdr.mixer_volume.load(Ordering::Acquire), 96);
    assert_eq!(hdr.mixer_muted.load(Ordering::Acquire), 1);

    // 5. Host-gated mic.sock capture through the helper:
    //    disconnected -> exact +0 silence; connected -> live PCM; disconnected -> exact +0 silence!
    hdr.capture_period_frames.store(64, Ordering::Release);
    hdr.capture_channels.store(2, Ordering::Release);
    hdr.capture_format.store(KOSM_AUDIO_FMT_F32_LE, Ordering::Release);
    hdr.capture_active.store(1, Ordering::Release);
    svc.kick_doorbell(KOSM_AUDIO_QUEUE_CAPTURE);

    assert!(wait_until(Duration::from_secs(2), || {
        hdr.capture_frames_produced.load(Ordering::Acquire) >= 256 && cap_irqs.load(Ordering::Relaxed) >= 1
    }));
    let silent = read_capture_bytes(&svc.shm, 64 * 1024);
    assert!(!silent.is_empty() && silent.iter().all(|&b| b == 0));

    let mut viewer = UnixStream::connect(&mic_sock).expect("connect mic.sock on helper");
    assert!(wait_until(Duration::from_secs(1), || server.is_mic_connected()));
    let tone: Vec<u8> = (0..1024).flat_map(|_| (-16384i16).to_le_bytes()).collect();
    viewer.write_all(&tone).unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || {
            let bytes = read_capture_bytes(&svc.shm, 8192);
            bytes.as_chunks::<8>().0.iter().any(|c| {
                let l = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let r = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
                (l + 0.5).abs() < 1e-6 && (r + 0.5).abs() < 1e-6
            })
        }),
        "helper did not deliver live mic PCM into guest capture ring"
    );

    drop(viewer);
    assert!(wait_until(Duration::from_secs(1), || !server.is_mic_connected()));
    let _ = read_capture_bytes(&svc.shm, KOSM_AUDIO_CAPTURE_RING_CAP as usize);
    assert!(wait_until(Duration::from_secs(1), || {
        let bytes = read_capture_bytes(&svc.shm, 4096);
        bytes.len() >= 64 * 8 && bytes.iter().all(|&b| b == 0)
    }));

    // 6. Drop VMM client -> helper cleans up session; drop helper -> unlinks both sockets.
    drop(svc);
    assert!(wait_until(Duration::from_secs(2), || !server.is_vmm_connected()));
    drop(server);
    assert!(!helper_sock.exists(), "AudioHelperServer::drop must unlink audio-sup.sock");
    assert!(!mic_sock.exists(), "AudioHelperServer::drop must unlink mic.sock");
}

#[test]
fn helper_security_rejects_bad_fds_symlink_second_client_and_capture_escalation() {
    let dir = TempHelperDir::new("sec");

    // 1. Symlink rejection on bind and client connect.
    let sym = dir.path().join("sym-audio.sock");
    std::os::unix::fs::symlink(dir.path().join("nope.sock"), &sym).unwrap();
    let bind_err = AudioHelperServer::bind(AudioHelperConfig {
        socket_path: sym.clone(),
        mic_socket_path: None,
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 204,
        initial_muted: false,
        enable_capture: false,
    })
    .err()
    .unwrap();
    assert_eq!(bind_err.kind(), io::ErrorKind::PermissionDenied);

    let connect_err = AudioService::start_with_helper(
        dir.path(),
        &AudioConfig::default(),
        &sym,
        Arc::new(HostCallbacks::default()),
    )
    .err()
    .unwrap();
    assert_eq!(connect_err.kind(), io::ErrorKind::PermissionDenied);

    // 2. Host disabled capture: mic.sock must NOT be bound, and VMM cannot escalate capture!
    let helper_sock = dir.path().join("audio-sup.sock");
    let mic_sock = dir.path().join("mic.sock");
    let server = AudioHelperServer::start_with_backend(
        AudioHelperConfig {
            socket_path: helper_sock.clone(),
            mic_socket_path: Some(mic_sock.clone()),
            sample_rate: 48_000,
            channels: 2,
            initial_volume: 204,
            initial_muted: true,
            enable_capture: false,
        },
        BackendPreference::SoftwareSinkOnly,
        SILENCE_TIMEOUT_NS,
    )
    .unwrap();
    assert!(!mic_sock.exists(), "mic.sock must not be bound when enable_capture == false");
    assert!(server.mic_socket_path().is_none());

    // 3. Reject non-PSHM file FD (regular file of exact 2 MiB size) sent in HELLO!
    let fake_file = dir.path().join("not_pshm.bin");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&fake_file)
        .unwrap();
    file.set_len(KOSM_BUS_BAR4_AUDIO_SIZE).unwrap();
    let (pb_rd, _pb_wr) = PipePair::new().unwrap().into_fds();
    let (cap_rd, _cap_wr) = PipePair::new().unwrap().into_fds();
    let (_irq_rd, irq_wr) = PipePair::new().unwrap().into_fds();

    let bad_client = UnixStream::connect(&helper_sock).unwrap();
    let hello = AsupReqMsg::hello(48_000, 2, 204, true, true).to_bytes();
    let sent = send_msg_with_fds(
        bad_client.as_raw_fd(),
        &hello,
        &[file.as_raw_fd(), pb_rd.as_raw_fd(), cap_rd.as_raw_fd(), irq_wr.as_raw_fd()],
    )
    .unwrap();
    assert_eq!(sent, SendMsgOutcome::Sent);
    let rep = recv_raw_reply(bad_client.as_raw_fd(), Duration::from_secs(2));
    assert_eq!(rep.kind, ASUP_REP_ERROR, "non-PSHM FD must be rejected with ASUP_REP_ERROR");
    drop(bad_client);

    // 4. Reject HELLO with fewer than 4 FDs.
    let bad_client2 = UnixStream::connect(&helper_sock).unwrap();
    let sent2 = send_msg_with_fds(bad_client2.as_raw_fd(), &hello, &[pb_rd.as_raw_fd()]).unwrap();
    assert_eq!(sent2, SendMsgOutcome::Sent);
    let rep2 = recv_raw_reply(bad_client2.as_raw_fd(), Duration::from_secs(2));
    assert_eq!(rep2.kind, ASUP_REP_ERROR);
    drop(bad_client2);

    // 5. Connect real VMM requesting enable_capture: true -> host keeps capture OFF, and
    //    second concurrent VMM connection is cleanly closed!
    let vmm_cfg = AudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 128,
        initial_muted: true,
        enable_capture: true,
    };
    let svc = AudioService::start_with_helper(
        dir.path(),
        &vmm_cfg,
        &helper_sock,
        Arc::new(HostCallbacks::default()),
    )
    .unwrap();
    let hdr = svc.shm.audio_header();
    assert_eq!(hdr.capabilities.load(Ordering::Acquire) & KOSM_AUDIO_CAP_CAPTURE, 0);
    hdr.capture_active.store(1, Ordering::Release);
    svc.kick_doorbell(KOSM_AUDIO_QUEUE_CAPTURE);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(hdr.host_capture_running.load(Ordering::Acquire), 0);
    assert_eq!(hdr.capture_frames_produced.load(Ordering::Acquire), 0);

    // Second concurrent VMM client is rejected cleanly while `svc` is connected.
    let mut second = UnixStream::connect(&helper_sock).unwrap();
    let _ = second.set_read_timeout(Some(Duration::from_secs(1)));
    let mut probe = [0u8; 4];
    assert_eq!(second.read(&mut probe).unwrap_or(0), 0);
}

#[cfg(target_os = "macos")]
#[test]
fn helper_vmm_operates_inside_deny_default_seatbelt() {
    let dir = TempHelperDir::new("vmm_sb");
    let helper_sock = dir.path().join("audio-sup.sock");
    let mic_sock = dir.path().join("mic.sock");

    let _server = AudioHelperServer::start_with_backend(
        AudioHelperConfig {
            socket_path: helper_sock.clone(),
            mic_socket_path: Some(mic_sock.clone()),
            sample_rate: 48_000,
            channels: 2,
            initial_volume: 150,
            initial_muted: false,
            enable_capture: true,
        },
        BackendPreference::SoftwareSinkOnly,
        SILENCE_TIMEOUT_NS,
    )
    .expect("start unconfined AudioHelperServer");

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args(["--exact", "audio::helper_tests::helper_vmm_seatbelt_child_helper", "--nocapture"])
        .env(SUBPROC_VMM_SOCK_ENV, &helper_sock)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sandboxed VMM audio child");

    let mut child_out = child.stdout.take().expect("child stdout");
    assert!(wait_for_stdout_marker(&mut child_out, b"VMM_SEATBELT_ACTIVE"));

    // Stream live mic PCM from the unconfined host into the helper while VMM is trapped in Seatbelt!
    let mut viewer = UnixStream::connect(&mic_sock).expect("connect mic.sock");
    let tone: Vec<u8> = (0..2048).flat_map(|_| 16384i16.to_le_bytes()).collect();
    viewer.write_all(&tone).unwrap();

    let status = child.wait().expect("wait sandboxed VMM child");
    assert!(status.success(), "sandboxed VMM AudioHelperClient child failed: {status}");
    drop(viewer);
}

#[cfg(target_os = "macos")]
#[test]
fn helper_vmm_seatbelt_child_helper() {
    let Ok(sock_env) = std::env::var(SUBPROC_VMM_SOCK_ENV) else {
        return;
    };
    let sock_path = PathBuf::from(sock_env);

    let pb_irqs = Arc::new(AtomicU64::new(0));
    let cap_irqs = Arc::new(AtomicU64::new(0));
    let pb_c = Arc::clone(&pb_irqs);
    let cap_c = Arc::clone(&cap_irqs);
    let callbacks = Arc::new(HostCallbacks {
        raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
            if vec == u32::from(KOSM_BUS_MSIX_AUDIO_PLAYBACK) {
                pb_c.fetch_add(1, Ordering::Relaxed);
            } else if vec == u32::from(KOSM_BUS_MSIX_AUDIO_CAPTURE) {
                cap_c.fetch_add(1, Ordering::Relaxed);
            }
        })),
        ..HostCallbacks::default()
    });

    let cfg = AudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 150,
        initial_muted: false,
        enable_capture: true,
    };
    let svc = AudioService::start_with_helper(sock_path.parent().unwrap(), &cfg, &sock_path, callbacks)
        .expect("connect AudioService::start_with_helper");

    // Enter pure `(deny default)` Seatbelt — zero CoreAudio Mach lookups, zero FS, zero sockets!
    enter_seatbelt_profile("(version 1)\n(deny default)\n");
    assert_eq!(std::fs::File::open("/etc/passwd").unwrap_err().kind(), io::ErrorKind::PermissionDenied);

    println!("VMM_SEATBELT_ACTIVE");
    let _ = std::io::stdout().flush();

    // Mixer RPCs, playback + MSI-X 24, VM pause/resume, reset, and mic capture + MSI-X 25 all work!
    assert_eq!(svc.mixer(false, 0, false), (150, false));
    assert_eq!(svc.mixer(true, 64, true), (64, true));
    assert_eq!(svc.mixer(false, 0, false), (64, true));

    let hdr = svc.shm.audio_header();
    hdr.playback_period_frames.store(128, Ordering::Release);
    let pcm: Vec<u8> =
        (0..512).flat_map(|_| [1000i16.to_le_bytes(), (-1000i16).to_le_bytes()].concat()).collect();
    write_playback_bytes(&svc.shm, &pcm);
    hdr.playback_active.store(1, Ordering::Release);
    svc.kick_doorbell(KOSM_AUDIO_QUEUE_PLAYBACK);
    assert!(wait_until(Duration::from_secs(2), || {
        hdr.playback_frames_consumed.load(Ordering::Acquire) >= 512 && pb_irqs.load(Ordering::Relaxed) >= 1
    }));

    svc.vm_state_change(false);
    assert_eq!(hdr.host_playback_running.load(Ordering::Acquire), 0);
    svc.vm_state_change(true);
    assert_eq!(hdr.host_playback_running.load(Ordering::Acquire), 1);
    svc.reset();
    assert_eq!(hdr.host_playback_running.load(Ordering::Acquire), 0);

    // Capture live mic PCM streamed by unconfined parent!
    hdr.capture_period_frames.store(64, Ordering::Release);
    hdr.capture_channels.store(1, Ordering::Release);
    hdr.capture_format.store(KOSM_AUDIO_FMT_S16_LE, Ordering::Release);
    hdr.capture_active.store(1, Ordering::Release);
    svc.kick_doorbell(KOSM_AUDIO_QUEUE_CAPTURE);
    assert!(
        wait_until(Duration::from_secs(3), || {
            let bytes = read_capture_bytes(&svc.shm, 8192);
            cap_irqs.load(Ordering::Relaxed) >= 1
                && bytes.as_chunks::<2>().0.iter().any(|&c| i16::from_le_bytes(c) == 16384)
        }),
        "sandboxed VMM did not receive mic PCM from AudioHelperServer"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn bound_audio_helper_runs_inside_seatbelt_without_file_write_create() {
    let dir = TempHelperDir::new("hlp_sb");
    let helper_sock = dir.path().join("audio-sup.sock");
    let mic_sock = dir.path().join("mic.sock");

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args(["--exact", "audio::helper_tests::bound_helper_seatbelt_child_helper", "--nocapture"])
        .env(SUBPROC_HELPER_DIR_ENV, dir.path())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sandboxed BoundAudioHelper child");

    let mut child_out = child.stdout.take().expect("child stdout");
    assert!(wait_for_stdout_marker(&mut child_out, b"HELPER_SEATBELT_ACTIVE"));

    let pb_irqs = Arc::new(AtomicU64::new(0));
    let cap_irqs = Arc::new(AtomicU64::new(0));
    let pb_c = Arc::clone(&pb_irqs);
    let cap_c = Arc::clone(&cap_irqs);
    let callbacks = Arc::new(HostCallbacks {
        raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
            if vec == u32::from(KOSM_BUS_MSIX_AUDIO_PLAYBACK) {
                pb_c.fetch_add(1, Ordering::Relaxed);
            } else if vec == u32::from(KOSM_BUS_MSIX_AUDIO_CAPTURE) {
                cap_c.fetch_add(1, Ordering::Relaxed);
            }
        })),
        ..HostCallbacks::default()
    });

    let cfg = AudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 120,
        initial_muted: false,
        enable_capture: true,
    };
    let svc = AudioService::start_with_helper(dir.path(), &cfg, &helper_sock, callbacks)
        .expect("connect to sandboxed BoundAudioHelper");

    assert_eq!(svc.mixer(false, 0, false), (120, false));
    assert_eq!(svc.mixer(true, 42, true), (42, true));

    let hdr = svc.shm.audio_header();
    hdr.playback_period_frames.store(128, Ordering::Release);
    let pcm: Vec<u8> =
        (0..512).flat_map(|_| [2000i16.to_le_bytes(), 2000i16.to_le_bytes()].concat()).collect();
    write_playback_bytes(&svc.shm, &pcm);
    hdr.playback_active.store(1, Ordering::Release);
    svc.kick_doorbell(KOSM_AUDIO_QUEUE_PLAYBACK);
    assert!(wait_until(Duration::from_secs(2), || {
        hdr.playback_frames_consumed.load(Ordering::Acquire) >= 512 && pb_irqs.load(Ordering::Relaxed) >= 1
    }));

    // Stream mic PCM into the Seatbelt-jailed helper!
    let mut viewer = UnixStream::connect(&mic_sock).expect("connect mic.sock on jailed helper");
    let tone: Vec<u8> = (0..1024).flat_map(|_| 8192i16.to_le_bytes()).collect();
    viewer.write_all(&tone).unwrap();
    hdr.capture_period_frames.store(64, Ordering::Release);
    hdr.capture_channels.store(1, Ordering::Release);
    hdr.capture_format.store(KOSM_AUDIO_FMT_S16_LE, Ordering::Release);
    hdr.capture_active.store(1, Ordering::Release);
    svc.kick_doorbell(KOSM_AUDIO_QUEUE_CAPTURE);
    assert!(wait_until(Duration::from_secs(2), || {
        let bytes = read_capture_bytes(&svc.shm, 8192);
        cap_irqs.load(Ordering::Relaxed) >= 1
            && bytes.as_chunks::<2>().0.iter().any(|&c| i16::from_le_bytes(c) == 8192)
    }));

    // Drop VMM client -> jailed `bound.run()` exits cleanly and unlinks both sockets!
    drop(viewer);
    drop(svc);
    let status = child.wait().expect("wait jailed BoundAudioHelper child");
    assert!(status.success(), "jailed BoundAudioHelper child failed: {status}");
    assert!(!helper_sock.exists(), "jailed helper did not unlink audio-sup.sock");
    assert!(!mic_sock.exists(), "jailed helper did not unlink mic.sock");
}

#[cfg(target_os = "macos")]
#[test]
fn bound_helper_seatbelt_child_helper() {
    let Ok(dir_env) = std::env::var(SUBPROC_HELPER_DIR_ENV) else {
        return;
    };
    let dir = PathBuf::from(dir_env);
    let helper_sock = dir.join("audio-sup.sock");
    let mic_sock = dir.join("mic.sock");

    // 1. Bind both sockets BEFORE entering Seatbelt.
    let bound = AudioHelperServer::bind(AudioHelperConfig {
        socket_path: helper_sock.clone(),
        mic_socket_path: Some(mic_sock.clone()),
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 120,
        initial_muted: false,
        enable_capture: true,
    })
    .expect("bind BoundAudioHelper")
    .with_backend(BackendPreference::SoftwareSinkOnly);

    // 2. Enter strict `(deny default)` Seatbelt allowing ONLY unlink of the two pre-bound
    //    socket paths — ZERO `file-write-create`!
    let real_dir = std::fs::canonicalize(&dir).expect("canonicalize dir");
    let real_helper = real_dir.join("audio-sup.sock");
    let real_mic = real_dir.join("mic.sock");
    let profile = format!(
        "(version 1)\n(deny default)\n\
         (allow file-write-unlink (literal \"{}\"))\n\
         (allow file-write-unlink (literal \"{}\"))\n",
        real_helper.display(),
        real_mic.display()
    );
    enter_seatbelt_profile(&profile);

    // Verify `file-write-create` is strictly denied inside Seatbelt.
    assert_eq!(
        std::fs::File::create(real_dir.join("forbidden.txt")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    println!("HELPER_SEATBELT_ACTIVE");
    let _ = std::io::stdout().flush();

    // 3. Run inside Seatbelt until VMM disconnects; Drop unlinks both sockets cleanly!
    bound.run().expect("bound.run inside Seatbelt");
}

fn send_oversized_audio_fds(
    sock_fd: RawFd,
    payload: &[u8; ASUP_MSG_BYTES],
    fd_to_repeat: RawFd,
    count: usize,
) {
    let fds = vec![fd_to_repeat; count];
    let fd_bytes = std::mem::size_of_val(fds.as_slice()) as libc::c_uint;
    // SAFETY: `CMSG_SPACE` and `CMSG_LEN` are pure arithmetic helpers.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    // SAFETY: pure arithmetic helper.
    let cmsg_len = unsafe { libc::CMSG_LEN(fd_bytes) } as libc::socklen_t;

    #[repr(C, align(8))]
    struct BigCmsg([u8; 256]);
    assert!(cmsg_space <= std::mem::size_of::<BigCmsg>());
    let mut ctrl = BigCmsg([0u8; 256]);
    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
    // SAFETY: zero-initializing `msghdr` before populating stack buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    // SAFETY: writing `SOL_SOCKET`/`SCM_RIGHTS` header + `count` FDs into `ctrl`.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        assert!(!cmsg.is_null());
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = cmsg_len as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fd_bytes as usize);
        let sent = libc::sendmsg(sock_fd, &msg, crate::shm::SEND_FLAGS);
        assert_eq!(sent, payload.len() as isize, "oversized sendmsg failed: {}", io::Error::last_os_error());
    }
}

#[test]
fn helper_msg_ctrunc_detected_and_terminates_server_immediately() {
    let pipe = PipePair::new().unwrap();
    let hello = AsupReqMsg::hello(48_000, 2, 204, false, false).to_bytes();

    // 1. Direct protocol check on UnixStream::pair() with 32 FDs -> FatalCtrunc!
    let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
    send_oversized_audio_fds(tx.as_raw_fd(), &hello, pipe.read_fd(), 32);
    let mut buf = [0u8; ASUP_MSG_BYTES];
    let outcome = recv_msg_with_fds(rx.as_raw_fd(), &mut buf, 4).expect("recv_msg_with_fds");
    assert!(
        matches!(outcome, RecvMsgOutcome::FatalCtrunc),
        "expected FatalCtrunc on 32-FD SCM_RIGHTS, got {outcome:?}"
    );

    // 2. Background AudioHelperServer terminates immediately on MSG_CTRUNC and unlinks socket!
    let dir = TempHelperDir::new("ctrunc");
    let helper_sock = dir.path().join("audio-sup.sock");
    let server = AudioHelperServer::start_with_backend(
        AudioHelperConfig {
            socket_path: helper_sock.clone(),
            mic_socket_path: None,
            sample_rate: 48_000,
            channels: 2,
            initial_volume: 204,
            initial_muted: false,
            enable_capture: false,
        },
        BackendPreference::SoftwareSinkOnly,
        SILENCE_TIMEOUT_NS,
    )
    .expect("start audio helper");

    let attacker = UnixStream::connect(&helper_sock).expect("connect attacker");
    send_oversized_audio_fds(attacker.as_raw_fd(), &hello, pipe.read_fd(), 32);

    assert!(
        wait_until(Duration::from_secs(2), || server.is_finished()),
        "AudioHelperServer did not terminate immediately on MSG_CTRUNC"
    );
    assert!(server.exited_due_to_ctrunc());
    assert!(!helper_sock.exists(), "terminated AudioHelperServer must unlink audio-sup.sock");
    drop(server);

    // 3. Synchronous BoundAudioHelper::run() returns Err(InvalidData) on MSG_CTRUNC!
    let sync_sock = dir.path().join("audio-sync-ctrunc.sock");
    let bound = AudioHelperServer::bind(AudioHelperConfig {
        socket_path: sync_sock.clone(),
        mic_socket_path: None,
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 204,
        initial_muted: false,
        enable_capture: false,
    })
    .expect("bind BoundAudioHelper")
    .with_backend(BackendPreference::SoftwareSinkOnly);

    let sock_for_thread = sync_sock.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let attacker_thread = thread::spawn(move || {
        let p = PipePair::new().unwrap();
        let client = UnixStream::connect(&sock_for_thread).expect("connect sync attacker");
        send_oversized_audio_fds(client.as_raw_fd(), &hello, p.read_fd(), 32);
        // Keep `client` open until `bound.run()` accepts and processes the message.
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
        drop(client);
    });

    let err = bound.run().expect_err("BoundAudioHelper::run must fail on MSG_CTRUNC");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let _ = done_tx.send(());
    attacker_thread.join().unwrap();
    assert!(!sync_sock.exists());
}
