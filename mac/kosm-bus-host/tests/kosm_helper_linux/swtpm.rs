// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The guest's TPM.

use super::*;

#[test]
fn swtpm_jail_execv_handoff_enforces_landlock_and_tpm_seccomp() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("swtpm_jail");
    // Place `swtpm` state, socket, and log inside a dedicated `<run_dir>/tpm/` subdirectory so
    // `swtpm-jail` never needs Landlock access to `<run_dir>` or sibling `vmm.sock`.
    let tpm_dir = dir.path().join("tpm");
    fs::create_dir_all(&tpm_dir).unwrap();
    let state_dir = tpm_dir.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let sock = tpm_dir.join("tpm.sock");
    let log = tpm_dir.join("swtpm.log");
    let sibling_vmm_file = dir.path().join("vmm.sock.marker");
    fs::write(&sibling_vmm_file, "vmm-private\n").unwrap();
    fs::set_permissions(&sibling_vmm_file, fs::Permissions::from_mode(0o644)).unwrap();

    // 1. Exec `/usr/bin/true` (or `/bin/true`) cleanly through swtpm-jail under `kosm_swtpm`.
    let true_bin = ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .expect("system true binary");
    let out_true = Command::new(HELPER_BIN)
        .args([
            "swtpm-jail",
            "--bin",
            true_bin,
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--sock",
            sock.to_str().unwrap(),
            "--log",
            log.to_str().unwrap(),
            "--",
        ])
        .env_remove("GUESTHOUSE_JAIL")
        .output()
        .expect("run swtpm-jail with true");
    assert!(
        out_true.status.success(),
        "swtpm-jail true failed: {}\nstderr:\n{}",
        out_true.status,
        String::from_utf8_lossy(&out_true.stderr)
    );

    // 1b. Verify `PR_SET_PDEATHSIG(SIGTERM)` survives `execv` on the main thread (`libtest` runs
    //     test functions on a worker thread, where Linux clears per-thread `pdeath_signal`).
    let pdeath_src = dir.path().join("pdeath_probe.c");
    let pdeath_bin = dir.path().join("pdeath_probe");
    fs::write(
        &pdeath_src,
        r#"
#define _GNU_SOURCE
#include <signal.h>
#include <sys/prctl.h>
#include <unistd.h>
int main(void) {
    int sig = 0;
    if (gettid() != getpid()) return 10;
    if (prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1) return 11;
    if (prctl(PR_GET_SECCOMP, 0, 0, 0, 0) != 2) return 12;
    if (prctl(PR_GET_PDEATHSIG, &sig, 0, 0, 0) != 0) return 13;
    if (sig != SIGTERM) return 14;
    return 0;
}
"#,
    )
    .expect("write pdeath_probe.c");
    let cc_out = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(&pdeath_src)
        .arg("-o")
        .arg(&pdeath_bin)
        .output()
        .expect("compile pdeath_probe");
    assert!(cc_out.status.success(), "cc pdeath_probe failed:\n{}", String::from_utf8_lossy(&cc_out.stderr));
    let out_pdeath = Command::new(HELPER_BIN)
        .args([
            "swtpm-jail",
            "--bin",
            pdeath_bin.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--sock",
            sock.to_str().unwrap(),
            "--log",
            log.to_str().unwrap(),
            "--",
        ])
        .env_remove("GUESTHOUSE_JAIL")
        .output()
        .expect("run swtpm-jail pdeath_probe");
    assert!(
        out_pdeath.status.success(),
        "swtpm-jail pdeath_probe failed ({}):\nstderr:\n{}",
        out_pdeath.status,
        String::from_utf8_lossy(&out_pdeath.stderr)
    );

    // 2. Re-exec this test binary via swtpm-jail and assert permitted writes + denied paths/net/
    //    path-chmod/connect/ptrace/prlimit64.
    let secret_dir = TempDir::new("swtpm_outside_secret");
    let outside_secret = secret_dir.path().join("secret.txt");
    fs::write(&outside_secret, "top-secret\n").unwrap();
    fs::set_permissions(&outside_secret, fs::Permissions::from_mode(0o644)).unwrap();

    let exe = fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    let out = Command::new(HELPER_BIN)
        .args([
            "swtpm-jail",
            "--bin",
            exe.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--sock",
            sock.to_str().unwrap(),
            "--log",
            log.to_str().unwrap(),
            "--",
            "--exact",
            "swtpm::swtpm_jail_probe_child",
            "--nocapture",
        ])
        .env_remove("GUESTHOUSE_JAIL")
        .env(SWTPM_PROBE_ENV, "1")
        .env("GH_SWTPM_STATE", &state_dir)
        .env("GH_SWTPM_SOCK", &sock)
        .env("GH_SWTPM_LOG", &log)
        .env("GH_SWTPM_OUTSIDE_SECRET", &outside_secret)
        .env("GH_SWTPM_SIBLING_VMM", &sibling_vmm_file)
        .output()
        .expect("run swtpm-jail probe child");
    assert!(
        out.status.success(),
        "swtpm-jail probe child failed ({}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(state_dir.join("permall")).unwrap(), b"ok");
    assert_eq!(fs::read_to_string(&log).unwrap(), "jailed\n");
}

