// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Real-kernel Linux integration tests for the compiled `guesthouse-kosm-helper` binary:
//! CLI parity (`--version`, `--help`, `usb-helper`), Landlock + `kosm_net_helper*` /
//! `kosm_audio_helper` / `kosm_usb_helper` seccomp enforcement, `--tap-fd` & `--bridge-helper`
//! TAP handover, `fs-supervisor` pre-bind Landlock + seccomp confinement, and `swtpm-jail`
//! Landlock + `filters::kosm_swtpm` `execv`.

#![cfg(target_os = "linux")]

mod files;
mod net;
mod swtpm;

use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_FS_SIZE, KOSM_BUS_BAR4_NET_SIZE, KOSM_BUS_MSIX_FS_NOTIFY, KOSM_BUS_MSIX_FS_REP,
    KOSM_BUS_MSIX_NET_RX_BASE, KOSM_BUS_MSIX_NET_TX_BASE, KOSM_FS_QUEUE_REQ, KOSM_FS_REP_RING_OFF,
    KOSM_FS_REQ_RING_OFF, KOSM_FS_RING_CAPACITY, KOSM_FS_RING_DESC_OFF, KOSM_FS_SLOT_BYTES,
    KOSM_NET_DESC_F_DATA_VALID, KOSM_NET_DESC_F_WRAPPED, KOSM_NET_MAGIC, KOSM_NET_RING_CTRL_OFF,
    KOSM_NET_RING_DESC_OFF, KOSM_NET_RING_ENTRIES, KosmFsRepDesc, KosmFsReqDesc, KosmNetDesc, KosmNetHeader,
    KosmNetRingCtrl, KosmRingHdr, fs_slot_offset,
};
use kosm_bus_host::audio::AudioService;
use kosm_bus_host::fs::FsService;
use kosm_bus_host::net::egress::EgressPolicy;
use kosm_bus_host::net::{NetHelperFrameBridge, NetService};
use kosm_bus_host::{AudioConfig, FsConfig, HostCallbacks, NetConfig, RaiseMsixHandler, UsbHelperClient};
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::thread;
use std::time::{Duration, Instant};

/// Linux `fchmodat2` (same number on every architecture; `libc` lacks it on some targets).
const SYS_FCHMODAT2: libc::c_long = 452;

/// `chmod`, or `fchmodat` where the kernel has no `chmod` (`aarch64`).
///
/// # Safety
/// Every path must be a valid NUL-terminated string.
unsafe fn sys_chmod(path: *const libc::c_char, mode: libc::mode_t) -> libc::c_long {
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(target_arch = "x86_64")]
    return unsafe { libc::syscall(libc::SYS_chmod, path, mode) };
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(not(target_arch = "x86_64"))]
    return unsafe { libc::syscall(libc::SYS_fchmodat, libc::AT_FDCWD, path, mode) };
}

const HELPER_BIN: &str = env!("CARGO_BIN_EXE_guesthouse-kosm-helper");
const SWTPM_PROBE_ENV: &str = "GH_LINUX_SWTPM_JAIL_PROBE";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/gh_kh_linux_{}_{}_{}",
            label,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700 temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> libc::pid_t {
        self.child.as_ref().expect("child present").id() as libc::pid_t
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.as_mut().expect("child present").try_wait().expect("try_wait")
    }

    fn send_sigterm(&self) {
        let pid = self.pid();
        // SAFETY: sending `SIGTERM` to our own live child process.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }

    fn wait_exit(mut self, timeout: Duration) -> ExitStatus {
        let mut child = self.child.take().expect("child present");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let out = child.wait_with_output().expect("wait_with_output");
                panic!(
                    "helper timed out waiting for exit\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn dump_early_exit(mut self, context: &str) -> ! {
        let child = self.child.take().expect("child present");
        let out = child.wait_with_output().expect("wait_with_output");
        panic!(
            "{context}: helper exited early ({})\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_socket(child: &mut ChildGuard, sock: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sock.exists() {
            return;
        }
        if child.try_wait().is_some() {
            let taken = std::mem::replace(child, ChildGuard { child: None });
            taken.dump_early_exit(&format!("waiting for {}", sock.display()));
        }
        thread::sleep(Duration::from_millis(10));
    }
    let taken = std::mem::replace(child, ChildGuard { child: None });
    taken.dump_early_exit(&format!("timed out waiting for {}", sock.display()));
}

fn proc_status_field(pid: libc::pid_t, key: &str) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return Some(rest.trim().to_owned());
        }
    }
    None
}

