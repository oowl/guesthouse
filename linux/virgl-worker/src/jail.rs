// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! All path selection and socket creation happen before the first guest byte.

use crate::{Config, Mode};
use guesthouse_jail::{Grant, Plan, filters, landlock, only_thread, seccomp};
use seccomp::Threads;
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::SocketAddr;
use std::path::{Path, PathBuf};

pub(crate) fn prepare(detached: bool) -> io::Result<()> {
    if !detached {
        // SAFETY: integer-only process operations. Detect reparenting across prctl.
        unsafe {
            let parent = libc::getppid();
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            if parent == 1 || parent != libc::getppid() {
                return Err(io::Error::other("worker parent exited during setup"));
            }
        }
    }
    single_thread()
}

fn single_thread() -> io::Result<()> {
    if !only_thread()? {
        return Err(io::Error::other("worker must enter jail while single-threaded"));
    }
    Ok(())
}

pub(crate) fn verify_peer(fd: BorrowedFd<'_>) -> io::Result<()> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: writable ucred, length initialized to its capacity, live Unix socket.
    if unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: geteuid has no preconditions.
    if len as usize != size_of::<libc::ucred>() || cred.uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "worker peer UID mismatch"));
    }
    Ok(())
}

fn directory(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)
}

/// FrameListener normally removes its destination. Give it a fresh private
/// directory, set the mode there, then publish without replacing any name.
pub(crate) fn bind<T>(path: &Path, listen: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    SocketAddr::from_pathname(path)?;
    let name = CString::new(path.file_name().ok_or(ErrorKind::InvalidInput)?.as_encoded_bytes())?;
    let parent = directory(path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
    let mut nonce = [0; 8];
    // SAFETY: eight writable bytes, getrandom reads no caller data.
    if unsafe { libc::getrandom(nonce.as_mut_ptr().cast(), nonce.len(), 0) } != nonce.len() as isize {
        return Err(io::Error::last_os_error());
    }
    let stage = PathBuf::from(format!(
        "/proc/self/fd/{}/.virgl-{:016x}",
        parent.as_raw_fd(),
        u64::from_ne_bytes(nonce)
    ));
    DirBuilder::new().mode(0o700).create(&stage)?;
    let result = (|| {
        let dir = directory(&stage)?;
        let meta = dir.metadata()?;
        // SAFETY: geteuid has no preconditions. Reject a substituted or over-permissive directory.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let socket_result = (|| {
            let socket = listen(&PathBuf::from(format!("/proc/self/fd/{}/socket", dir.as_raw_fd())))?;
            // SAFETY: live directory descriptors and NUL-terminated single components.
            // Neither the permission change nor the atomic rename follows a symlink.
            unsafe {
                if libc::fchmodat(dir.as_raw_fd(), c"socket".as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW) != 0
                    || libc::renameat2(
                        dir.as_raw_fd(),
                        c"socket".as_ptr(),
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(socket)
        })();
        if socket_result.is_err() {
            // SAFETY: clean up only inside the verified private directory we opened.
            unsafe {
                libc::unlinkat(dir.as_raw_fd(), c"socket".as_ptr(), 0);
            }
        }
        socket_result
    })();
    let _ = fs::remove_dir(stage);
    result
}

fn gpu_plan(cfg: &Config, node: &Path) -> io::Result<Plan> {
    let invalid = || io::Error::new(ErrorKind::InvalidInput, "expected an AMD/Intel /dev/dri/renderD* node");
    let index = node
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.strip_prefix("renderD"))
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (128..192).contains(n))
        .ok_or_else(invalid)?;
    if node.parent() != Some(Path::new("/dev/dri")) {
        return Err(invalid());
    }
    let meta = fs::symlink_metadata(node)
        .map_err(|e| io::Error::new(e.kind(), format!("render node {}: {e}", node.display())))?;
    if !meta.file_type().is_char_device()
        || libc::major(meta.rdev()) != 226
        || libc::minor(meta.rdev()) != index
    {
        return Err(invalid());
    }
    let pci = PathBuf::from(format!("/sys/class/drm/renderD{index}/device"));
    let driver = match fs::read_to_string(pci.join("vendor"))?.trim() {
        "0x1002" => "radeon_icd",
        "0x8086" => "intel_icd",
        _ => return Err(invalid()),
    };
    let mut plan = Plan::default();
    for dir in ["/usr", "/lib", "/lib64", "/etc/vulkan", "/run/opengl-driver", "/etc/ld.so.cache"] {
        plan.grant(Grant::Read, dir);
    }
    plan.grant(Grant::Read, pci).grant(Grant::List, "/dev/dri").grant(Grant::Device, node);

    // Keep driver discovery consistent with app-core's amd.rs even when run directly.
    let vk = ["/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d", "/run/opengl-driver/share/vulkan/icd.d"]
        .into_iter()
        .flat_map(|root| {
            [format!("{root}/{driver}.{}.json", std::env::consts::ARCH), format!("{root}/{driver}.json")]
        })
        .find(|file| Path::new(file).exists())
        .unwrap_or_else(|| format!("/usr/share/vulkan/icd.d/{driver}.none.json"));
    let egl = [
        "/usr/share/glvnd/egl_vendor.d/50_mesa.json",
        "/run/opengl-driver/share/glvnd/egl_vendor.d/50_mesa.json",
    ]
    .into_iter()
    .find(|file| Path::new(file).exists())
    .unwrap_or("/usr/share/glvnd/egl_vendor.d/50_mesa.json");
    // SAFETY: called only by single-threaded worker startup, before renderer initialization.
    unsafe {
        std::env::set_var("VK_DRIVER_FILES", vk);
        std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", egl);
    }
    if let Some(cache) = &cfg.cache {
        DirBuilder::new().mode(0o700).recursive(true).create(cache)?;
        let meta = directory(cache)?.metadata()?;
        let cache = fs::canonicalize(cache)?;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o077 != 0
            || cache.parent().is_none()
            || ["/dev", "/sys", "/proc", "/usr", "/etc"].iter().any(|dir| cache.starts_with(dir))
        {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "unsafe shader cache directory"));
        }
        plan.grant(Grant::Own, &cache);
        // SAFETY: same single-threaded setup as above.
        unsafe {
            std::env::set_var("XDG_CACHE_HOME", cache);
        }
    }
    if cfg.mode == Mode::Venus {
        let server = std::env::var_os("RENDER_SERVER_EXEC_PATH")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .map(|exe| exe.with_file_name("virgl_render_server"))
                    .filter(|p| p.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("/usr/libexec/virgl_render_server"));
        if server.file_name().is_none_or(|name| name != "virgl_render_server") || !server.is_file() {
            return Err(io::Error::other("Venus requires virgl_render_server"));
        }
        // Only the helper and its ELF interpreter need executable file access.
        plan.grant(Grant::Run, &server).grant(Grant::Run, "/lib64/ld-linux-x86-64.so.2");
        // SAFETY: same single-threaded setup as above.
        unsafe {
            std::env::set_var("RENDER_SERVER_EXEC_PATH", server);
        }
    }
    Ok(plan)
}

pub(crate) fn enter(cfg: &Config, node: Option<&Path>) -> io::Result<()> {
    single_thread()?;
    guesthouse_jail::disable_dumpable()?;
    let plan = match node {
        Some(node) => gpu_plan(cfg, node)?,
        None => Plan::default(),
    };
    let allow_exec = node.is_some() && cfg.mode == Mode::Venus;
    if allow_exec && landlock::abi() < 6 {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            format!(
                "Venus mode requires kernel Landlock ABI >= 6 (LANDLOCK_SCOPE_SIGNAL), got ABI {}",
                landlock::abi()
            ),
        ));
    }
    // GPU driver path syscalls must always be confined by Landlock. A kernel
    // without Landlock may only run the descriptor-only software backend.
    match landlock::apply(&plan) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::Unsupported && !cfg.require_sandbox && node.is_none() => {
            eprintln!("guesthouse-virgl-worker: {e}, using descriptor-only seccomp");
        }
        Err(e) => return Err(e),
    }
    let filter =
        if node.is_some() { filters::virgl_worker(allow_exec) } else { filters::virgl_worker_software() };
    seccomp::install(&filter, Threads::All)
}
