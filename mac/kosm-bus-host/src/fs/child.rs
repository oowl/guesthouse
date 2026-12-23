// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Spawn and reap `guesthouse-fsd --shm` with fixed descriptors for the shared slabs.

#[cfg(target_os = "macos")]
use super::shm::move_fd_above;
use super::shm::{GHFS_CTRL_FD, GHFS_SHM_FD};
use crate::FsConfig;
use crate::shm::set_nonblock;
#[cfg(target_os = "macos")]
use crate::shm::set_nosigpipe;
use std::ffi::c_int;
#[cfg(target_os = "macos")]
use std::ffi::{CString, c_char};
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::FromRawFd;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn posix_spawn_file_actions_addchdir_np(
        file_actions: *mut libc::posix_spawn_file_actions_t,
        path: *const c_char,
    ) -> c_int;
    fn posix_spawn_file_actions_addinherit_np(
        file_actions: *mut libc::posix_spawn_file_actions_t,
        filedes: c_int,
    ) -> c_int;
}

#[derive(Clone, Debug)]
pub(super) struct FsdSpawnSpec {
    fsd_bin: PathBuf,
    share_path: PathBuf,
    mode_arg: &'static str,
    cache_ms: u32,
}

pub(super) struct FsdProcess {
    pid: libc::pid_t,
    pub(super) started_at: Instant,
}

impl FsdProcess {
    #[inline]
    pub(super) fn pid(&self) -> libc::pid_t {
        self.pid
    }

    pub(super) fn terminate_and_reap(self) {
        terminate_and_reap_pid(self.pid);
    }
}

pub(super) struct FsdChild {
    pid: libc::pid_t,
    pub(super) req_tx: OwnedFd,
    pub(super) rep_rx: OwnedFd,
    pub(super) started_at: Instant,
}

