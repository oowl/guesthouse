// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Zero-entitlement out-of-process helper binary (`guesthouse-kosm-helper`) isolating
//! Kosm-FS supervision, audio, and Kosm-Net NAT/bridged networking outside the hypervisor,
//! so that it can run under strict OS confinement.
//!
//! Modes:
//! - `fs-supervisor`: supervisor spawning `guesthouse-fsd` + host file notifications (confined via
//!   Landlock + `PR_SET_NO_NEW_PRIVS` on Linux).
//! - `audio-helper`: pre-binds `audio-sup.sock` (+ optional `mic.sock`), enters strict OS
//!   confinement (`plans::audio_helper` on macOS; zero-grant Landlock + `kosm_audio_helper`
//!   seccomp on Linux), and serves audio + host-gated microphone ingest over `SCM_RIGHTS`.
//! - `sound-helper` (Linux): connects to the user's PipeWire, enters the same seccomp filter, and plays and
//!   records for the VMM's sound card.
//! - `net-helper`: pre-binds `net-sup.sock` (+ hostfwds or TAP/bridge FD), enters strict OS
//!   confinement (`plans::net_helper` on macOS; Landlock + `kosm_net_helper` seccomp on Linux),
//!   and runs `smoltcp` NAT or raw L2 bridged packet relay over `SCM_RIGHTS`.
//! - `swtpm-jail`: enters TPM confinement (`plans::swtpm` on macOS; Landlock + `filters::kosm_swtpm`
//!   seccomp on Linux) and `execv`s `swtpm` in place with zero wrapper process.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("guesthouse-kosm-helper is only supported on macOS and Linux");
    std::process::exit(1);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    // Enforce owner-only file/socket creation by default before any bind/open.
    // SAFETY: `umask` has no preconditions and never fails.
    unsafe {
        libc::umask(0o077);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "macos")]
    let res = macos::run(&args);
    #[cfg(target_os = "linux")]
    let res = linux::run(&args);
    if let Err(err) = res {
        eprintln!("guesthouse-kosm-helper: {err}");
        std::process::exit(1);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod swtpm;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(target_os = "linux")]
mod sound;

#[cfg(target_os = "macos")]
mod macos {

    use std::net::Ipv4Addr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::thread;

    use super::swtpm::run_swtpm_jail;

    use kosm_bus_host::{
        AudioHelperConfig, AudioHelperServer, BoundNetHelper, BoundUsbHelper, FsConfig, FsdSupervisor,
        FsdSupervisorConfig, IokitUsbBackend, NetConfig, NetGuestFwd, NetHelperConfig, NetHostFwd,
        UsbHelperConfig,
    };

    const USAGE: &str = "\
Usage: guesthouse-kosm-helper <fs-supervisor|audio-helper|net-helper|usb-helper|swtpm-jail> [OPTIONS]

Subcommands:
  fs-supervisor  --sock <path> --share-path <path> [--fsd-bin <path>] [--tag <str>]
                 [--writable <0|1>] [--project <0|1>] [--noflush <0|1>]
                 [--quarantine <0|1>] [--cache-ms <ms>]
  audio-helper   --sock <path> [--mic-sock <path>] [--rate <hz>] [--channels <1|2>]
                 [--volume <0..255>] [--muted <0|1>] [--capture <0|1>]
  net-helper     --sock <path> [--mac <xx:xx:xx:xx:xx:xx>] [--queues <1..4>]
                 [--mtu <bytes>] [--host-loopback <0|1>] [--bridge-interface <ifname>]
                 [--hostfwd <tcp|udp:host:guest>]... [--guestfwd <ip:port:sock>]...
  usb-helper     --sock <path>
  swtpm-jail     --bin <swtpm> --state-dir <dir> --sock <sock> --log <log>
                 [--lib-dir <dir>]... -- <swtpm-args...>";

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

    const TAG_SIG_PIPE: usize = 1;
    const TAG_PARENT_EXIT: usize = 2;
    const TAG_VMM_EXIT: usize = 3;

