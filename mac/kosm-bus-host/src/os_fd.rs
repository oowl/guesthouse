// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! File descriptor checks shared by the FS, network and audio helper protocols.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

#[cfg(target_os = "macos")]
mod darwin {
    use super::*;
    use crate::shm::set_nosigpipe;
    use std::ffi::{c_int, c_void};

    const PROC_PIDLISTFDS: c_int = 1;
    const PROX_FDTYPE_PSHM: u32 = 3;
    const PROX_FDTYPE_PIPE: u32 = 6;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcFdInfo {
        proc_fd: i32,
        proc_fdtype: u32,
    }

    unsafe extern "C" {
        fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, buffersize: c_int)
        -> c_int;
    }

    pub(crate) fn set_sock_nosigpipe(fd: RawFd) -> io::Result<()> {
        let one: c_int = 1;
        // SAFETY: `fd` is a valid socket descriptor and `&one` points to a `c_int`.
        if unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const one).cast(),
                size_of::<c_int>() as libc::socklen_t,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        set_nosigpipe(fd)
    }

    pub(crate) fn validate_pshm_fd(fd: RawFd, expected_size: u64) -> io::Result<()> {
        // SAFETY: zeroed `stat` populated by `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if st.st_size < 0 || st.st_size as u64 != expected_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("received SHM FD size {} != expected {expected_size}", st.st_size),
            ));
        }

        let infos = fd_table(32)?;
        let fd_type = infos.iter().find(|info| info.proc_fd == fd).map(|info| info.proc_fdtype);
        if fd_type != Some(PROX_FDTYPE_PSHM) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("received FD type {fd_type:?} is not PROX_FDTYPE_PSHM"),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_net_fds(fds: &[OwnedFd], expected_shm_size: u64) -> io::Result<()> {
        let shm_fd = fds[0].as_raw_fd();
        // SAFETY: zeroed `stat` populated by `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(shm_fd, &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if st.st_size < 0 || st.st_size as u64 != expected_shm_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("received net SHM FD size {} != expected {expected_shm_size}", st.st_size),
            ));
        }

        let valid_infos = fd_table(32)?;
        let lookup_type = |fd: RawFd| -> Option<u32> {
            valid_infos.iter().find(|info| info.proc_fd == fd).map(|info| info.proc_fdtype)
        };

        let shm_ty = lookup_type(shm_fd);
        if shm_ty != Some(PROX_FDTYPE_PSHM) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("received net SHM FD type {shm_ty:?} is not PROX_FDTYPE_PSHM"),
            ));
        }

        for (idx, pipe_fd) in fds[1..].iter().enumerate() {
            let ty = lookup_type(pipe_fd.as_raw_fd());
            if ty != Some(PROX_FDTYPE_PIPE) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("received HELLO pipe FD #{} type {ty:?} is not PROX_FDTYPE_PIPE", idx + 1),
                ));
            }
        }
        Ok(())
    }

    fn fd_table(spare: usize) -> io::Result<Vec<ProcFdInfo>> {
        let pid = std::process::id() as c_int;
        // SAFETY: querying required buffer size for this process's FD table.
        let needed = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return Err(io::Error::last_os_error());
        }
        let count = (needed as usize / size_of::<ProcFdInfo>()) + spare;
        let mut infos = vec![ProcFdInfo::default(); count];
        // SAFETY: `infos` has space for `count` `ProcFdInfo` entries.
        let bytes = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                infos.as_mut_ptr().cast(),
                (infos.len() * size_of::<ProcFdInfo>()) as c_int,
            )
        };
        if bytes <= 0 {
            return Err(io::Error::last_os_error());
        }
        infos.truncate(bytes as usize / size_of::<ProcFdInfo>());
        Ok(infos)
    }

    #[cfg(test)]
    pub(crate) fn open_fd_count() -> usize {
        fd_table(64).expect("proc_pidinfo(PROC_PIDLISTFDS)").len()
    }
}
#[cfg(target_os = "macos")]
pub(crate) use darwin::*;

#[cfg(target_os = "linux")]
pub(crate) use crate::shm::set_nosigpipe as set_sock_nosigpipe;

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn open_fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

