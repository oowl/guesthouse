// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `swtpm-jail` subcommand for `guesthouse-kosm-helper`: applies TPM confinement
//! (`plans::swtpm` Seatbelt on macOS; Landlock + strict `filters::kosm_swtpm` allow-list seccomp
//! on Linux) and `execv`s `swtpm` in place with zero wrapper process.

#[cfg(target_os = "linux")]
use super::linux::{arm_parent_death_signal, canonicalize_parent, next_val, parse_bool, should_jail};
#[cfg(target_os = "macos")]
use super::macos::{canonicalize_parent, jail_wanted, next_val};
use std::ffi::{CString, c_char};
#[cfg(target_os = "macos")]
use std::ffi::{c_int, c_uint, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
const CS_OPS_TEAMID: c_uint = 14;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn csops(pid: libc::pid_t, ops: c_uint, useraddr: *mut c_void, usersize: libc::size_t) -> c_int;
}

#[cfg(target_os = "macos")]
fn process_has_team_id() -> bool {
    let mut buf = [0u8; 64];
    // SAFETY: `getpid` is always safe; `buf` is writable for `buf.len()` bytes.
    let rc = unsafe { csops(libc::getpid(), CS_OPS_TEAMID, buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return false;
    }
    let len = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    len > 8 && len <= buf.len() && buf[8] != 0
}

#[derive(Debug, PartialEq, Eq)]
struct SwtpmJailArgs {
    bin: PathBuf,
    state_dir: PathBuf,
    sock: PathBuf,
    log: PathBuf,
    lib_dirs: Vec<PathBuf>,
    #[cfg(target_os = "linux")]
    require_sandbox: bool,
    #[cfg(target_os = "linux")]
    detached: bool,
    swtpm_args: Vec<String>,
}

fn parse_swtpm_jail_args(args: &[String]) -> Result<SwtpmJailArgs, String> {
    let mut bin = PathBuf::new();
    let mut state_dir = PathBuf::new();
    let mut sock = PathBuf::new();
    let mut log = PathBuf::new();
    let mut lib_dirs = Vec::new();
    #[cfg(target_os = "linux")]
    let mut require_sandbox = true;
    #[cfg(target_os = "linux")]
    let mut detached = false;
    let mut swtpm_args = Vec::new();

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--" => {
                swtpm_args.extend(it.cloned());
                break;
            }
            "--bin" => bin = PathBuf::from(next_val("--bin", &mut it)?),
            "--state-dir" => state_dir = PathBuf::from(next_val("--state-dir", &mut it)?),
            #[cfg(target_os = "linux")]
            "--sock" | "--socket" => sock = PathBuf::from(next_val(arg, &mut it)?),
            #[cfg(target_os = "macos")]
            "--sock" => sock = PathBuf::from(next_val("--sock", &mut it)?),
            "--log" => log = PathBuf::from(next_val("--log", &mut it)?),
            "--lib-dir" => lib_dirs.push(PathBuf::from(next_val("--lib-dir", &mut it)?)),
            #[cfg(target_os = "linux")]
            "--require-sandbox" => {
                require_sandbox = parse_bool("--require-sandbox", next_val("--require-sandbox", &mut it)?)?;
            }
            #[cfg(target_os = "linux")]
            "--detached" | "--no-pdeathsig" => detached = true,
            other => return Err(format!("swtpm-jail: unknown flag '{other}'")),
        }
    }
    if bin.as_os_str().is_empty()
        || state_dir.as_os_str().is_empty()
        || sock.as_os_str().is_empty()
        || log.as_os_str().is_empty()
    {
        return Err("swtpm-jail requires --bin, --state-dir, --sock, and --log".to_owned());
    }
    Ok(SwtpmJailArgs {
        bin,
        state_dir,
        sock,
        log,
        lib_dirs,
        #[cfg(target_os = "linux")]
        require_sandbox,
        #[cfg(target_os = "linux")]
        detached,
        swtpm_args,
    })
}

fn push_existing_dir(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidate.is_dir() {
        return;
    }
    let resolved = std::fs::canonicalize(&candidate).unwrap_or(candidate);
    if !dirs.contains(&resolved) {
        dirs.push(resolved);
    }
}