    fn read_live_vmm_pid(path: &Path) -> Option<libc::pid_t> {
        let text = std::fs::read_to_string(path).ok()?;
        let pid: libc::pid_t = text.split_whitespace().next()?.parse().ok()?;
        if pid <= 1 {
            return None;
        }
        // SAFETY: `kill(pid, 0)` only checks existence without delivering a signal.
        if unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        {
            Some(pid)
        } else {
            None
        }
    }

    fn watch_vmm_exit(kq_fd: libc::c_int, pid_file: &Path) -> bool {
        let Some(vmm_pid) = read_live_vmm_pid(pid_file) else {
            return false;
        };
        let vmm_kev = libc::kevent {
            ident: vmm_pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: TAG_VMM_EXIT as *mut libc::c_void,
        };
        // SAFETY: `vmm_kev` is a valid 1-element `EVFILT_PROC` registration.
        if unsafe { libc::kevent(kq_fd, &vmm_kev, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
            return false;
        }
        // Re-check liveness after registration to avoid missing an exit race.
        read_live_vmm_pid(pid_file) == Some(vmm_pid)
    }

    struct SignalRelay {
        write_fd: OwnedFd,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl SignalRelay {
        #[cfg(test)]
        fn install<F>(initial_ppid: libc::pid_t, on_signal: F) -> Result<Self, String>
        where
            F: FnOnce() + Send + 'static,
        {
            Self::install_inner(initial_ppid, || false, None, on_signal)
        }

        fn install_guarded<K, F>(
            initial_ppid: libc::pid_t,
            keep_alive: K,
            on_signal: F,
        ) -> Result<Self, String>
        where
            K: Fn() -> bool + Send + 'static,
            F: FnOnce() + Send + 'static,
        {
            Self::install_inner(initial_ppid, keep_alive, None, on_signal)
        }

        fn install_with_vmm_pid_file<F>(
            initial_ppid: libc::pid_t,
            vmm_pid_file: Option<PathBuf>,
            on_signal: F,
        ) -> Result<Self, String>
        where
            F: FnOnce() + Send + 'static,
        {
            Self::install_inner(initial_ppid, || false, vmm_pid_file, on_signal)
        }

        fn install_inner<K, F>(
            initial_ppid: libc::pid_t,
            keep_alive: K,
            vmm_pid_file: Option<PathBuf>,
            on_signal: F,
        ) -> Result<Self, String>
        where
            K: Fn() -> bool + Send + 'static,
            F: FnOnce() + Send + 'static,
        {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: `fds` is a valid 2-element array.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(format!("pipe failed: {}", std::io::Error::last_os_error()));
            }
            // SAFETY: descriptors were returned by `pipe`.
            let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            // SAFETY: both pipe ends are live owned descriptors.
            unsafe {
                let r_flags = libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFL, r_flags | libc::O_NONBLOCK);
                let w_flags = libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFL, w_flags | libc::O_NONBLOCK);
                libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            }

            // SAFETY: `kqueue` takes no arguments and returns a new fd or -1.
            let raw_kq = unsafe { libc::kqueue() };
            if raw_kq < 0 {
                return Err(format!("kqueue failed: {}", std::io::Error::last_os_error()));
            }
            // SAFETY: `raw_kq` was returned by `kqueue`.
            let kq_fd = unsafe { OwnedFd::from_raw_fd(raw_kq) };
            // SAFETY: `kq_fd` is a valid owned kqueue descriptor.
            unsafe {
                libc::fcntl(kq_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            }

            let pipe_kev = libc::kevent {
                ident: read_fd.as_raw_fd() as libc::uintptr_t,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_ENABLE,
                fflags: 0,
                data: 0,
                udata: TAG_SIG_PIPE as *mut libc::c_void,
            };
            // SAFETY: `pipe_kev` is a valid 1-element change list.
            if unsafe {
                libc::kevent(kq_fd.as_raw_fd(), &pipe_kev, 1, std::ptr::null_mut(), 0, std::ptr::null())
            } < 0
            {
                return Err(format!("kevent add signal pipe failed: {}", std::io::Error::last_os_error()));
            }

            // Watch parent process exit via macOS `EVFILT_PROC` (`NOTE_EXIT`) so a `SIGKILL`
            // of the launcher immediately triggers clean helper teardown with zero orphans.
            let mut parent_dead = initial_ppid <= 1;
            if !parent_dead {
                let proc_kev = libc::kevent {
                    ident: initial_ppid as libc::uintptr_t,
                    filter: libc::EVFILT_PROC,
                    flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
                    fflags: libc::NOTE_EXIT,
                    data: 0,
                    udata: TAG_PARENT_EXIT as *mut libc::c_void,
                };
                // SAFETY: `proc_kev` is a valid 1-element change list for `EVFILT_PROC`.
                let rc = unsafe {
                    libc::kevent(kq_fd.as_raw_fd(), &proc_kev, 1, std::ptr::null_mut(), 0, std::ptr::null())
                };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::ESRCH) {
                        parent_dead = true;
                    } else {
                        return Err(format!("kevent add parent watcher failed: {err}"));
                    }
                } else {
                    // Close the race window where the parent died right before `EVFILT_PROC`
                    // registration (reparenting this helper to launchd PID 1 or a subreaper).
                    // SAFETY: `getppid` is always safe to call.
                    let cur_ppid = unsafe { libc::getppid() };
                    if cur_ppid <= 1 || cur_ppid != initial_ppid {
                        parent_dead = true;
                    }
                }
            }