impl FsdChild {
    #[cfg(target_os = "linux")]
    pub(super) fn spawn(spec: &FsdSpawnSpec, shm_fd: RawFd, ctrl_fd: RawFd) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        debug_assert!(shm_fd > GHFS_CTRL_FD && ctrl_fd > GHFS_CTRL_FD);
        let (req_r, req_w) = std::io::pipe()?;
        let (rep_r, rep_w) = std::io::pipe()?;
        set_nonblock(req_w.as_raw_fd())?;
        set_nonblock(rep_r.as_raw_fd())?;
        let parent = std::process::id();
        let mut cmd = Command::new(&spec.fsd_bin);
        cmd.env_clear()
            .current_dir("/")
            .arg("--shm")
            .arg(spec.mode_arg)
            .arg(&spec.share_path)
            .stdin(req_r)
            .stdout(rep_w)
            .stderr(Stdio::null());
        if spec.cache_ms > 0 {
            cmd.arg(spec.cache_ms.to_string());
        }
        // SAFETY: both sources are held above fd 4 for the duration of spawn.
        // Only async-signal-safe operations run between fork and exec. Mark
        // descriptors >= 5 CLOEXEC so the std exec-error pipe still works.
        unsafe {
            cmd.pre_exec(move || {
                // The child must never gain privileges by executing a setuid file.
                #[cfg(target_arch = "x86_64")]
                guesthouse_jail::no_new_privileges()?;
                // guesthouse-jail's Linux seccomp tables are x86_64-only.
                #[cfg(not(target_arch = "x86_64"))]
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                if libc::dup2(shm_fd, GHFS_SHM_FD) < 0
                    || libc::dup2(ctrl_fd, GHFS_CTRL_FD) < 0
                    || libc::syscall(libc::SYS_close_range, 5u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Reaping is shared with the supervisor through waitpid.
        let pid = cmd.spawn()?.id() as libc::pid_t;
        Ok(Self { pid, req_tx: req_w.into(), rep_rx: rep_r.into(), started_at: Instant::now() })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn spawn(spec: &FsdSpawnSpec, shm_fd: RawFd, ctrl_fd: RawFd) -> io::Result<Self> {
        let c_bin = CString::new(spec.fsd_bin.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "fsd_bin contains NUL"))?;
        let c_share = CString::new(spec.share_path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "share_path contains NUL"))?;
        let c_shm_flag = CString::new("--shm").expect("static");
        let c_mode = CString::new(spec.mode_arg).expect("static");
        let c_cache = if spec.cache_ms > 0 {
            Some(CString::new(spec.cache_ms.to_string()).expect("digits"))
        } else {
            None
        };

        let mut req_fds = [-1 as c_int; 2];
        let mut rep_fds = [-1 as c_int; 2];
        // SAFETY: `req_fds` and `rep_fds` are 2-element `c_int` arrays.
        if unsafe { libc::pipe(req_fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `req_fds` were created by `pipe`.
        let req_r_raw = unsafe { OwnedFd::from_raw_fd(req_fds[0]) };
        // SAFETY: `req_fds[1]` was created by `pipe`.
        let req_w_raw = unsafe { OwnedFd::from_raw_fd(req_fds[1]) };

        // SAFETY: `rep_fds` is a 2-element `c_int` array.
        if unsafe { libc::pipe(rep_fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `rep_fds[0]` was created by `pipe`.
        let rep_r_raw = unsafe { OwnedFd::from_raw_fd(rep_fds[0]) };
        // SAFETY: `rep_fds[1]` was created by `pipe`.
        let rep_w_raw = unsafe { OwnedFd::from_raw_fd(rep_fds[1]) };

        // Move all 4 pipe ends strictly above FD 4 so adddup2(0/1/3/4) cannot collide.
        let req_r = move_fd_above(req_r_raw, GHFS_CTRL_FD + 1)?;
        let req_w = move_fd_above(req_w_raw, GHFS_CTRL_FD + 1)?;
        let rep_r = move_fd_above(rep_r_raw, GHFS_CTRL_FD + 1)?;
        let rep_w = move_fd_above(rep_w_raw, GHFS_CTRL_FD + 1)?;

        set_nonblock(req_w.as_raw_fd())?;
        set_nosigpipe(req_w.as_raw_fd())?;
        set_nonblock(rep_r.as_raw_fd())?;

        // Ensure both SHM FDs are strictly above FD 4 (guaranteed by PshmRegion::create_unlinked).
        debug_assert!(shm_fd > GHFS_CTRL_FD);
        debug_assert!(ctrl_fd > GHFS_CTRL_FD);

        let mut argv_ptrs: Vec<*mut c_char> = vec![
            c_bin.as_ptr().cast_mut(),
            c_shm_flag.as_ptr().cast_mut(),
            c_mode.as_ptr().cast_mut(),
            c_share.as_ptr().cast_mut(),
        ];
        if let Some(ref c_ms) = c_cache {
            argv_ptrs.push(c_ms.as_ptr().cast_mut());
        }
        argv_ptrs.push(std::ptr::null_mut());
        let env_ptrs: [*mut c_char; 1] = [std::ptr::null_mut()];

        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        let mut fa: libc::posix_spawn_file_actions_t = std::ptr::null_mut();

        // SAFETY: `attr` is initialized and always destroyed before returning.
        let mut rc = unsafe { libc::posix_spawnattr_init(&mut attr) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        // SAFETY: `attr` is initialized.
        rc = unsafe { libc::posix_spawnattr_setflags(&mut attr, libc::POSIX_SPAWN_CLOEXEC_DEFAULT as i16) };
        if rc != 0 {
            // SAFETY: `attr` was initialized.
            unsafe { libc::posix_spawnattr_destroy(&mut attr) };
            return Err(io::Error::from_raw_os_error(rc));
        }

        // SAFETY: `fa` is initialized and always destroyed before returning.
        rc = unsafe { libc::posix_spawn_file_actions_init(&mut fa) };
        if rc != 0 {
            // SAFETY: `attr` was initialized.
            unsafe { libc::posix_spawnattr_destroy(&mut attr) };
            return Err(io::Error::from_raw_os_error(rc));
        }

        let mut pid: libc::pid_t = -1;
        // SAFETY: all source descriptors (`req_r`, `rep_w`, `shm_fd`, `ctrl_fd`) are open and > 4;
        // `c_bin`, `argv_ptrs`, and `env_ptrs` are NUL-terminated for the duration of `posix_spawn`.
        unsafe {
            if rc == 0 {
                rc = posix_spawn_file_actions_addchdir_np(&mut fa, c"/".as_ptr());
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, req_r.as_raw_fd(), libc::STDIN_FILENO);
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, rep_w.as_raw_fd(), libc::STDOUT_FILENO);
            }
            if rc == 0 {
                rc = posix_spawn_file_actions_addinherit_np(&mut fa, libc::STDERR_FILENO);
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, shm_fd, GHFS_SHM_FD);
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_adddup2(&mut fa, ctrl_fd, GHFS_CTRL_FD);
            }
            if rc == 0 {
                rc = libc::posix_spawn(
                    &mut pid,
                    c_bin.as_ptr(),
                    &fa,
                    &attr,
                    argv_ptrs.as_ptr(),
                    env_ptrs.as_ptr(),
                );
            }
            libc::posix_spawn_file_actions_destroy(&mut fa);
            libc::posix_spawnattr_destroy(&mut attr);
        }

        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }

        // Child ends (`req_r`, `rep_w`) close automatically on drop here.
        Ok(Self { pid, req_tx: req_w, rep_rx: rep_r, started_at: Instant::now() })
    }

    #[inline]
    pub(super) fn pid(&self) -> libc::pid_t {
        self.pid
    }

    /// Splits a spawned child into its process handle (`FsdProcess`, retained by `FsdSupervisor`
    /// for reaping) and `(req_tx, rep_rx)` pipe descriptors (transferred to `FsWorker` via
    /// `SCM_RIGHTS` and dropped by the supervisor immediately after sending).
    pub(super) fn into_process_and_pipes(self) -> (FsdProcess, OwnedFd, OwnedFd) {
        (FsdProcess { pid: self.pid, started_at: self.started_at }, self.req_tx, self.rep_rx)
    }

    pub(super) fn terminate_and_reap(self) {
        let pid = self.pid;
        // Close pipes first so child sees EOF on stdin and can exit cleanly on its own.
        drop(self.req_tx);
        drop(self.rep_rx);
        terminate_and_reap_pid(pid);
    }
}

fn terminate_and_reap_pid(pid: libc::pid_t) {
    if pid <= 0 {
        return;
    }
    if waitpid_bounded(pid, Duration::from_millis(100)) {
        return;
    }
    // SAFETY: `pid` is our child process, not yet reaped.
    let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
    if waitpid_bounded(pid, Duration::from_millis(200)) {
        return;
    }
    // SAFETY: `pid` did not exit after SIGTERM; force kill before blocking waitpid.
    let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
    let mut status: c_int = 0;
    loop {
        // SAFETY: `pid` is our unreaped child process.
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn waitpid_bounded(pid: libc::pid_t, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut status: c_int = 0;
    loop {
        // SAFETY: `pid` is our unreaped child process.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid || (r < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn mode_arg_for(cfg: &FsConfig) -> &'static str {
    match (cfg.writable, cfg.project, cfg.quarantine) {
        (true, true, true) => "--sandbox-project-quarantine-rw",
        (true, false, true) => "--sandbox-quarantine-rw",
        (true, true, false) => "--sandbox-project-rw",
        (true, false, false) => "--sandbox-rw",
        (false, true, _) => "--sandbox-project",
        (false, false, _) => "--sandbox",
    }
}

pub(super) fn resolve_spawn_spec(
    cfg: &FsConfig,
    canonical_share: Option<&Path>,
    cache_ms: u32,
) -> io::Result<Option<FsdSpawnSpec>> {
    if cfg.share_path.as_os_str().is_empty() {
        return Ok(None);
    }

    let Some(share_path) = canonical_share else {
        if cfg.fsd_bin.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "kosm-fs share_path {} must be an existing absolute non-symlink directory",
                    cfg.share_path.display()
                ),
            ));
        }
        return Ok(None);
    };

    if let Some(ref explicit_bin) = cfg.fsd_bin {
        return Ok(Some(FsdSpawnSpec {
            fsd_bin: explicit_bin.clone(),
            share_path: share_path.to_path_buf(),
            mode_arg: mode_arg_for(cfg),
            cache_ms,
        }));
    }

    // Auto-discover sibling `guesthouse-fsd` next to the current executable (matching
    // guesthouse-fs.c); if absent (e.g. unit tests without helper binary), run in dry mode.
    let sibling =
        std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("guesthouse-fsd")));
    if let Some(bin) = sibling
        && bin.is_file()
    {
        return Ok(Some(FsdSpawnSpec {
            fsd_bin: bin,
            share_path: share_path.to_path_buf(),
            mode_arg: mode_arg_for(cfg),
            cache_ms,
        }));
    }

    Ok(None)
}