fn wait_for_jail_status(child: &mut ChildGuard, expect_seccomp: bool, timeout: Duration) {
    if !cfg!(target_arch = "x86_64") {
        return;
    }
    let pid = child.pid();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child.try_wait().is_some() {
            let taken = std::mem::replace(child, ChildGuard { child: None });
            taken.dump_early_exit("waiting for jail status");
        }
        let nnp = proc_status_field(pid, "NoNewPrivs:");
        let sec = proc_status_field(pid, "Seccomp:");
        let nnp_ok = nnp.as_deref() == Some("1");
        let sec_ok = !expect_seccomp || sec.as_deref() == Some("2");
        if nnp_ok && sec_ok {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "helper pid {pid} did not enter jail (NoNewPrivs={:?}, Seccomp={:?})",
        proc_status_field(pid, "NoNewPrivs:"),
        proc_status_field(pid, "Seccomp:")
    );
}

#[cfg(target_arch = "x86_64")]
fn kernel_supports_strict_jail() -> bool {
    let support = guesthouse_jail::Support::probe();
    support.landlock_abi >= 4 && support.seccomp
}

#[cfg(not(target_arch = "x86_64"))]
fn kernel_supports_strict_jail() -> bool {
    false
}

#[test]
fn version_help_and_usb_helper_cli() {
    let ver = Command::new(HELPER_BIN).arg("--version").output().expect("run --version");
    assert!(ver.status.success(), "--version failed: {:?}", ver.status);
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert!(ver_out.contains("guesthouse-kosm-helper"), "unexpected --version stdout: {ver_out}");
    assert!(ver_out.contains(env!("CARGO_PKG_VERSION")), "missing package version: {ver_out}");

    let help = Command::new(HELPER_BIN).arg("--help").output().expect("run --help");
    assert!(help.status.success(), "--help failed: {:?}", help.status);
    let help_out = String::from_utf8_lossy(&help.stdout);
    for token in [
        "fs-supervisor",
        "audio-helper",
        "net-helper",
        "usb-helper",
        "swtpm-jail",
        "--tap-fd",
        "--bridge-helper",
    ] {
        assert!(help_out.contains(token), "--help missing '{token}':\n{help_out}");
    }

    let usb_help =
        Command::new(HELPER_BIN).args(["usb-helper", "--help"]).output().expect("run usb-helper --help");
    assert!(usb_help.status.success(), "usb-helper --help failed: {:?}", usb_help.status);
    let usb_help_out = String::from_utf8_lossy(&usb_help.stdout);
    assert!(
        usb_help_out.contains("usb-helper") && usb_help_out.contains("--sock|--socket"),
        "unexpected usb-helper --help stdout:\n{usb_help_out}"
    );

    let usb_missing =
        Command::new(HELPER_BIN).arg("usb-helper").output().expect("run usb-helper without --sock");
    assert!(!usb_missing.status.success(), "usb-helper without --sock must exit non-zero");
    let usb_missing_err = String::from_utf8_lossy(&usb_missing.stderr);
    assert!(
        usb_missing_err.contains("usb-helper requires --sock/--socket <path>"),
        "unexpected usb-helper missing-flag stderr: {usb_missing_err}"
    );

    for flag in ["--sock", "--socket"] {
        let usb_missing_val = Command::new(HELPER_BIN)
            .args(["usb-helper", flag])
            .output()
            .expect("run usb-helper with dangling socket flag");
        assert!(!usb_missing_val.status.success(), "usb-helper {flag} without value must exit non-zero");
        let usb_missing_val_err = String::from_utf8_lossy(&usb_missing_val.stderr);
        assert!(
            usb_missing_val_err.contains(&format!("missing value for {flag}")),
            "unexpected usb-helper missing-value stderr for {flag}: {usb_missing_val_err}"
        );
    }

    let usb_unknown = Command::new(HELPER_BIN)
        .args(["usb-helper", "--bogus-flag"])
        .output()
        .expect("run usb-helper with unknown flag");
    assert!(!usb_unknown.status.success(), "usb-helper with unknown flag must exit non-zero");
    let usb_unknown_err = String::from_utf8_lossy(&usb_unknown.stderr);
    assert!(
        usb_unknown_err.contains("usb-helper: unknown flag '--bogus-flag'"),
        "unexpected usb-helper unknown-flag stderr: {usb_unknown_err}"
    );
}