/// The real `swtpm` sets its socket's mode after it binds, and gives up if it can't.
#[test]
fn swtpm_jail_serves_the_real_swtpm_on_a_private_socket() {
    let Some(swtpm) = ["/usr/bin/swtpm", "/usr/local/bin/swtpm"].into_iter().find(|p| Path::new(p).is_file())
    else {
        return;
    };
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("swtpm_real");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let sock = dir.path().join("tpm.sock");
    let log = dir.path().join("swtpm.log");
    let mut child = Command::new(HELPER_BIN)
        .args(["swtpm-jail", "--bin", swtpm, "--state-dir", state_dir.to_str().unwrap()])
        .args(["--sock", sock.to_str().unwrap(), "--log", log.to_str().unwrap()])
        .args(["--", "socket", "--tpm2", "--terminate"])
        .args(["--tpmstate", &format!("dir={}", state_dir.display())])
        .args(["--ctrl", &format!("type=unixio,path={}", sock.display())])
        .args(["--log", &format!("file={}", log.display())])
        .env_remove("GUESTHOUSE_JAIL")
        .spawn()
        .expect("run swtpm-jail with swtpm");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match UnixStream::connect(&sock) {
            Ok(stream) => break stream,
            Err(err) => {
                let ended = child.try_wait().unwrap();
                assert!(
                    ended.is_none() && Instant::now() < deadline,
                    "no swtpm on its socket ({err}, {ended:?}): {}",
                    fs::read_to_string(&log).unwrap_or_default()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    assert_eq!(fs::metadata(&sock).unwrap().permissions().mode() & 0o077, 0);

    // CMD_GET_CAPABILITY: a zero result and the capabilities.
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.write_all(&1u32.to_be_bytes()).unwrap();
    let mut reply = [0u8; 8];
    stream.read_exact(&mut reply).unwrap();
    assert_eq!(reply[..4], [0; 4]);
    assert_ne!(reply[4..], [0; 4]);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn swtpm_jail_probe_child() {
    if std::env::var_os(SWTPM_PROBE_ENV).is_none() {
        return;
    }
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let state_dir = PathBuf::from(std::env::var_os("GH_SWTPM_STATE").unwrap());
    let sock = PathBuf::from(std::env::var_os("GH_SWTPM_SOCK").unwrap());
    let log = PathBuf::from(std::env::var_os("GH_SWTPM_LOG").unwrap());
    let outside_secret = PathBuf::from(std::env::var_os("GH_SWTPM_OUTSIDE_SECRET").unwrap());
    let sibling_vmm = PathBuf::from(std::env::var_os("GH_SWTPM_SIBLING_VMM").unwrap());

    // SAFETY: read-only prctl queries taking valid scalar args.
    assert_eq!(unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) }, 1);
    assert_eq!(unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) }, 2);

    // Permitted: write inside state_dir, FD-only fchmod on an opened file inside state_dir,
    // write log, bind & unlink sock.
    let permall = state_dir.join("permall");
    fs::write(&permall, b"ok").expect("write inside state_dir");
    let permall_file = fs::OpenOptions::new().read(true).write(true).open(&permall).expect("open permall");
    // SAFETY: `permall_file` is a valid opened descriptor in `state_dir`.
    assert_eq!(
        unsafe { libc::fchmod(permall_file.as_raw_fd(), 0o600) },
        0,
        "FD-only fchmod must succeed in swtpm-jail"
    );
    fs::write(&log, b"jailed\n").expect("write log");
    let listener = UnixListener::bind(&sock).expect("bind permitted swtpm sock");
    drop(listener);
    fs::remove_file(&sock).expect("unlink permitted swtpm sock");

    // Denied by Landlock: opening files outside granted dirs (parent run_dir sibling, outside
    // secret, /etc/passwd, /etc/shadow).
    for denied in
        [sibling_vmm.as_path(), outside_secret.as_path(), Path::new("/etc/passwd"), Path::new("/etc/shadow")]
    {
        let err = match fs::read(denied) {
            Ok(_) => panic!("reading {} must be denied", denied.display()),
            Err(err) => err,
        };
        assert_eq!(
            err.kind(),
            ErrorKind::PermissionDenied,
            "reading {} expected PermissionDenied, got {err:?}",
            denied.display()
        );
    }

    // Denied by `kosm_swtpm()` seccomp with EPERM: IP, netlink, packet, and Unix DGRAM sockets.
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM),
        (libc::AF_INET6, libc::SOCK_DGRAM),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
        (libc::AF_UNIX, libc::SOCK_DGRAM),
    ] {
        // SAFETY: scalar socket args; `kosm_swtpm()` rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "swtpm-jail must deny socket({domain}, {kind})");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    }

    // Denied by `kosm_swtpm()` seccomp: `connect` on AF_UNIX SOCK_STREAM must return EPERM.
    // SAFETY: creating an AF_UNIX SOCK_STREAM socket (allowed for server bind/listen).
    let raw_unix = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unix >= 0);
    // SAFETY: zeroed sockaddr_un populated for connect probe; seccomp rejects with EPERM.
    let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let rc = unsafe {
        libc::connect(raw_unix, (&raw const sa).cast(), size_of::<libc::sockaddr_un>() as libc::socklen_t)
    };
    let connect_errno = std::io::Error::last_os_error().raw_os_error();
    // SAFETY: `raw_unix` was returned by `socket`.
    unsafe { libc::close(raw_unix) };
    assert_eq!(rc, -1, "swtpm-jail must deny connect()");
    assert_eq!(connect_errno, Some(libc::EPERM));

    // Skipped by `kosm_swtpm()` seccomp: path-based chmod/fchmodat say they worked, as `swtpm` exits
    // if it can't set its socket's mode, but the file keeps its mode (0600 from the fchmod above).
    let permall_cstr = CString::new(permall.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path; seccomp answers before VFS.
    assert_eq!(unsafe { sys_chmod(permall_cstr.as_ptr(), 0o666) }, 0);
    // SAFETY: valid NUL-terminated path; seccomp answers before VFS.
    assert_eq!(
        unsafe {
            libc::syscall(libc::SYS_fchmodat, libc::AT_FDCWD, permall_cstr.as_ptr(), 0o666 as libc::mode_t, 0)
        },
        0
    );
    assert_eq!(fs::metadata(&permall).unwrap().permissions().mode() & 0o777, 0o600);

    // Denied by `kosm_swtpm()` seccomp: path-based fchmodat2/utimensat -> EPERM.
    // SAFETY: valid NUL-terminated path; seccomp rejects with EPERM before VFS.
    assert_eq!(
        unsafe {
            libc::syscall(SYS_FCHMODAT2, libc::AT_FDCWD, permall_cstr.as_ptr(), 0o600 as libc::mode_t, 0)
        },
        -1
    );
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    // SAFETY: valid NUL-terminated path; seccomp rejects with EPERM before VFS.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_utimensat,
                libc::AT_FDCWD,
                permall_cstr.as_ptr(),
                std::ptr::null::<libc::timespec>(),
                0,
            )
        },
        -1
    );
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));

    // Denied by `kosm_swtpm()` seccomp: ptrace, unshare, cross-PID prlimit64, GPU/KVM ioctls -> EPERM.
    // SAFETY: scalar ptrace probe rejected by seccomp with EPERM.
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    // SAFETY: scalar unshare probe rejected by seccomp with EPERM.
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    let mut parent_rlim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: cross-PID prlimit64 rejected by seccomp with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_prlimit64,
                libc::getppid(),
                libc::RLIMIT_NOFILE,
                std::ptr::null::<libc::rlimit>(),
                &raw mut parent_rlim,
            )
        },
        -1
    );
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    let mut scratch = [0u8; 64];
    for cmd in [0xc040_6400u32, 0x0000_AE00u32] {
        // SAFETY: `permall_file` is open; seccomp rejects DRM and KVM ioctls with EPERM.
        assert_eq!(
            unsafe { libc::ioctl(permall_file.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) },
            -1
        );
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    }

    // Denied by both Landlock and `kosm_swtpm()` seccomp: TCP bind must fail with PermissionDenied.
    let tcp_err = TcpListener::bind(("127.0.0.1", 0)).expect_err("TCP bind must be denied in swtpm-jail");
    assert_eq!(tcp_err.kind(), ErrorKind::PermissionDenied, "unexpected TCP bind error: {tcp_err:?}");
}