#[cfg(target_os = "macos")]
fn collect_swtpm_lib_dirs(
    raw_bin: &Path,
    real_bin: &Path,
    explicit: &[PathBuf],
    signed_team: bool,
) -> Result<Vec<PathBuf>, String> {
    let mut dirs = Vec::new();
    for dir in explicit {
        let canon = std::fs::canonicalize(dir)
            .map_err(|e| format!("swtpm-jail: canonicalize --lib-dir '{}': {e}", dir.display()))?;
        if !dirs.contains(&canon) {
            dirs.push(canon);
        }
    }
    if let Some(bin_dir) = real_bin.parent() {
        push_existing_dir(&mut dirs, bin_dir.join("Frameworks"));
        push_existing_dir(&mut dirs, bin_dir.join("lib"));
        if let Some(parent) = bin_dir.parent() {
            push_existing_dir(&mut dirs, parent.join("Frameworks"));
            push_existing_dir(&mut dirs, parent.join("lib"));
        }
    }
    if !signed_team {
        let under_homebrew = raw_bin.starts_with("/opt/homebrew") || real_bin.starts_with("/opt/homebrew");
        if under_homebrew {
            for p in ["/opt/homebrew/lib", "/opt/homebrew/opt", "/opt/homebrew/Cellar"] {
                push_existing_dir(&mut dirs, PathBuf::from(p));
            }
        }
        let under_usr_local = raw_bin.starts_with("/usr/local") || real_bin.starts_with("/usr/local");
        if under_usr_local {
            for p in ["/usr/local/lib", "/usr/local/opt", "/usr/local/Cellar"] {
                push_existing_dir(&mut dirs, PathBuf::from(p));
            }
        }
    }
    Ok(dirs)
}

#[cfg(target_os = "linux")]
fn collect_linux_swtpm_lib_dirs(real_bin: &Path, explicit: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut dirs = Vec::new();
    for dir in explicit {
        let canon = std::fs::canonicalize(dir)
            .map_err(|e| format!("swtpm-jail: canonicalize --lib-dir '{}': {e}", dir.display()))?;
        if !dirs.contains(&canon) {
            dirs.push(canon);
        }
    }
    if let Some(bin_dir) = real_bin.parent() {
        push_existing_dir(&mut dirs, bin_dir.join("lib"));
        push_existing_dir(&mut dirs, bin_dir.join("lib64"));
        if let Some(parent) = bin_dir.parent() {
            push_existing_dir(&mut dirs, parent.join("lib"));
            push_existing_dir(&mut dirs, parent.join("lib64"));
        }
    }
    Ok(dirs)
}

#[cfg(target_os = "macos")]
pub(super) fn run_swtpm_jail(args: &[String]) -> Result<(), String> {
    let parsed = parse_swtpm_jail_args(args)?;
    let real_bin = std::fs::canonicalize(&parsed.bin)
        .map_err(|e| format!("swtpm-jail: canonicalize --bin '{}': {e}", parsed.bin.display()))?;
    let real_state_dir = std::fs::canonicalize(&parsed.state_dir)
        .map_err(|e| format!("swtpm-jail: canonicalize --state-dir '{}': {e}", parsed.state_dir.display()))?;
    let sock_path = canonicalize_parent(parsed.sock);
    let log_path = canonicalize_parent(parsed.log);
    let lib_dirs = collect_swtpm_lib_dirs(&parsed.bin, &real_bin, &parsed.lib_dirs, process_has_team_id())?;

    if jail_wanted() {
        let lib_refs: Vec<&Path> = lib_dirs.iter().map(PathBuf::as_path).collect();
        let plan = guesthouse_jail::macos::plans::swtpm(
            &real_bin,
            &real_state_dir,
            &sock_path,
            &log_path,
            &lib_refs,
        )
        .map_err(|e| format!("build swtpm Seatbelt plan: {e}"))?;
        guesthouse_jail::macos::apply(&plan).map_err(|e| format!("apply swtpm Seatbelt plan: {e}"))?;
    }

    exec_in_place(&real_bin, &parsed.swtpm_args)
}

/// Defense-in-depth check ensuring `swtpm` never receives directory-scoped Landlock `Grant::Own`
/// over a shared VMM run directory directly containing `vmm.sock`.
#[cfg(target_os = "linux")]
fn validate_dedicated_tpm_dir(flag: &str, dir: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(dir.join("vmm.sock")).is_ok() {
        return Err(format!(
            "swtpm-jail: {flag} directory '{}' directly contains 'vmm.sock'; place TPM files in a dedicated subdirectory",
            dir.display()
        ));
    }
    Ok(())
}

