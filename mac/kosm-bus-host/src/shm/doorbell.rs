// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What wakes the other side of a shared region: named FIFOs, pipes and, on Linux, event counters.

use super::*;

/// Non-blocking `0600` FIFO opened `O_RDWR | O_NONBLOCK | O_CLOEXEC` so the poller never
/// spins on `EV_EOF` when peer writers disconnect and writes never fail with `ENXIO`.
pub struct WakeFifo {
    fd: OwnedFd,
    path: PathBuf,
}

impl WakeFifo {
    pub fn create(path: PathBuf) -> io::Result<Self> {
        let _ = std::fs::remove_file(&path);
        let c_p = c_path(&path)?;
        // SAFETY: `c_p` is NUL-terminated.
        if unsafe { libc::mkfifo(c_p.as_ptr(), 0o600) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `c_p` is the FIFO just created; O_RDWR avoids ENXIO and EOF storms.
        let raw_fd = unsafe {
            libc::open(c_p.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        };
        if raw_fd < 0 {
            let err = io::Error::last_os_error();
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        // SAFETY: `raw_fd` was just returned by `open`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        // Verify opened FD is a FIFO owned by `geteuid()` with no group/other access.
        // SAFETY: zero-initialized `stat` filled by `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
            let err = io::Error::last_os_error();
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        // SAFETY: `geteuid` is always safe to call.
        let my_uid = unsafe { libc::geteuid() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFIFO || st.st_uid != my_uid || (st.st_mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("wake FIFO {} failed ownership/type check", path.display()),
            ));
        }
        let _ = set_nosigpipe(fd.as_raw_fd());
        Ok(Self { fd, path })
    }

    #[inline]
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Drains all currently queued bytes from the FIFO, returning how many were read.
    pub fn drain(&self) -> usize {
        let mut sink = [0u8; 64];
        let mut total = 0usize;
        loop {
            // SAFETY: `sink` is writable for `sink.len()` bytes; fd is non-blocking.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) };
            if n > 0 {
                total = total.saturating_add(n as usize);
                continue;
            }
            if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return total;
        }
    }

    /// Reads up to `buf.len()` bytes in one non-blocking call (retrying `EINTR`).
    /// Returns `0` when no bytes are currently available (`EAGAIN`).
    pub fn read_some(&self, buf: &mut [u8]) -> usize {
        loop {
            // SAFETY: `buf` is writable for `buf.len()` bytes; fd is non-blocking.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                return n as usize;
            }
            if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return 0;
        }
    }

    #[inline]
    pub fn write_byte(&self, byte: u8) {
        write_wake_byte(self.fd.as_raw_fd(), byte);
    }
}

impl Drop for WakeFifo {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Non-blocking `CLOEXEC` pipe pair used for doorbell kicks, VDEC IRQs, and thread shutdown.
///
/// Coalesces concurrent/burst [`PipePair::kick`] calls with a Dekker-ordered `pending` flag
/// cleared by [`PipePair::drain`] after emptying the pipe and before the consumer re-checks
/// shared ring state, eliminating redundant `libc::write` syscalls with zero lost wakeups.
pub struct PipePair {
    read_end: OwnedFd,
    write_end: OwnedFd,
    pending: AtomicBool,
}

impl PipePair {
    pub fn new() -> io::Result<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` points to 2 `c_int` slots.
        #[cfg(target_os = "macos")]
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        #[cfg(target_os = "linux")]
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors were returned by `pipe`.
        let read_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is the write end returned by `pipe`.
        let write_end = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        #[cfg(target_os = "macos")]
        {
            set_cloexec(read_end.as_raw_fd())?;
            set_cloexec(write_end.as_raw_fd())?;
            set_nonblock(read_end.as_raw_fd())?;
            set_nonblock(write_end.as_raw_fd())?;
            set_nosigpipe(write_end.as_raw_fd())?;
        }
        Ok(Self { read_end, write_end, pending: AtomicBool::new(false) })
    }

    #[inline]
    pub fn read_fd(&self) -> RawFd {
        self.read_end.as_raw_fd()
    }

    #[inline]
    #[cfg(any(test, target_os = "macos"))]
    pub fn write_fd(&self) -> RawFd {
        self.write_end.as_raw_fd()
    }

    /// Consumes this `PipePair` and returns its `(read_end, write_end)` owned descriptors.
    #[inline]
    pub fn into_fds(self) -> (OwnedFd, OwnedFd) {
        (self.read_end, self.write_end)
    }

    #[inline]
    pub fn kick(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) {
            write_wake_byte(self.write_end.as_raw_fd(), 1);
        }
    }

    /// Drains all queued wake bytes from the read end and clears the coalescing flag before
    /// the caller re-checks ring state. Returns `true` if any wake was observed.
    pub fn drain(&self) -> bool {
        let got = drain_pipe_fd(self.read_end.as_raw_fd()).0;
        let was_pending = self.pending.swap(false, Ordering::SeqCst);
        got || was_pending
    }
}

/// Queue wakeups carry no payload. Linux exposes the same eventfd to KVM and
/// the consumer, while Darwin retains the coalescing pipe protocol.
#[cfg(target_os = "macos")]
pub(crate) type Doorbell = PipePair;

#[cfg(target_os = "linux")]
pub(crate) struct Doorbell(pub(crate) OwnedFd);

#[cfg(target_os = "linux")]
impl Doorbell {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: eventfd returns a new descriptor or -1.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is the new eventfd.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    pub(crate) fn read_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
    pub(crate) fn write_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
    pub(crate) fn kick(&self) {
        kick_doorbell_fd(self.write_fd());
    }
    pub(crate) fn drain(&self) -> bool {
        drain_doorbell_fd(self.read_fd()).0
    }
}

/// Descriptors for the helper's SCM_RIGHTS message and the VMM respectively.
pub(crate) fn doorbell_fds() -> io::Result<(OwnedFd, OwnedFd)> {
    let db = Doorbell::new()?;
    #[cfg(target_os = "macos")]
    {
        Ok(db.into_fds())
    }
    #[cfg(target_os = "linux")]
    {
        Ok((db.0.try_clone()?, db.0))
    }
}

pub(crate) fn kick_doorbell_fd(fd: RawFd) {
    #[cfg(target_os = "macos")]
    write_wake_byte(fd, 1);
    #[cfg(target_os = "linux")]
    loop {
        // SAFETY: the kernel copies one native-endian u64. EAGAIN means a wake is already pending.
        let one = 1u64;
        if unsafe { libc::write(fd, (&raw const one).cast(), size_of::<u64>()) } >= 0
            || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
        {
            return;
        }
    }
}

pub(crate) fn drain_doorbell_fd(fd: RawFd) -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        drain_pipe_fd(fd)
    }
    #[cfg(target_os = "linux")]
    {
        let mut count = 0u64;
        let mut any = false;
        loop {
            // SAFETY: count can receive one eventfd counter. Read until EAGAIN.
            let n = unsafe { libc::read(fd, (&raw mut count).cast(), size_of::<u64>()) };
            if n > 0 {
                any = true;
            } else if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return (any, n == 0);
            }
        }
    }
}