            let mut on_signal = Some(on_signal);
            let mut watching_vmm = false;
            if parent_dead {
                if let Some(ref path) = vmm_pid_file {
                    watching_vmm = watch_vmm_exit(kq_fd.as_raw_fd(), path);
                }
                if !keep_alive() && !watching_vmm {
                    if let Some(cb) = on_signal.take() {
                        cb();
                    }
                    return Ok(Self { write_fd, thread: None });
                }
            }

            let thread = thread::Builder::new()
                .name("kosm-helper-sig".to_owned())
                .spawn(move || {
                    // SAFETY: `libc::kevent` is a plain C struct safe to zero-initialize.
                    let mut events = [unsafe { std::mem::zeroed::<libc::kevent>() }; 4];
                    let mut byte = [0u8; 1];
                    loop {
                        // SAFETY: `events` is a valid mutable slice of `kevent`.
                        let n = unsafe {
                            libc::kevent(
                                kq_fd.as_raw_fd(),
                                std::ptr::null(),
                                0,
                                events.as_mut_ptr(),
                                events.len() as libc::c_int,
                                std::ptr::null(),
                            )
                        };
                        if n < 0 {
                            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        }
                        let mut done = false;
                        for ev in &events[..n as usize] {
                            match ev.udata as usize {
                                TAG_PARENT_EXIT => {
                                    if !watching_vmm && let Some(ref path) = vmm_pid_file {
                                        watching_vmm = watch_vmm_exit(kq_fd.as_raw_fd(), path);
                                    }
                                    if !keep_alive() && !watching_vmm {
                                        if let Some(cb) = on_signal.take() {
                                            cb();
                                        }
                                        done = true;
                                        break;
                                    }
                                }
                                TAG_VMM_EXIT => {
                                    if let Some(cb) = on_signal.take() {
                                        cb();
                                    }
                                    done = true;
                                    break;
                                }
                                TAG_SIG_PIPE => loop {
                                    // SAFETY: non-blocking read of 1 byte on owned `read_fd`.
                                    let r = unsafe {
                                        libc::read(read_fd.as_raw_fd(), byte.as_mut_ptr().cast(), 1)
                                    };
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
                                },
                                _ => {}
                            }
                            if done {
                                break;
                            }
                        }
                        if done {
                            break;
                        }
                    }
                })
                .map_err(|e| format!("spawn signal thread: {e}"))?;