#[cfg(target_os = "linux")]
pub(crate) fn validate_pshm_fd(fd: RawFd, expected_size: u64) -> io::Result<()> {
    // Check the irreversible seals (including F_SEAL_SEAL so the peer cannot add
    // F_SEAL_WRITE after validation) *before* sampling the size, so the peer
    // cannot race fstat and mmap by truncating the slab.
    let required = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: F_GET_SEALS takes no third argument.
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals < 0 || seals & required != required {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "SHM descriptor lacks required seals"));
    }
    // SAFETY: stat is output storage for fstat.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG || u64::try_from(st.st_size) != Ok(expected_size) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid SHM type or size"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn validate_net_fds(fds: &[OwnedFd], expected_size: u64) -> io::Result<()> {
    validate_pshm_fd(fds[0].as_raw_fd(), expected_size)?;
    validate_pipe_fd(fds[1].as_raw_fd(), true)?;
    for db in &fds[2..] {
        validate_doorbell_fd(db.as_raw_fd())?;
    }
    Ok(())
}

pub(crate) fn validate_doorbell_fd(fd: RawFd) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        validate_pipe_fd(fd, false)
    }
    #[cfg(target_os = "linux")]
    {
        // Validate eventfd purely via descriptor syscalls (no `/proc/self/fd` lookup) so this
        // check works inside zero-grant Landlock + strict `kosm_net_helper`/`kosm_audio_helper`
        // seccomp filters where path-taking syscalls are denied.
        // SAFETY: zeroed `stat` is valid output storage for `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // Reject regular files, memfds, pipes, sockets, devices, directories, and symlinks;
        // Linux anon_inode descriptors carry `S_IFMT == 0`.
        if (st.st_mode & libc::S_IFMT) != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected eventfd doorbell"));
        }
        // SAFETY: `F_GETFL` takes no extra arguments.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if (flags & libc::O_ACCMODE) != libc::O_RDWR {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected eventfd doorbell"));
        }

        // Ensure non-blocking mode during the zero-increment probe so a saturated eventfd
        // (`u64::MAX - 1`) returns `EAGAIN` instead of blocking.
        let need_restore = (flags & libc::O_NONBLOCK) == 0;
        if need_restore {
            // SAFETY: setting `O_NONBLOCK` on an open descriptor.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }

        let probe_result = (|| -> io::Result<()> {
            // 1. Sub-u64 writes must fail with `EINVAL` on an eventfd.
            let short = [0u8; 7];
            loop {
                // SAFETY: `short` is a valid 7-byte buffer.
                let rc = unsafe { libc::write(fd, short.as_ptr().cast(), short.len()) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.raw_os_error() == Some(libc::EINVAL) {
                        break;
                    }
                }
                return Err(io::Error::new(io::ErrorKind::InvalidData, "expected eventfd doorbell"));
            }

            // 2. Writing `u64::MAX` must fail with `EINVAL` (eventfd-specific sentinel).
            let max_val = u64::MAX;
            loop {
                // SAFETY: `max_val` is a valid 8-byte buffer.
                let rc = unsafe { libc::write(fd, (&raw const max_val).cast(), size_of::<u64>()) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.raw_os_error() == Some(libc::EINVAL) {
                        break;
                    }
                }
                return Err(io::Error::new(io::ErrorKind::InvalidData, "expected eventfd doorbell"));
            }

            // 3. Writing `0u64` leaves the counter untouched and succeeds with `8` (or `EAGAIN`
            //    if already saturated); every non-eventfd anon_inode (epoll, timerfd, signalfd,
            //    inotify, pidfd, io_uring) lacks `.write` and fails with `EINVAL`.
            let zero = 0u64;
            loop {
                // SAFETY: `zero` is a valid 8-byte buffer.
                let rc = unsafe { libc::write(fd, (&raw const zero).cast(), size_of::<u64>()) };
                if rc == size_of::<u64>() as isize {
                    return Ok(());
                }
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.raw_os_error() == Some(libc::EAGAIN) {
                        return Ok(());
                    }
                }
                return Err(io::Error::new(io::ErrorKind::InvalidData, "expected eventfd doorbell"));
            }
        })();

        if need_restore {
            // SAFETY: restoring original descriptor status flags.
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
        }
        probe_result
    }
}

pub(crate) fn validate_pipe_fd(fd: RawFd, want_write: bool) -> io::Result<()> {
    // SAFETY: zeroed `stat` populated by `fstat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFIFO {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "received FD is not a pipe"));
    }
    // SAFETY: `fd` is a valid open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let acc = flags & libc::O_ACCMODE;
    if want_write {
        if acc == libc::O_RDONLY {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "irq pipe FD is not writable"));
        }
    } else if acc == libc::O_WRONLY {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "doorbell pipe FD is not readable"));
    }
    Ok(())
}

// Darwin uses socklen_t, glibc uses size_t for ancillary buffer lengths.
pub(crate) fn control_len(len: impl TryInto<usize>) -> usize {
    len.try_into().unwrap_or(usize::MAX)
}