#[test]
fn usb_helper_enters_jail_handles_client_protocol_and_sigterm() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("usb_jail");
    let sock = dir.path().join("usb-sup.sock");

    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args(["usb-helper", "--sock", sock.to_str().unwrap()])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn guesthouse-kosm-helper usb-helper"),
    );

    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    assert_eq!(fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let client = UsbHelperClient::connect(&sock).expect("connect UsbHelperClient to jailed usb-helper");
    let open_err = client
        .open("/dev/bus/usb/001/001", 0xffff, 0xffff)
        .expect_err("open on unavailable/non-matching USB device must return a protocol Err");
    assert!(!open_err.is_empty(), "expected non-empty protocol error message");
    assert!(
        !open_err.contains("usb-helper write failed")
            && !open_err.contains("usb-helper read failed")
            && !open_err.contains("usb-helper closed connection"),
        "expected framed protocol Err from jailed usb-helper, got transport error: {open_err}"
    );

    // Send a second RPC over the same connection to confirm the jailed helper stays alive and responsive.
    let reset_err =
        client.reset(999_999).expect_err("reset on unknown USB handle must return a protocol Err");
    assert!(
        !reset_err.is_empty()
            && !reset_err.contains("usb-helper write failed")
            && !reset_err.contains("usb-helper read failed")
            && !reset_err.contains("usb-helper closed connection"),
        "expected framed protocol Err to reset from jailed usb-helper, got: {reset_err}"
    );

    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "jailed usb-helper did not exit cleanly on SIGTERM: {status}");
    drop(client);
}

/// Started detached, it has no parent to take it down, so it ends when its VMM leaves.
#[test]
fn usb_helper_ends_with_its_vmm() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("usb_end");
    let sock = dir.path().join("usb-sup.sock");
    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args(["usb-helper", "--detached", "--sock", sock.to_str().unwrap()])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn guesthouse-kosm-helper usb-helper"),
    );
    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    let client = UsbHelperClient::connect(&sock).expect("connect to the usb-helper");
    client.reset(1).expect_err("no such device");
    drop(client);
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "the usb-helper failed when its VMM left: {status}");
}

#[test]
fn audio_helper_enters_jail_handles_handshake_mixer_and_sigterm() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("audio_jail");
    let sock = dir.path().join("audio-sup.sock");

    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args([
                "audio-helper",
                "--socket",
                sock.to_str().unwrap(),
                "--sample-rate",
                "48000",
                "--channels",
                "2",
                "--volume",
                "204",
                "--muted",
                "0",
                "--capture",
                "0",
            ])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn guesthouse-kosm-helper audio-helper"),
    );

    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    assert_eq!(fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let audio_cfg = AudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 204,
        initial_muted: false,
        enable_capture: false,
    };
    let svc =
        AudioService::start_with_helper(dir.path(), &audio_cfg, &sock, Arc::new(HostCallbacks::default()))
            .expect("connect AudioService to jailed audio-helper");

    assert_eq!(svc.mixer(false, 0, false), (204, false));
    assert_eq!(svc.mixer(true, 111, true), (111, true));
    assert_eq!(svc.mixer(false, 0, false), (111, true));
    assert_eq!(svc.mixer(true, 255, false), (255, false));
    svc.vm_state_change(false);
    svc.vm_state_change(true);

    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "jailed audio-helper did not exit cleanly on SIGTERM: {status}");
    drop(svc);
}

#[test]
fn release_builds_ignore_guesthouse_jail_off_env() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("audio_env_off");
    let sock = dir.path().join("audio-sup.sock");

    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args(["audio-helper", "--socket", sock.to_str().unwrap()])
            .env("GUESTHOUSE_JAIL", "off")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn audio-helper with GUESTHOUSE_JAIL=off"),
    );

    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    if cfg!(debug_assertions) {
        assert_eq!(proc_status_field(helper.pid(), "Seccomp:").as_deref(), Some("0"));
    } else {
        wait_for_jail_status(&mut helper, true, Duration::from_secs(2));
    }

    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "audio-helper did not exit cleanly on SIGTERM: {status}");
}