            SIG_PIPE_WR.store(write_fd.as_raw_fd(), Ordering::Release);
            // SAFETY: `on_term_signal` only calls async-signal-safe `write(2)`.
            unsafe {
                libc::signal(libc::SIGTERM, on_term_signal as *const () as libc::sighandler_t);
                libc::signal(libc::SIGINT, on_term_signal as *const () as libc::sighandler_t);
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            }
            Ok(Self { write_fd, thread: Some(thread) })
        }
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
            guesthouse_jail::macos::wanted()
        }
        #[cfg(not(debug_assertions))]
        {
            true
        }
    }

    pub(super) fn next_val<'a>(flag: &str, it: &mut std::slice::Iter<'a, String>) -> Result<&'a str, String> {
        it.next().map(String::as_str).ok_or_else(|| format!("missing value for {flag}"))
    }

    fn parse_bool(flag: &str, v: &str) -> Result<bool, String> {
        match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => Ok(true),
            "0" | "false" | "off" | "no" => Ok(false),
            other => Err(format!("invalid {flag} '{other}' (expected 0 or 1)")),
        }
    }

    fn parse_mac(v: &str) -> Result<[u8; 6], String> {
        let parts: Vec<&str> = v.split(':').collect();
        if parts.len() != 6 {
            return Err(format!("invalid --mac '{v}'"));
        }
        let mut out = [0u8; 6];
        for (slot, part) in out.iter_mut().zip(parts) {
            *slot = u8::from_str_radix(part, 16).map_err(|_| format!("invalid --mac '{v}'"))?;
        }
        Ok(out)
    }

    fn parse_hostfwd(spec: &str) -> Result<NetHostFwd, String> {
        let parts: Vec<&str> = spec.split(':').collect();
        match parts.as_slice() {
            [proto, h, g] if *proto == "tcp" || *proto == "udp" => Ok(NetHostFwd {
                host_port: h.parse().map_err(|_| format!("invalid host port '{h}'"))?,
                guest_port: g.parse().map_err(|_| format!("invalid guest port '{g}'"))?,
                udp: *proto == "udp",
            }),
            _ => Err(format!("invalid --hostfwd '{spec}'")),
        }
    }

    fn parse_guestfwd(spec: &str) -> Result<NetGuestFwd, String> {
        let mut parts = spec.splitn(3, ':');
        let ip_s = parts.next().ok_or_else(|| format!("invalid --guestfwd '{spec}'"))?;
        let port_s = parts.next().ok_or_else(|| format!("invalid --guestfwd '{spec}'"))?;
        let path_s = parts.next().ok_or_else(|| format!("invalid --guestfwd '{spec}'"))?;
        let ip: Ipv4Addr = ip_s.parse().map_err(|_| format!("invalid --guestfwd IP '{ip_s}'"))?;
        let port: u16 = port_s.parse().map_err(|_| format!("invalid --guestfwd port '{port_s}'"))?;
        if port == 0 || path_s.is_empty() {
            return Err(format!("invalid --guestfwd '{spec}'"));
        }
        Ok(NetGuestFwd { guest_ipv4: ip.to_bits(), guest_port: port, unix_path: PathBuf::from(path_s) })
    }

    pub fn run(args: &[String]) -> Result<(), String> {
        // Capture initial parent PID immediately at process entry before socket bind/Seatbelt.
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
            "net-helper" => run_net_helper(initial_ppid, &args[1..]),
            "usb-helper" => run_usb_helper(initial_ppid, &args[1..]),
            "swtpm-jail" => run_swtpm_jail(&args[1..]),
            other => Err(format!("unknown subcommand '{other}'")),
        }
    }

    fn run_fs_supervisor(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
        let mut socket_path = PathBuf::new();
        let mut share_path = PathBuf::new();
        let mut fsd_bin = None;
        let mut tag = "guesthouse-fs".to_owned();
        let mut writable = false;
        let mut project = false;
        let mut noflush = false;
        let mut quarantine = false;
        let mut cache_ms = 5000u32;

        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--sock" => socket_path = PathBuf::from(next_val("--sock", &mut it)?),
                "--share-path" => share_path = PathBuf::from(next_val("--share-path", &mut it)?),
                "--fsd-bin" => fsd_bin = Some(PathBuf::from(next_val("--fsd-bin", &mut it)?)),
                "--tag" => tag = next_val("--tag", &mut it)?.to_owned(),
                "--writable" => writable = parse_bool("--writable", next_val("--writable", &mut it)?)?,
                "--project" => project = parse_bool("--project", next_val("--project", &mut it)?)?,
                "--noflush" => noflush = parse_bool("--noflush", next_val("--noflush", &mut it)?)?,
                "--quarantine" => {
                    quarantine = parse_bool("--quarantine", next_val("--quarantine", &mut it)?)?
                }
                "--cache-ms" => {
                    let v = next_val("--cache-ms", &mut it)?;
                    cache_ms = v.parse().map_err(|_| format!("invalid --cache-ms '{v}'"))?;
                }
                other => return Err(format!("fs-supervisor: unknown flag '{other}'")),
            }
        }
        if socket_path.as_os_str().is_empty() || share_path.as_os_str().is_empty() {
            return Err("fs-supervisor requires --sock <path> and --share-path <path>".to_owned());
        }

        let sup = FsdSupervisor::start_single_session(FsdSupervisorConfig {
            socket_path,
            fs: FsConfig {
                share_path,
                fsd_bin,
                tag,
                cache_ms,
                writable,
                project,
                noflush,
                quarantine,
                fs_supervisor_socket: None,
            },
        })
        .map_err(|e| format!("start FsdSupervisor: {e}"))?;

        let stop = sup.stop_notifier();
        let connected = sup.vmm_connected_flag();
        let _sig =
            SignalRelay::install_guarded(initial_ppid, move || connected.load(Ordering::Acquire), stop)?;
        sup.wait().map_err(|e| format!("run fs-supervisor: {e}"))
    }

    fn run_audio_helper(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
        let mut cfg = AudioHelperConfig {
            socket_path: PathBuf::new(),
            mic_socket_path: None,
            sample_rate: 48_000,
            channels: 2,
            initial_volume: 204,
            initial_muted: false,
            enable_capture: false,
        };

        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--sock" => cfg.socket_path = PathBuf::from(next_val("--sock", &mut it)?),
                "--mic-sock" => cfg.mic_socket_path = Some(PathBuf::from(next_val("--mic-sock", &mut it)?)),
                "--rate" => {
                    let v = next_val("--rate", &mut it)?;
                    cfg.sample_rate = v.parse().map_err(|_| format!("invalid --rate '{v}'"))?;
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
                other => return Err(format!("audio-helper: unknown flag '{other}'")),
            }
        }
        if cfg.socket_path.as_os_str().is_empty() {
            return Err("audio-helper requires --sock <path>".to_owned());
        }
        cfg.socket_path = canonicalize_parent(cfg.socket_path);
        cfg.mic_socket_path = cfg.mic_socket_path.map(canonicalize_parent);

        // Pre-bind audio-sup.sock (+ optional mic.sock) BEFORE entering Seatbelt.
        let bound = AudioHelperServer::bind(cfg).map_err(|e| format!("bind audio-helper: {e}"))?;
        // Pre-warm CoreFoundation's main bundle before Seatbelt so CoreAudio's `AudioUnitInitialize`
        // never sees a NULL `CFBundleGetMainBundle()` when invoked from an inaccessible directory.
        // SAFETY: `CFBundleGetMainBundle` is a standard CoreFoundation symbol returning an unowned
        // singleton (CoreFoundation is linked via CoreAudio/AudioToolbox).
        unsafe {
            let sym = libc::dlsym(libc::RTLD_DEFAULT, c"CFBundleGetMainBundle".as_ptr());
            if !sym.is_null() {
                let get_main: unsafe extern "C" fn() -> *const libc::c_void = std::mem::transmute(sym);
                let _ = get_main();
            }
        }
        let mut unlink_owned = vec![bound.socket_path().to_path_buf()];
        if let Some(mic) = bound.mic_socket_path() {
            unlink_owned.push(mic.to_path_buf());
        }
        if jail_wanted() {
            let unlink_refs: Vec<&Path> = unlink_owned.iter().map(PathBuf::as_path).collect();
            let plan = guesthouse_jail::macos::plans::audio_helper(&unlink_refs)
                .map_err(|e| format!("build audio_helper Seatbelt plan: {e}"))?;
            guesthouse_jail::macos::apply(&plan)
                .map_err(|e| format!("apply audio_helper Seatbelt plan: {e}"))?;
        }

        let stop = bound.stop_handle();
        let connected = bound.vmm_connected_flag();
        let _sig = SignalRelay::install_guarded(
            initial_ppid,
            move || connected.load(Ordering::Acquire),
            move || stop.stop(),
        )?;
        bound.run().map_err(|e| format!("run audio-helper: {e}"))
    }

    fn run_net_helper(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
        let mut socket_path = PathBuf::new();
        let mut net = NetConfig::default();
        let mut bridge_interface = None;

        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--sock" => socket_path = PathBuf::from(next_val("--sock", &mut it)?),
                "--mac" => net.mac = parse_mac(next_val("--mac", &mut it)?)?,
                "--queues" => {
                    let v = next_val("--queues", &mut it)?;
                    net.num_queues =
                        v.parse::<u16>().map_err(|_| format!("invalid --queues '{v}'"))?.clamp(1, 4);
                }
                "--mtu" => {
                    let v = next_val("--mtu", &mut it)?;
                    net.mtu = v.parse().map_err(|_| format!("invalid --mtu '{v}'"))?;
                }
                "--host-loopback" => {
                    net.host_loopback = parse_bool("--host-loopback", next_val("--host-loopback", &mut it)?)?;
                }
                "--bridge-interface" => {
                    let v = next_val("--bridge-interface", &mut it)?.trim();
                    if v.is_empty() {
                        return Err("net-helper: --bridge-interface must not be empty".to_owned());
                    }
                    bridge_interface = Some(v.to_owned());
                }
                "--hostfwd" => net.host_fwds.push(parse_hostfwd(next_val("--hostfwd", &mut it)?)?),
                "--guestfwd" => net.guest_fwds.push(parse_guestfwd(next_val("--guestfwd", &mut it)?)?),
                other => return Err(format!("net-helper: unknown flag '{other}'")),
            }
        }
        if socket_path.as_os_str().is_empty() {
            return Err("net-helper requires --sock <path>".to_owned());
        }
        socket_path = canonicalize_parent(socket_path);
        for fwd in &mut net.guest_fwds {
            fwd.unix_path = canonicalize_parent(std::mem::take(&mut fwd.unix_path));
        }

        let guestfwd_paths: Vec<PathBuf> = net.guest_fwds.iter().map(|g| g.unix_path.clone()).collect();
        // Pre-bind net-sup.sock and all TCP/UDP hostfwd listeners (or open vmnet-bridged)
        // BEFORE entering Seatbelt.
        let bound = BoundNetHelper::bind(NetHelperConfig { socket_path, net, bridge_interface })
            .map_err(|e| format!("bind net-helper: {e}"))?;
        // Bridged mode uses vmnet.framework XPC directly inside net-helper while guesthouse-vmm
        // remains strictly Seatbelt-confined.
        if jail_wanted() && !bound.is_bridged() {
            let unlink_refs = [bound.socket_path()];
            let guestfwd_refs: Vec<&Path> = guestfwd_paths.iter().map(PathBuf::as_path).collect();
            let udp_ports: Vec<u16> = bound
                .bound_hostfwd_ports()
                .into_iter()
                .filter_map(|(port, udp)| udp.then_some(port))
                .collect();
            let plan = guesthouse_jail::macos::plans::net_helper_with_policy(
                &unlink_refs,
                &guestfwd_refs,
                bound.host_loopback(),
                bound.uses_loopback_dns(),
            )
            .map_err(|e| format!("build net_helper Seatbelt plan: {e}"))?
            .with_net_helper_udp_hostfwd_ports(&udp_ports);
            guesthouse_jail::macos::apply(&plan)
                .map_err(|e| format!("apply net_helper Seatbelt plan: {e}"))?;
        }

        let stop = bound.stop_handle();
        let is_connected = bound.is_vmm_connected_fn();
        let _sig = SignalRelay::install_guarded(initial_ppid, is_connected, move || stop.stop())?;
        bound.run().map_err(|e| format!("run net-helper: {e}"))
    }

    fn run_usb_helper(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
        let mut socket_path = PathBuf::new();
        let mut vmm_pid_file: Option<PathBuf> = None;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--sock" => socket_path = PathBuf::from(next_val("--sock", &mut it)?),
                "--vmm-pid-file" => {
                    vmm_pid_file =
                        Some(canonicalize_parent(PathBuf::from(next_val("--vmm-pid-file", &mut it)?)));
                }
                other => return Err(format!("usb-helper: unknown flag '{other}'")),
            }
        }
        if socket_path.as_os_str().is_empty() {
            return Err("usb-helper requires --sock <path>".to_owned());
        }
        socket_path = canonicalize_parent(socket_path);
        let backend = std::sync::Arc::new(IokitUsbBackend::new());
        let bound = BoundUsbHelper::bind(UsbHelperConfig { socket_path, backend })
            .map_err(|e| format!("bind usb-helper: {e}"))?;
        let stop = bound.stop_handle();
        let _sig = SignalRelay::install_with_vmm_pid_file(initial_ppid, vmm_pid_file, move || stop.stop())?;
        bound.run().map_err(|e| format!("run usb-helper: {e}"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Read;
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::time::Duration;

        const CHILD_ENV: &str = "GH_KOSM_HELPER_PPID_WATCH_TEST";

        #[test]
        fn signal_relay_fires_immediately_when_initial_ppid_is_pid1() {
            let (tx, rx) = mpsc::channel();
            let _relay = SignalRelay::install(1, move || {
                let _ = tx.send(());
            })
            .expect("install SignalRelay with ppid=1");
            assert!(
                rx.recv_timeout(Duration::from_millis(200)).is_ok(),
                "SignalRelay must trigger immediately when orphaned to PID 1"
            );
        }

        #[test]
        fn signal_relay_triggers_on_parent_sigkill() {
            // Spawn a short-lived Python middleman that launches this test binary's helper
            // test, reports both PIDs, and blocks until we SIGKILL the middleman.
            let exe = std::env::current_exe().expect("current_exe");
            let py = concat!(
                "import os, subprocess, sys\n",
                "p = subprocess.Popen([sys.argv[1], '--exact', 'macos::tests::signal_relay_child_helper', '--nocapture'], ",
                "env={**os.environ, 'GH_KOSM_HELPER_PPID_WATCH_TEST': '1'}, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)\n",
                "found = ''\n",
                "for raw in p.stdout:\n",
                "    s = raw.decode(errors='replace').strip()\n",
                "    if 'WATCHING' in s:\n",
                "        found = s\n",
                "        break\n",
                "print(f'CHILD={p.pid} {found}', flush=True)\n",
                "sys.stdin.read()\n",
            );
            let mut mid = Command::new("/usr/bin/python3")
                .arg("-c")
                .arg(py)
                .arg(&exe)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn middleman");

            let mut out = mid.stdout.take().expect("mid stdout");
            let mut buf = [0u8; 256];
            let n = out.read(&mut buf).expect("read middleman ready line");
            let line = String::from_utf8_lossy(&buf[..n]);
            assert!(line.contains("WATCHING"), "child did not reach WATCHING: {line}");
            let child_pid: libc::pid_t = line
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("CHILD="))
                .expect("CHILD= pid")
                .parse()
                .expect("parse child pid");

            // SIGKILL the middleman parent directly!
            let _ = mid.kill();
            let _ = mid.wait();

            // Grandchild watching its parent via SignalRelay must exit cleanly within 2 s!
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let mut exited = false;
            while std::time::Instant::now() < deadline {
                // SAFETY: `kill(pid, 0)` probes process existence without sending a signal.
                let rc = unsafe { libc::kill(child_pid, 0) };
                if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if !exited {
                // SAFETY: best-effort cleanup if test fails.
                unsafe {
                    libc::kill(child_pid, libc::SIGKILL);
                }
            }
            assert!(exited, "child process {child_pid} stayed alive after parent SIGKILL");
        }

        #[test]
        fn signal_relay_child_helper() {
            if std::env::var_os(CHILD_ENV).is_none() {
                return;
            }
            // SAFETY: `getppid` is always safe to call.
            let ppid = unsafe { libc::getppid() };
            let (tx, rx) = mpsc::channel();
            let _relay = SignalRelay::install(ppid, move || {
                let _ = tx.send(());
            })
            .expect("install SignalRelay");
            println!("WATCHING");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            rx.recv_timeout(Duration::from_secs(5)).expect("parent death did not trigger SignalRelay");
        }

        #[test]
        fn signal_relay_guarded_stays_alive_while_connected_and_exits_when_disconnected() {
            let (tx, rx) = mpsc::channel();
            let _relay = SignalRelay::install_guarded(
                1,
                || true,
                move || {
                    let _ = tx.send(());
                },
            )
            .expect("install guarded SignalRelay");
            assert!(
                rx.recv_timeout(Duration::from_millis(150)).is_err(),
                "guarded SignalRelay must stay alive when keep_alive() is true"
            );
            drop(_relay);

            let (tx2, rx2) = mpsc::channel();
            let _relay2 = SignalRelay::install_guarded(
                1,
                || false,
                move || {
                    let _ = tx2.send(());
                },
            )
            .expect("install guarded SignalRelay disconnected");
            assert!(
                rx2.recv_timeout(Duration::from_millis(200)).is_ok(),
                "guarded SignalRelay must stop immediately when keep_alive() is false"
            );
        }

        #[test]
        fn signal_relay_vmm_pid_file_tracks_live_vmm_and_fires_on_vmm_exit() {
            let dir = std::env::temp_dir().join(format!("gh-sig-vmm-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let pid_file = dir.join("vmm.pid");

            // Missing pid file fires immediately when parent is dead (ppid=1).
            let (tx0, rx0) = mpsc::channel();
            let _r0 = SignalRelay::install_with_vmm_pid_file(1, Some(pid_file.clone()), move || {
                let _ = tx0.send(());
            })
            .expect("install missing pid file");
            assert!(rx0.recv_timeout(Duration::from_millis(200)).is_ok());

            // Live VMM process keeps relay alive until that process exits.
            let mut fake_vmm = Command::new("/bin/sleep").arg("10").spawn().expect("spawn sleep");
            std::fs::write(&pid_file, format!("{}\n", fake_vmm.id())).expect("write vmm.pid");
            let (tx1, rx1) = mpsc::channel();
            let _r1 = SignalRelay::install_with_vmm_pid_file(1, Some(pid_file.clone()), move || {
                let _ = tx1.send(());
            })
            .expect("install live vmm pid file");
            assert!(
                rx1.recv_timeout(Duration::from_millis(150)).is_err(),
                "relay must stay alive while VMM PID is running"
            );
            let _ = fake_vmm.kill();
            let _ = fake_vmm.wait();
            assert!(rx1.recv_timeout(Duration::from_secs(2)).is_ok(), "relay must fire once VMM PID exits");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
