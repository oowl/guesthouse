// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux implementation of `guesthouse-kosm-helper` with fail-closed Landlock + seccomp-BPF
//! confinement via `guesthouse-jail`.

use super::swtpm::run_swtpm_jail;
use kosm_bus_host::net::{OnlyThrough, OutboundInterface, Reach};
use kosm_bus_host::{
    AudioHelperConfig, AudioHelperServer, BoundFsdSupervisor, BoundNetHelper, BoundUsbHelper, FsConfig,
    FsdSupervisorConfig, NetConfig, NetGuestFwd, NetHelperConfig, NetHostFwd, UsbFsBackend, UsbHelperConfig,
};
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;

const USAGE: &str = "\
Usage: guesthouse-kosm-helper <fs-supervisor|audio-helper|sound-helper|net-helper|usb-helper|swtpm-jail> [OPTIONS]

Subcommands:
  fs-supervisor  --sock|--socket <path> --share-path|--share <path> [--fsd-bin <path>]
                 [--tag <str>] [--writable <0|1>] [--project <0|1>] [--noflush <0|1>]
                 [--quarantine <0|1>] [--cache-ms <ms>] [--require-sandbox <0|1>]
                 [--detached|--no-pdeathsig]
  audio-helper   --sock|--socket <path> [--mic-sock <path>] [--rate|--sample-rate <hz>]
                 [--channels <1|2>] [--volume <0..255>] [--muted <0|1>] [--capture <0|1>]
                 [--require-sandbox <0|1>] [--detached|--no-pdeathsig]
  sound-helper   --sock|--socket <path> [--name <machine>] [--sink <device>]
                 [--capture <0|1>] [--require-sandbox <0|1>] [--detached|--no-pdeathsig]
  net-helper     --sock|--socket <path> [--mac <xx:xx:xx:xx:xx:xx>] [--queues <1..4>]
                 [--mtu <bytes>] [--host-loopback <0|1>]
                 [--bridge|--bridge-interface <ifname>] [--tap-fd <fd>]
                 [--bridge-helper <path>]
                 [--hostfwd <tcp|udp:host:guest>]... [--guestfwd <ip:port:sock>]...
                 [--restrict <0|1>] [--only-through <ifname> --dns <ip> [--ipv6 <0|1>]]
                 [--require-sandbox <0|1>] [--detached|--no-pdeathsig]
  usb-helper     --sock|--socket <path> [--require-sandbox <0|1>] [--detached|--no-pdeathsig]
  swtpm-jail     --bin <swtpm> --state-dir <dir> --sock|--socket <sock> --log <log>
                 [--lib-dir <dir>]... [--require-sandbox <0|1>] [--detached|--no-pdeathsig]
                 -- <swtpm-args...>";

#[cfg(any(debug_assertions, target_arch = "x86_64"))]
const JAIL_ENV_VAR: &str = "GUESTHOUSE_JAIL";

#[cfg(any(debug_assertions, target_arch = "x86_64"))]
const JAIL_ENV_OFF: &str = "off";

static SIG_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_term_signal(_sig: libc::c_int) {
    let fd = SIG_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe and `fd` is non-blocking.
        unsafe {
            libc::write(fd, (&raw const b).cast(), 1);
        }
    }
}