/// Enters Linux TPM confinement (`PR_SET_PDEATHSIG(SIGTERM)` + Landlock + strict
/// `filters::kosm_swtpm` allow-list seccomp) and `execv`s `swtpm` in place.
///
/// Callers must place `--sock` and `--log` inside a dedicated per-VM `<run_dir>/tpm/`
/// subdirectory so the directory-scoped Landlock `Grant::Own` on `sock_dir`/`log_dir` cannot
/// reach sibling sockets (such as `vmm.sock`) in `<run_dir>`.
#[cfg(target_os = "linux")]
pub(super) fn run_swtpm_jail(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let parsed = parse_swtpm_jail_args(args)?;
    let real_bin = std::fs::canonicalize(&parsed.bin)
        .map_err(|e| format!("swtpm-jail: canonicalize --bin '{}': {e}", parsed.bin.display()))?;
    let real_state_dir = std::fs::canonicalize(&parsed.state_dir)
        .map_err(|e| format!("swtpm-jail: canonicalize --state-dir '{}': {e}", parsed.state_dir.display()))?;
    let sock_path = canonicalize_parent(parsed.sock);
    let log_path = canonicalize_parent(parsed.log);
    let sock_dir = sock_path
        .parent()
        .filter(|p| p.is_dir())
        .ok_or_else(|| format!("swtpm-jail: parent dir of --sock '{}' does not exist", sock_path.display()))?
        .to_path_buf();
    let log_dir = log_path
        .parent()
        .filter(|p| p.is_dir())
        .ok_or_else(|| format!("swtpm-jail: parent dir of --log '{}' does not exist", log_path.display()))?
        .to_path_buf();
    validate_dedicated_tpm_dir("--sock", &sock_dir)?;
    validate_dedicated_tpm_dir("--log", &log_dir)?;
    validate_dedicated_tpm_dir("--state-dir", &real_state_dir)?;
    let lib_dirs = collect_linux_swtpm_lib_dirs(&real_bin, &parsed.lib_dirs)?;

    // Arm `PR_SET_PDEATHSIG(SIGTERM)` before confinement and `execv` (preserved across
    // non-setuid `execv` with `NO_NEW_PRIVS`) so an ungraceful parent death terminates `swtpm`,
    // unless `--detached` / `--no-pdeathsig` was requested for a short-lived launcher.
    if !parsed.detached && !arm_parent_death_signal(initial_ppid)? {
        return Ok(());
    }

    if should_jail("swtpm-jail", parsed.require_sandbox, 4) {
        #[cfg(target_arch = "x86_64")]
        {
            use guesthouse_jail::{Grant, Network, Plan, filters, landlock, seccomp, system};

            super::linux::check_linux_jail_prereqs(true).map_err(|e| format!("swtpm-jail: {e}"))?;
            // `filters::kosm_swtpm()` is a strict allow-list permitting `execve`, dynamic linker
            // mapping, Landlock-confined file I/O (including FD-only `fchmod`), and server-side
            // `AF_UNIX` `SOCK_STREAM` bind/listen/accept, while blocking IP/netlink/packet
            // sockets, `connect`, path `chmod`/`fchmodat`/`fchmodat2`/`utimensat`, `ptrace`,
            // `io_uring_*`, `unshare`, `mount`, `bpf`, and GPU/KVM ioctls with `EPERM`.
            let filter = filters::kosm_swtpm();
            seccomp::ready(&filter)
                .map_err(|e| format!("swtpm-jail: compile kosm_swtpm seccomp filter: {e}"))?;

            let mut plan = Plan { paths: Vec::new(), network: Network::none() };
            system::grant_programs(&mut plan);
            for dir in ["/lib", "/lib64", "/bin"] {
                plan.grant(Grant::Run, dir);
            }
            plan.grant(Grant::Run, &real_bin);
            for dir in &lib_dirs {
                plan.grant(Grant::Run, dir);
            }
            for ro in
                ["/etc/ld.so.cache", system::LINKED_SETTINGS, "/etc/ssl", "/etc/pki", "/etc/crypto-policies"]
            {
                plan.grant(Grant::Read, ro);
            }
            for dev in ["/dev/null", "/dev/random", "/dev/urandom"] {
                plan.grant(Grant::Device, dev);
            }
            plan.grant(Grant::Own, &real_state_dir);
            if sock_dir != real_state_dir {
                plan.grant(Grant::Own, &sock_dir);
            }
            if log_dir != sock_dir && log_dir != real_state_dir {
                plan.grant(Grant::Own, &log_dir);
            }

            landlock::apply(&plan).map_err(|e| format!("swtpm-jail: apply Landlock plan: {e}"))?;
            seccomp::install(&filter, seccomp::Threads::All)
                .map_err(|e| format!("swtpm-jail: install kosm_swtpm seccomp filter: {e}"))?;
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (&real_state_dir, &sock_dir, &log_dir, &lib_dirs);
            return Err("swtpm-jail: strict Linux Landlock/seccomp confinement requires x86_64".to_owned());
        }
    }

    exec_in_place(&real_bin, &parsed.swtpm_args)
}