/// Arms `PR_SET_PDEATHSIG(SIGTERM)` before confinement so an ungraceful parent death (`SIGKILL`)
/// immediately delivers `SIGTERM` to this helper, and closes the startup race window by checking
/// `getppid() == initial_ppid`. Returns `Ok(false)` if the parent has already exited.
pub(super) fn arm_parent_death_signal(initial_ppid: libc::pid_t) -> Result<bool, String> {
    // SAFETY: `PR_SET_PDEATHSIG` takes only a scalar signal number and no pointers.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) } != 0 {
        return Err(format!("prctl(PR_SET_PDEATHSIG) failed: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `getppid` is always safe to call.
    let cur_ppid = unsafe { libc::getppid() };
    Ok(cur_ppid == initial_ppid)
}

/// Pre-armed signal pipe installed **before** socket creation and confinement (with zero
/// background threads so `only_thread()` stays `true` for Landlock), then attached to its
/// `"kosm-helper-sig"` relay thread **after** entering Landlock + seccomp.
///
/// Any `SIGTERM`/`SIGINT` arriving between socket creation and `start_relay` is buffered in the
/// kernel pipe instead of hitting default `SIGTERM` termination.
struct ArmedSignalPipe {
    read_fd: Option<OwnedFd>,
    write_fd: OwnedFd,
}

impl ArmedSignalPipe {
    fn arm() -> Result<Self, String> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: both descriptors were returned by `pipe2`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        SIG_PIPE_WR.store(write_fd.as_raw_fd(), Ordering::Release);
        // SAFETY: `on_term_signal` only calls async-signal-safe `write(2)`.
        unsafe {
            libc::signal(libc::SIGTERM, on_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        Ok(Self { read_fd: Some(read_fd), write_fd })
    }

    fn start_relay<F>(mut self, on_signal: F) -> Result<SignalRelay, String>
    where
        F: FnOnce() + Send + 'static,
    {
        let read_fd = self.read_fd.take().expect("read_fd present");
        // SAFETY: `epoll_create1` takes only flags and returns a new fd or -1.
        let raw_ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if raw_ep < 0 {
            return Err(format!("epoll_create1 failed: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_ep` was returned by `epoll_create1`.
        let ep_fd = unsafe { OwnedFd::from_raw_fd(raw_ep) };

        let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: 1 };
        // SAFETY: `ep_fd` and `read_fd` are live owned descriptors and `ev` is initialized.
        if unsafe { libc::epoll_ctl(ep_fd.as_raw_fd(), libc::EPOLL_CTL_ADD, read_fd.as_raw_fd(), &mut ev) }
            != 0
        {
            return Err(format!("epoll_ctl add signal pipe failed: {}", std::io::Error::last_os_error()));
        }

        let mut on_signal = Some(on_signal);
        let thread = thread::Builder::new()
            .name("kosm-helper-sig".to_owned())
            .spawn(move || {
                let mut events = [libc::epoll_event { events: 0, u64: 0 }; 2];
                let mut byte = [0u8; 1];
                loop {
                    // SAFETY: `events` is valid writable storage for `events.len()` entries.
                    let n = unsafe {
                        libc::epoll_wait(
                            ep_fd.as_raw_fd(),
                            events.as_mut_ptr(),
                            events.len() as libc::c_int,
                            -1,
                        )
                    };
                    if n < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    let mut done = false;
                    loop {
                        // SAFETY: non-blocking read of 1 byte on owned `read_fd`.
                        let r = unsafe { libc::read(read_fd.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
                        if r < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        }
                        if r == 0 || byte[0] == 2 {
                            done = true;
                            break;
                        }
                        if let Some(cb) = on_signal.take() {
                            cb();
                        }
                        done = true;
                        break;
                    }
                    if done {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn signal thread: {e}"))?;

        // Move ownership of `write_fd` into `SignalRelay` without running `ArmedSignalPipe::drop`.
        let me = std::mem::ManuallyDrop::new(self);
        // SAFETY: `me.write_fd` is valid and `me` will never be dropped after this read.
        let write_fd = unsafe { std::ptr::read(&me.write_fd) };
        Ok(SignalRelay { write_fd, thread: Some(thread) })
    }
}

impl Drop for ArmedSignalPipe {
    fn drop(&mut self) {
        SIG_PIPE_WR.store(-1, Ordering::Release);
        // SAFETY: restoring default handlers is safe.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }
}

/// Active signal relay forwarding buffered and future `SIGTERM`/`SIGINT` deliveries to `stop`.
struct SignalRelay {
    write_fd: OwnedFd,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for SignalRelay {
    fn drop(&mut self) {
        SIG_PIPE_WR.store(-1, Ordering::Release);
        // SAFETY: restoring default handlers is safe.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
        let sentinel = [2u8; 1];
        // SAFETY: non-blocking write to wake the relay thread with sentinel 2.
        let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), sentinel.as_ptr().cast(), 1) };
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

pub(super) fn canonicalize_parent(path: PathBuf) -> PathBuf {
    let Some(name) = path.file_name().map(std::ffi::OsStr::to_os_string) else {
        return path;
    };
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    match std::fs::canonicalize(parent) {
        Ok(canon) => canon.join(name),
        Err(_) => path,
    }
}

#[inline]
pub(super) fn jail_wanted() -> bool {
    #[cfg(debug_assertions)]
    {
        std::env::var(JAIL_ENV_VAR).as_deref() != Ok(JAIL_ENV_OFF)
    }
    #[cfg(not(debug_assertions))]
    {
        true
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) fn should_jail(label: &str, require_sandbox: bool, min_abi: u32) -> bool {
    if !jail_wanted() {
        return false;
    }
    if !require_sandbox {
        if std::env::var_os(JAIL_ENV_VAR).as_deref() == Some(std::ffi::OsStr::new(JAIL_ENV_OFF)) {
            eprintln!(
                "guesthouse-kosm-helper {label}: warning: skipping sandbox (--require-sandbox 0 and GUESTHOUSE_JAIL=off)"
            );
            return false;
        }
        let abi = guesthouse_jail::landlock::abi();
        if abi < min_abi {
            eprintln!(
                "guesthouse-kosm-helper {label}: warning: skipping sandbox (--require-sandbox 0 and kernel Landlock ABI {abi} < {min_abi})"
            );
            return false;
        }
    }
    true
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn should_jail(label: &str, require_sandbox: bool, _min_abi: u32) -> bool {
    if !jail_wanted() {
        return false;
    }
    if !require_sandbox {
        eprintln!(
            "guesthouse-kosm-helper {label}: warning: skipping sandbox (--require-sandbox 0 on unsupported architecture)"
        );
        return false;
    }
    true
}

pub(super) fn next_val<'a>(flag: &str, it: &mut std::slice::Iter<'a, String>) -> Result<&'a str, String> {
    it.next().map(String::as_str).ok_or_else(|| format!("missing value for {flag}"))
}

pub(super) fn parse_bool(flag: &str, v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" => Ok(false),
        other => Err(format!("invalid {flag} '{other}' (expected 0 or 1)")),
    }
}

#[cfg(target_arch = "x86_64")]
fn check_guestfwd_landlock_abi(abi: u32) -> Result<(), String> {
    if abi < 9 {
        return Err(format!(
            "net-helper: --guestfwd requires kernel Landlock ABI >= 9 (RESOLVE_UNIX), got ABI {abi}"
        ));
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
pub(super) fn check_linux_jail_prereqs_abi(require_seccomp: bool, min_abi: u32) -> Result<(), String> {
    match guesthouse_jail::only_thread() {
        Ok(true) => {}
        Ok(false) => {
            return Err(
                "process is multi-threaded; Landlock must be entered while single-threaded".to_owned()
            );
        }
        Err(err) => return Err(format!("check single-threaded state: {err}")),
    }
    let support = guesthouse_jail::Support::probe();
    if support.landlock_abi == 0 {
        return Err("this kernel has no Landlock".to_owned());
    }
    if support.landlock_abi < min_abi {
        let missing = match min_abi {
            9.. => "RESOLVE_UNIX confinement",
            6.. => "LANDLOCK_SCOPE_SIGNAL confinement",
            _ => "TCP network confinement",
        };
        return Err(format!(
            "kernel Landlock ABI {} lacks {missing} (need ABI >= {min_abi})",
            support.landlock_abi
        ));
    }
    if require_seccomp && !support.seccomp {
        return Err("this kernel has no seccomp filters".to_owned());
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
pub(super) fn check_linux_jail_prereqs(require_seccomp: bool) -> Result<(), String> {
    check_linux_jail_prereqs_abi(require_seccomp, 4)
}

#[cfg(target_arch = "x86_64")]
fn apply_landlock_and_seccomp(
    label: &str,
    min_abi: u32,
    plan: &guesthouse_jail::Plan,
    filter: &guesthouse_jail::seccomp::Filter,
) -> Result<(), String> {
    check_linux_jail_prereqs_abi(true, min_abi).map_err(|e| format!("{label}: {e}"))?;
    guesthouse_jail::seccomp::ready(filter).map_err(|e| format!("{label}: compile seccomp filter: {e}"))?;
    guesthouse_jail::landlock::apply(plan).map_err(|e| format!("{label}: apply Landlock plan: {e}"))?;
    guesthouse_jail::disable_dumpable().map_err(|e| format!("{label}: mark non-dumpable: {e}"))?;
    guesthouse_jail::seccomp::install(filter, guesthouse_jail::seccomp::Threads::All)
        .map_err(|e| format!("{label}: install seccomp filter: {e}"))?;
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
fn fail_unsupported_arch(label: &str) -> Result<(), String> {
    Err(format!("{label}: strict Linux Landlock/seccomp confinement requires x86_64"))
}

pub fn run(args: &[String]) -> Result<(), String> {
    // Capture initial parent PID immediately at process entry before socket bind/jail.
    // SAFETY: `getppid` is always safe to call.
    let initial_ppid = unsafe { libc::getppid() };
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return Err("missing subcommand".to_owned());
    };
    match cmd {
        "-h" | "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        "-V" | "--version" => {
            println!("guesthouse-kosm-helper {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "fs-supervisor" => run_fs_supervisor(initial_ppid, &args[1..]),
        "audio-helper" => run_audio_helper(initial_ppid, &args[1..]),
        "sound-helper" => run_sound_helper(initial_ppid, &args[1..]),
        "net-helper" => run_net_helper(initial_ppid, &args[1..]),
        "usb-helper" => run_usb_helper(initial_ppid, &args[1..]),
        "swtpm-jail" => run_swtpm_jail(initial_ppid, &args[1..]),
        other => Err(format!("unknown subcommand '{other}'")),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FsSupervisorArgs {
    socket_path: PathBuf,
    share_path: PathBuf,
    fsd_bin: Option<PathBuf>,
    tag: String,
    writable: bool,
    project: bool,
    noflush: bool,
    quarantine: bool,
    cache_ms: u32,
    require_sandbox: bool,
    detached: bool,
}

fn parse_fs_supervisor_args(args: &[String]) -> Result<FsSupervisorArgs, String> {
    let mut socket_path = PathBuf::new();
    let mut share_path = PathBuf::new();
    let mut fsd_bin = None;
    let mut tag = "guesthouse-fs".to_owned();
    let mut writable = false;
    let mut project = false;
    let mut noflush = false;
    let mut quarantine = false;
    let mut cache_ms = 5000u32;
    let mut require_sandbox = true;
    let mut detached = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--sock" | "--socket" => socket_path = PathBuf::from(next_val(arg, &mut it)?),
            "--share-path" | "--share" => share_path = PathBuf::from(next_val(arg, &mut it)?),
            "--fsd-bin" => fsd_bin = Some(PathBuf::from(next_val("--fsd-bin", &mut it)?)),
            "--tag" => tag = next_val("--tag", &mut it)?.to_owned(),
            "--writable" => writable = parse_bool("--writable", next_val("--writable", &mut it)?)?,
            "--project" => project = parse_bool("--project", next_val("--project", &mut it)?)?,
            "--noflush" => noflush = parse_bool("--noflush", next_val("--noflush", &mut it)?)?,
            "--quarantine" => quarantine = parse_bool("--quarantine", next_val("--quarantine", &mut it)?)?,
            "--cache-ms" => {
                let v = next_val("--cache-ms", &mut it)?;
                cache_ms = v.parse().map_err(|_| format!("invalid --cache-ms '{v}'"))?;
            }
            "--require-sandbox" => {
                require_sandbox = parse_bool("--require-sandbox", next_val("--require-sandbox", &mut it)?)?;
            }
            "--detached" | "--no-pdeathsig" => detached = true,
            other => return Err(format!("fs-supervisor: unknown flag '{other}'")),
        }
    }
    if socket_path.as_os_str().is_empty() || share_path.as_os_str().is_empty() {
        return Err(
            "fs-supervisor requires --sock/--socket <path> and --share-path/--share <path>".to_owned()
        );
    }
    Ok(FsSupervisorArgs {
        socket_path,
        share_path,
        fsd_bin,
        tag,
        writable,
        project,
        noflush,
        quarantine,
        cache_ms,
        require_sandbox,
        detached,
    })
}

fn run_fs_supervisor(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let FsSupervisorArgs {
        mut socket_path,
        share_path,
        fsd_bin,
        tag,
        writable,
        project,
        noflush,
        quarantine,
        cache_ms,
        require_sandbox,
        detached,
    } = parse_fs_supervisor_args(args)?;

    socket_path = canonicalize_parent(socket_path);
    if socket_path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return Err(format!("fs-supervisor: invalid socket path '{}'", socket_path.display()));
    }
    let real_share = std::fs::canonicalize(&share_path)
        .map_err(|e| format!("fs-supervisor: canonicalize share '{}': {e}", share_path.display()))?;

    // Resolve `fsd_bin` (explicit or sibling `guesthouse-fsd` next to this executable) BEFORE
    // entering Landlock so Landlock can grant `Grant::Run` to the exact binary path and the
    // supervisor never needs `/proc/self/exe` after confinement.
    let resolved_fsd_bin = match fsd_bin {
        Some(path) => Some(
            std::fs::canonicalize(&path)
                .map_err(|e| format!("fs-supervisor: canonicalize --fsd-bin '{}': {e}", path.display()))?,
        ),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|d| d.join("guesthouse-fsd")))
            .filter(|p| p.is_file())
            .and_then(|p| std::fs::canonicalize(p).ok()),
    };
    // Without it the supervisor answers every request with ENODEV, and the guest only says that it
    // can't mount the share.
    if resolved_fsd_bin.is_none() {
        return Err("fs-supervisor: guesthouse-fsd, which serves the shared folder, is not beside this \
                    program; install it there or name it with --fsd-bin"
            .to_owned());
    }

    if !detached && !arm_parent_death_signal(initial_ppid)? {
        return Ok(());
    }
    let sig_pipe = ArmedSignalPipe::arm()?;

    // Pre-bind `fsd-sup.sock` (with zero threads spawned) BEFORE applying Landlock + seccomp so
    // `run_dir` NEVER needs `Grant::Own` and `kosm_fs_supervisor` can forbid `socket`/`bind`/
    // `listen`/`connect` and path `chmod`.
    let bound = BoundFsdSupervisor::bind(FsdSupervisorConfig {
        socket_path,
        fs: FsConfig {
            share_path: real_share.clone(),
            fsd_bin: resolved_fsd_bin.clone(),
            tag,
            cache_ms,
            writable,
            project,
            noflush,
            quarantine,
            fs_supervisor_socket: None,
        },
    })
    .map_err(|e| format!("bind FsdSupervisor: {e}"))?;

    // Apply Landlock (ABI >= 6 for `LANDLOCK_SCOPE_SIGNAL`) + `kosm_fs_supervisor(writable)`
    // seccomp BEFORE `bound.start_single_session()` spawns its worker thread so BOTH
    // `"kosm-fs-sup"` and every spawned `guesthouse-fsd` child inherit confinement (strictly zero
    // Landlock grants on `run_dir`).
    if should_jail("fs-supervisor", require_sandbox, 6) {
        #[cfg(target_arch = "x86_64")]
        {
            use guesthouse_jail::{Grant, Network, Plan, system};

            let mut plan = Plan { paths: Vec::new(), network: Network::none() };
            plan.grant(if writable { Grant::Own } else { Grant::Read }, &real_share);
            if let Some(ref bin) = resolved_fsd_bin {
                plan.grant(Grant::Run, bin);
            }
            system::grant_programs(&mut plan);
            for dir in ["/lib", "/lib64"] {
                plan.grant(Grant::Run, dir);
            }
            for ro in ["/etc/ld.so.cache", system::LINKED_SETTINGS] {
                plan.grant(Grant::Read, ro);
            }
            plan.grant(Grant::Device, "/dev/null");

            let filter = guesthouse_jail::filters::kosm_fs_supervisor(writable);
            apply_landlock_and_seccomp("fs-supervisor", 6, &plan, &filter)?;
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            fail_unsupported_arch("fs-supervisor")?;
        }
    }

    let sup = bound.start_single_session().map_err(|e| format!("start FsdSupervisor: {e}"))?;

    let stop = sup.stop_notifier();
    let _sig = sig_pipe.start_relay(stop)?;
    sup.wait().map_err(|e| format!("run fs-supervisor: {e}"))
}

struct AudioHelperArgs {
    cfg: AudioHelperConfig,
    require_sandbox: bool,
    detached: bool,
}

fn parse_audio_helper_args(args: &[String]) -> Result<AudioHelperArgs, String> {
    let mut cfg = AudioHelperConfig {
        socket_path: PathBuf::new(),
        mic_socket_path: None,
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 204,
        initial_muted: false,
        enable_capture: false,
    };
    let mut require_sandbox = true;
    let mut detached = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--sock" | "--socket" => cfg.socket_path = PathBuf::from(next_val(arg, &mut it)?),
            "--mic-sock" => cfg.mic_socket_path = Some(PathBuf::from(next_val("--mic-sock", &mut it)?)),
            "--rate" | "--sample-rate" => {
                let v = next_val(arg, &mut it)?;
                cfg.sample_rate = v.parse().map_err(|_| format!("invalid {arg} '{v}'"))?;
            }
            "--channels" => {
                let v = next_val("--channels", &mut it)?;
                cfg.channels = v.parse().map_err(|_| format!("invalid --channels '{v}'"))?;
            }
            "--volume" => {
                let v = next_val("--volume", &mut it)?;
                cfg.initial_volume = v.parse().map_err(|_| format!("invalid --volume '{v}'"))?;
            }
            "--muted" => cfg.initial_muted = parse_bool("--muted", next_val("--muted", &mut it)?)?,
            "--capture" => cfg.enable_capture = parse_bool("--capture", next_val("--capture", &mut it)?)?,
            "--require-sandbox" => {
                require_sandbox = parse_bool("--require-sandbox", next_val("--require-sandbox", &mut it)?)?;
            }
            "--detached" | "--no-pdeathsig" => detached = true,
            other => return Err(format!("audio-helper: unknown flag '{other}'")),
        }
    }
    if cfg.socket_path.as_os_str().is_empty() {
        return Err("audio-helper requires --sock/--socket <path>".to_owned());
    }
    Ok(AudioHelperArgs { cfg, require_sandbox, detached })
}

fn run_audio_helper(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let AudioHelperArgs { mut cfg, require_sandbox, detached } = parse_audio_helper_args(args)?;
    cfg.socket_path = canonicalize_parent(cfg.socket_path);
    cfg.mic_socket_path = cfg.mic_socket_path.map(canonicalize_parent);

    if !detached && !arm_parent_death_signal(initial_ppid)? {
        return Ok(());
    }
    let sig_pipe = ArmedSignalPipe::arm()?;

    // Pre-bind `audio-sup.sock` (+ optional `mic.sock`) BEFORE entering Landlock + seccomp.
    let bound = AudioHelperServer::bind(cfg).map_err(|e| format!("bind audio-helper: {e}"))?;

    if should_jail("audio-helper", require_sandbox, 4) {
        #[cfg(target_arch = "x86_64")]
        {
            let plan = guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
            let filter = guesthouse_jail::filters::kosm_audio_helper();
            apply_landlock_and_seccomp("audio-helper", 4, &plan, &filter)?;
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            fail_unsupported_arch("audio-helper")?;
        }
    }

    let stop = bound.stop_handle();
    let _sig = sig_pipe.start_relay(move || stop.stop())?;
    bound.run().map_err(|e| format!("run audio-helper: {e}"))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SoundHelperArgs {
    socket_path: PathBuf,
    name: String,
    sink: Option<String>,
    has_microphone: bool,
    skips_sandbox: bool,
    detached: bool,
}

fn parse_sound_helper_args(args: &[String]) -> Result<SoundHelperArgs, String> {
    let mut found = SoundHelperArgs::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--sock" | "--socket" => found.socket_path = PathBuf::from(next_val(arg, &mut it)?),
            "--name" => found.name = next_val(arg, &mut it)?.to_owned(),
            "--sink" => found.sink = Some(next_val(arg, &mut it)?.to_owned()),
            "--capture" => found.has_microphone = parse_bool(arg, next_val(arg, &mut it)?)?,
            "--require-sandbox" => found.skips_sandbox = !parse_bool(arg, next_val(arg, &mut it)?)?,
            "--detached" | "--no-pdeathsig" => found.detached = true,
            other => return Err(format!("sound-helper: unknown flag '{other}'")),
        }
    }
    if found.socket_path.as_os_str().is_empty() {
        return Err("sound-helper requires --sock/--socket <path>".to_owned());
    }
    Ok(found)
}

/// What PipeWire's client needs until it is connected: its library with the parts that loads, and the socket.
#[cfg(target_arch = "x86_64")]
fn sound_helper_plan(socket: Option<PathBuf>) -> guesthouse_jail::Plan {
    use guesthouse_jail::{Grant, system};

    let mut plan = guesthouse_jail::Plan::default();
    system::grant_programs(&mut plan);
    for file in ["/etc/ld.so.cache", system::LINKED_SETTINGS, "/etc/nsswitch.conf", "/etc/passwd"] {
        plan.grant(Grant::Read, file);
    }
    if let Some(socket) = socket {
        plan.grant(Grant::Socket, socket);
    }
    plan
}

/// The VMM's sound card on the host's PipeWire. A PC where that can't be reached has a guest without sound,
/// not one that doesn't start.
fn run_sound_helper(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let args = parse_sound_helper_args(args)?;
    if !args.detached && !arm_parent_death_signal(initial_ppid)? {
        return Ok(());
    }
    let listener = super::sound::listen(&canonicalize_parent(args.socket_path))
        .map_err(|e| format!("bind sound-helper: {e}"))?;

    let is_jailed = should_jail("sound-helper", !args.skips_sandbox, 4);
    #[cfg(not(target_arch = "x86_64"))]
    if is_jailed {
        fail_unsupported_arch("sound-helper")?;
    }
    #[cfg(target_arch = "x86_64")]
    let filter = guesthouse_jail::filters::kosm_audio_helper();
    // PipeWire's client has threads, and Landlock only holds the ones that come after it. So that goes
    // first, with what the client reads and connects to on its way. The filter then takes that away from
    // every thread, as it has no call that opens a file, or makes or connects a socket.
    #[cfg(target_arch = "x86_64")]
    if is_jailed {
        check_linux_jail_prereqs_abi(true, 4).map_err(|e| format!("sound-helper: {e}"))?;
        guesthouse_jail::seccomp::ready(&filter)
            .map_err(|e| format!("sound-helper: compile seccomp filter: {e}"))?;
        guesthouse_jail::landlock::apply(&sound_helper_plan(super::pipewire::socket()))
            .map_err(|e| format!("sound-helper: apply Landlock plan: {e}"))?;
    }
    let lines = match super::pipewire::connect(&args.name, args.sink.as_deref(), args.has_microphone) {
        Ok(lines) => Some(lines),
        Err(why) => {
            eprintln!("guesthouse-kosm-helper sound-helper: no sound: {why}");
            None
        }
    };
    #[cfg(target_arch = "x86_64")]
    if is_jailed {
        guesthouse_jail::disable_dumpable().map_err(|e| format!("sound-helper: mark non-dumpable: {e}"))?;
        guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
            .map_err(|e| format!("sound-helper: install seccomp filter: {e}"))?;
    }
    super::sound::run(&listener, lines).map_err(|e| format!("run sound-helper: {e}"))
}

#[cfg(target_arch = "x86_64")]
fn build_usb_helper_landlock_plan(usb_bus_root: &Path) -> guesthouse_jail::Plan {
    use guesthouse_jail::{Grant, Network, Plan};

    let mut plan = Plan { paths: Vec::new(), network: Network::none() };
    if let Ok(real_usb) = std::fs::canonicalize(usb_bus_root)
        && real_usb.is_dir()
    {
        // Confine filesystem access exclusively to `/dev/bus/usb` device nodes (`READ_FILE`,
        // `WRITE_FILE`, and on Landlock ABI >= 5 `IOCTL_DEV`); no directory listing (`Grant::List`)
        // and zero access to `run_dir` or any other host path.
        plan.grant(Grant::Device, &real_usb);
    }
    plan
}

#[derive(Debug, PartialEq, Eq)]
enum UsbHelperArgs {
    Help,
    Run { socket_path: PathBuf, require_sandbox: bool, detached: bool },
}

fn parse_usb_helper_args(args: &[String]) -> Result<UsbHelperArgs, String> {
    let mut socket_path = PathBuf::new();
    let mut require_sandbox = true;
    let mut detached = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(UsbHelperArgs::Help),
            "--sock" | "--socket" => socket_path = PathBuf::from(next_val(arg, &mut it)?),
            "--require-sandbox" => {
                require_sandbox = parse_bool("--require-sandbox", next_val("--require-sandbox", &mut it)?)?;
            }
            "--detached" | "--no-pdeathsig" => detached = true,
            other => return Err(format!("usb-helper: unknown flag '{other}'")),
        }
    }
    if socket_path.as_os_str().is_empty() {
        return Err("usb-helper requires --sock/--socket <path>".to_owned());
    }
    Ok(UsbHelperArgs::Run { socket_path, require_sandbox, detached })
}

fn run_usb_helper(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let (mut socket_path, require_sandbox, detached) = match parse_usb_helper_args(args)? {
        UsbHelperArgs::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        UsbHelperArgs::Run { socket_path, require_sandbox, detached } => {
            (socket_path, require_sandbox, detached)
        }
    };
    socket_path = canonicalize_parent(socket_path);
    if socket_path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return Err(format!("usb-helper: invalid socket path '{}'", socket_path.display()));
    }

    if !detached && !arm_parent_death_signal(initial_ppid)? {
        return Ok(());
    }
    let sig_pipe = ArmedSignalPipe::arm()?;

    // Pre-bind `usb-sup.sock` (with zero background threads spawned) BEFORE entering Landlock +
    // seccomp so `run_dir` NEVER needs any Landlock grant and `kosm_usb_helper` can forbid all
    // `socket`/`socketpair`/`connect`/`bind`/`listen` syscalls.
    let bound = BoundUsbHelper::bind(UsbHelperConfig { socket_path, backend: Arc::new(UsbFsBackend::new()) })
        .map_err(|e| format!("bind usb-helper: {e}"))?;

    if should_jail("usb-helper", require_sandbox, 4) {
        #[cfg(target_arch = "x86_64")]
        {
            let plan = build_usb_helper_landlock_plan(Path::new("/dev/bus/usb"));
            let filter = guesthouse_jail::filters::kosm_usb_helper();
            apply_landlock_and_seccomp("usb-helper", 4, &plan, &filter)?;
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            fail_unsupported_arch("usb-helper")?;
        }
    }

    let stop = bound.stop_handle();
    let _sig = sig_pipe.start_relay(move || stop.stop())?;
    bound.run_one_session().map_err(|e| format!("run usb-helper: {e}"))
}

mod net;

use net::run_net_helper;

#[cfg(test)]
mod tests;