fn exec_in_place(real_bin: &Path, swtpm_args: &[String]) -> Result<(), String> {
    let mut c_args = Vec::with_capacity(1 + swtpm_args.len());
    c_args.push(
        CString::new(real_bin.as_os_str().as_bytes())
            .map_err(|_| "swtpm-jail: --bin contains NUL byte".to_owned())?,
    );
    for a in swtpm_args {
        c_args
            .push(CString::new(a.as_str()).map_err(|_| "swtpm-jail: argument contains NUL byte".to_owned())?);
    }
    let mut argv: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    argv.push(std::ptr::null());

    // Replace this helper process in place so `swtpm` inherits the sandbox with
    // zero extra wrapper process overhead.
    // SAFETY: `c_args` live for the call, `argv` is NUL-terminated; on success never returns.
    unsafe {
        libc::execv(c_args[0].as_ptr(), argv.as_ptr());
    }
    Err(format!("swtpm-jail: execv '{}' failed: {}", real_bin.display(), std::io::Error::last_os_error()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use std::process::Command;

    #[test]
    fn swtpm_jail_arg_parser_and_lib_dir_discovery() {
        let args: Vec<String> = [
            "--bin",
            "/app/Contents/Helpers/swtpm",
            "--state-dir",
            "/tmp/vm/tpm",
            "--sock",
            "/tmp/vm/tpm.sock",
            "--log",
            "/tmp/vm/swtpm.log",
            "--lib-dir",
            "/tmp/extra-lib",
            "--",
            "socket",
            "--tpm2",
            "--terminate",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        let parsed = parse_swtpm_jail_args(&args).expect("parse swtpm-jail args");
        assert_eq!(parsed.bin, PathBuf::from("/app/Contents/Helpers/swtpm"));
        assert_eq!(parsed.state_dir, PathBuf::from("/tmp/vm/tpm"));
        assert_eq!(parsed.sock, PathBuf::from("/tmp/vm/tpm.sock"));
        assert_eq!(parsed.log, PathBuf::from("/tmp/vm/swtpm.log"));
        assert_eq!(parsed.lib_dirs, vec![PathBuf::from("/tmp/extra-lib")]);
        assert_eq!(parsed.swtpm_args, vec!["socket", "--tpm2", "--terminate"]);

        assert!(parse_swtpm_jail_args(&[]).is_err());
        assert!(parse_swtpm_jail_args(&["--unknown".to_owned()]).is_err());

        #[cfg(target_os = "macos")]
        {
            // Bundle layout: Contents/Helpers/swtpm discovers sibling Contents/Frameworks.
            let dir = std::env::temp_dir().join(format!("gh-swtpm-jail-dirs-{}", std::process::id()));
            let helpers = dir.join("Contents/Helpers");
            let frameworks = dir.join("Contents/Frameworks");
            std::fs::create_dir_all(&helpers).unwrap();
            std::fs::create_dir_all(&frameworks).unwrap();
            let fake_bin = helpers.join("swtpm");
            std::fs::write(&fake_bin, b"stub").unwrap();
            let real_bin = std::fs::canonicalize(&fake_bin).unwrap();
            let real_fw = std::fs::canonicalize(&frameworks).unwrap();

            let discovered =
                collect_swtpm_lib_dirs(&fake_bin, &real_bin, &[], true).expect("collect bundle lib dirs");
            assert!(discovered.contains(&real_fw), "expected {real_fw:?} in {discovered:?}");
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[cfg(target_os = "linux")]
        {
            assert!(!parsed.detached);
            for flag in ["--detached", "--no-pdeathsig"] {
                let det_args: Vec<String> = [
                    "--bin",
                    "/usr/bin/swtpm",
                    "--state-dir",
                    "/tmp/vm/tpm",
                    "--sock",
                    "/tmp/vm/tpm.sock",
                    "--log",
                    "/tmp/vm/swtpm.log",
                    flag,
                    "--",
                    "socket",
                ]
                .into_iter()
                .map(ToOwned::to_owned)
                .collect();
                let det_parsed = parse_swtpm_jail_args(&det_args).expect("parse detached swtpm-jail");
                assert!(det_parsed.detached, "swtpm-jail must accept {flag}");
                assert_eq!(det_parsed.swtpm_args, vec!["socket"]);
            }

            let dir = std::env::temp_dir().join(format!("gh-swtpm-jail-dirs-linux-{}", std::process::id()));
            let bin_dir = dir.join("bin");
            let lib_dir = dir.join("lib");
            std::fs::create_dir_all(&bin_dir).unwrap();
            std::fs::create_dir_all(&lib_dir).unwrap();
            let fake_bin = bin_dir.join("swtpm");
            std::fs::write(&fake_bin, b"stub").unwrap();
            let real_bin = std::fs::canonicalize(&fake_bin).unwrap();
            let real_lib = std::fs::canonicalize(&lib_dir).unwrap();

            let discovered = collect_linux_swtpm_lib_dirs(&real_bin, &[]).expect("collect linux lib dirs");
            assert!(discovered.contains(&real_lib), "expected {real_lib:?} in {discovered:?}");

            // Dedicated TPM subdir passes; shared run_dir containing `vmm.sock` is refused.
            let tpm_sub = dir.join("tpm");
            std::fs::create_dir_all(&tpm_sub).unwrap();
            assert!(validate_dedicated_tpm_dir("--sock", &tpm_sub).is_ok());
            assert!(validate_dedicated_tpm_dir("--log", &dir).is_ok());
            let _vmm = std::os::unix::net::UnixListener::bind(dir.join("vmm.sock")).unwrap();
            assert!(validate_dedicated_tpm_dir("--sock", &dir).is_err());
            assert!(validate_dedicated_tpm_dir("--log", &dir).is_err());
            assert!(validate_dedicated_tpm_dir("--sock", &tpm_sub).is_ok());

            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[cfg(target_os = "macos")]
    const SWTPM_JAIL_CHILD_ENV: &str = "GH_SWTPM_JAIL_EXEC_STAGE";

    #[cfg(target_os = "macos")]
    #[test]
    fn swtpm_jail_applies_seatbelt_and_execv_replaces_process() {
        let dir = std::env::temp_dir().join(format!("gh-swtpm-jail-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("tpm");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sock = dir.join("tpm.sock");
        let log = dir.join("swtpm.log");

        let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let status = Command::new(&exe)
            .args(["--exact", "swtpm::tests::swtpm_jail_exec_child", "--nocapture"])
            .env(SWTPM_JAIL_CHILD_ENV, "launch")
            .env("GH_SWTPM_STATE", &state_dir)
            .env("GH_SWTPM_SOCK", &sock)
            .env("GH_SWTPM_LOG", &log)
            .status()
            .expect("spawn swtpm_jail_exec_child");
        assert!(status.success(), "swtpm-jail e2e child failed: {status}");
        assert_eq!(std::fs::read(state_dir.join("permall")).unwrap(), b"ok");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "jailed\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swtpm_jail_exec_child() {
        let Ok(stage) = std::env::var(SWTPM_JAIL_CHILD_ENV) else {
            return;
        };
        let state_dir = PathBuf::from(std::env::var_os("GH_SWTPM_STATE").unwrap());
        let sock = PathBuf::from(std::env::var_os("GH_SWTPM_SOCK").unwrap());
        let log = PathBuf::from(std::env::var_os("GH_SWTPM_LOG").unwrap());
        match stage.as_str() {
            "launch" => {
                let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
                // SAFETY: single-threaded test child updating env before execv.
                unsafe {
                    std::env::set_var(SWTPM_JAIL_CHILD_ENV, "jailed");
                }
                let args = vec![
                    "--bin".to_owned(),
                    exe.to_string_lossy().into_owned(),
                    "--state-dir".to_owned(),
                    state_dir.to_string_lossy().into_owned(),
                    "--sock".to_owned(),
                    sock.to_string_lossy().into_owned(),
                    "--log".to_owned(),
                    log.to_string_lossy().into_owned(),
                    "--".to_owned(),
                    "--exact".to_owned(),
                    "swtpm::tests::swtpm_jail_exec_child".to_owned(),
                ];
                run_swtpm_jail(&args).expect("run_swtpm_jail must execv and never return");
            }
            "jailed" => {
                std::fs::write(state_dir.join("permall"), b"ok").expect("write inside state_dir");
                std::fs::write(&log, b"jailed\n").expect("write log");
                let _l = std::os::unix::net::UnixListener::bind(&sock).expect("bind permitted sock");
                let _ = std::fs::remove_file(&sock);
                assert_eq!(
                    std::fs::read("/etc/passwd").unwrap_err().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                let echo = c"/bin/echo";
                let argv: [*const c_char; 2] = [echo.as_ptr(), std::ptr::null()];
                // SAFETY: expected to fail with EPERM without replacing image.
                let rc = unsafe { libc::execv(echo.as_ptr(), argv.as_ptr()) };
                assert_eq!(rc, -1);
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            }
            other => panic!("unexpected stage {other}"),
        }
    }
}
