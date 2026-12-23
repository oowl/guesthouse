// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux OS-primitive implementations (`epoll`, `SO_PEERCRED`, sealed `memfd` + `MADV_HUGEPAGE`,
//! `fdatasync`/`fsync`, `fallocate(PUNCH_HOLE)`, `FICLONE`, `CLOCK_MONOTONIC`).

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use super::PollEvent;

const STACK_POLL_EVENTS: usize = 64;

pub(super) struct PollerInner {
    fd: OwnedFd,
}

impl PollerInner {
    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` takes no pointers and returns a new fd or -1.
        let raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly created valid epoll descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self { fd })
    }

    #[inline]
    pub(super) fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn epoll_ctl(
        &self,
        op: libc::c_int,
        fd: RawFd,
        token: u64,
        readable: bool,
        writable: bool,
    ) -> io::Result<()> {
        let mut ev = libc::epoll_event { events: epoll_events(readable, writable), u64: token };
        // SAFETY: `self.fd` is a valid epoll descriptor; `ev` is an initialized `epoll_event`.
        if unsafe { libc::epoll_ctl(self.raw_fd(), op, fd, &mut ev) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn register(&self, fd: RawFd, token: u64, readable: bool, writable: bool) -> io::Result<()> {
        self.epoll_ctl(libc::EPOLL_CTL_ADD, fd, token, readable, writable)
    }

    pub(super) fn modify(&self, fd: RawFd, token: u64, readable: bool, writable: bool) -> io::Result<()> {
        self.epoll_ctl(libc::EPOLL_CTL_MOD, fd, token, readable, writable)
    }

    pub(super) fn deregister(&self, fd: RawFd) -> io::Result<()> {
        // SAFETY: `self.fd` is a valid epoll descriptor; Linux >= 2.6.9 ignores the event pointer
        // for `EPOLL_CTL_DEL`.
        if unsafe { libc::epoll_ctl(self.raw_fd(), libc::EPOLL_CTL_DEL, fd, core::ptr::null_mut()) } != 0 {
            let err = io::Error::last_os_error();
            if !matches!(err.raw_os_error(), Some(libc::ENOENT | libc::EBADF)) {
                return Err(err);
            }
        }
        Ok(())
    }

    pub(super) fn wait(&self, out: &mut [PollEvent], timeout: Option<Duration>) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let timeout_ms = timeout_to_ms(timeout);
        let mut stack = [libc::epoll_event { events: 0, u64: 0 }; STACK_POLL_EVENTS];
        let mut heap;
        let ev_buf: &mut [libc::epoll_event] = if out.len() <= stack.len() {
            &mut stack[..out.len()]
        } else {
            let cap = out.len().min(libc::c_int::MAX as usize);
            heap = vec![libc::epoll_event { events: 0, u64: 0 }; cap];
            &mut heap[..]
        };

        // SAFETY: `self.fd` is a valid epoll descriptor; `ev_buf` is valid writable memory for
        // `ev_buf.len()` `epoll_event` entries.
        let n = unsafe {
            libc::epoll_wait(self.raw_fd(), ev_buf.as_mut_ptr(), ev_buf.len() as libc::c_int, timeout_ms)
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = n as usize;
        for (dst, ev) in out[..count].iter_mut().zip(&ev_buf[..count]) {
            // Copy fields by value because `libc::epoll_event` is packed on x86_64.
            let mask = ev.events;
            let token = ev.u64;
            *dst = PollEvent {
                token,
                readable: (mask & (libc::EPOLLIN | libc::EPOLLRDHUP) as u32) != 0,
                writable: (mask & libc::EPOLLOUT as u32) != 0,
                error_or_hup: (mask & (libc::EPOLLERR | libc::EPOLLHUP) as u32) != 0,
            };
        }
        Ok(count)
    }
}

#[inline]
fn epoll_events(readable: bool, writable: bool) -> u32 {
    let mut events = 0u32;
    if readable {
        events |= libc::EPOLLIN as u32;
    }
    if writable {
        events |= libc::EPOLLOUT as u32;
    }
    events
}

#[inline]
fn timeout_to_ms(timeout: Option<Duration>) -> libc::c_int {
    match timeout {
        None => -1,
        Some(d) if d.is_zero() => 0,
        Some(d) => {
            let ms = d.as_millis();
            if ms == 0 { 1 } else { ms.min(libc::c_int::MAX as u128) as libc::c_int }
        }
    }
}

pub(super) fn disable_sigpipe(_fd: RawFd) {}

pub(super) fn set_pipe_nosigpipe(_fd: RawFd) {}

pub(super) fn peer_euid(fd: RawFd) -> io::Result<libc::uid_t> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `fd` is a connected AF_UNIX stream socket; `cred` and `len` are valid writable
    // locals matching `SO_PEERCRED`'s `struct ucred` contract.
    let rc = unsafe {
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len)
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) < std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("SO_PEERCRED returned truncated ucred ({len} bytes)"),
        ));
    }
    if cred.uid == libc::uid_t::MAX && cred.pid == 0 {
        return Err(io::Error::from_raw_os_error(libc::ENOTCONN));
    }
    Ok(cred.uid)
}

pub(super) fn get_random_bytes(buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let rem = &mut buf[done..];
        // SAFETY: `rem` is a valid writable byte slice; `getrandom` writes at most `rem.len()` bytes.
        let n = unsafe { libc::getrandom(rem.as_mut_ptr().cast(), rem.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "getrandom returned 0 bytes"));
        }
        done += n as usize;
    }
    Ok(())
}

pub(super) fn create_guest_ram_fd(size: usize) -> io::Result<OwnedFd> {
    let len_off = libc::off_t::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "RAM size overflows off_t"))?;
    // SAFETY: `c"guesthouse-ram"` is a valid static NUL-terminated C string.
    let raw_fd = unsafe {
        libc::memfd_create(c"guesthouse-ram".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a valid newly created memfd descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    loop {
        // SAFETY: `raw_fd` is open and writable, owned by `fd`.
        if unsafe { libc::ftruncate(raw_fd, len_off) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: `raw_fd` was created with `MFD_ALLOW_SEALING` and is owned by `fd`.
    if unsafe { libc::fcntl(raw_fd, libc::F_ADD_SEALS, seals) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

pub(super) unsafe fn advise_guest_ram(ptr: *mut u8, len: usize) {
    if len >= super::SUPERPAGE_ALIGN && (ptr as usize).is_multiple_of(super::SUPERPAGE_ALIGN) {
        // SAFETY: caller guarantees `[ptr, ptr + len)` is a valid mmap region owned by the caller.
        let _ = unsafe { libc::madvise(ptr.cast(), len, libc::MADV_HUGEPAGE) };
    }
}

pub(super) unsafe fn discard_guest_ram(ptr: *mut u8, len: usize, fd: RawFd, file_offset: u64) {
    if len == 0 {
        return;
    }
    if let (Ok(off), Ok(len_off)) = (libc::off_t::try_from(file_offset), libc::off_t::try_from(len)) {
        let punched = loop {
            // SAFETY: caller guarantees `fd` backs `[ptr, ptr + len)` at `file_offset` on a
            // page-aligned boundary; `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE` frees backing
            // pages in the memfd/file without changing its size.
            let r = unsafe {
                libc::fallocate(fd, libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, off, len_off)
            };
            if r == 0 {
                break true;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break false;
            }
        };
        if punched {
            return;
        }
    }
    // SAFETY: caller guarantees `[ptr, ptr + len)` is a valid page-aligned mapping.
    let _ = unsafe { libc::madvise(ptr.cast(), len, libc::MADV_DONTNEED) };
}

/// First range at or after `pos` that may hold anything but zeros, cut to `len`. `None` when only
/// holes are left. Without an answer from the kernel everything counts as data.
pub(crate) fn next_data_range(fd: RawFd, pos: usize, len: usize) -> Option<(usize, usize)> {
    if pos >= len {
        return None;
    }
    let seek = |from: usize, whence| {
        // SAFETY: `lseek` takes no pointers, and nothing uses the file offset of guest RAM.
        let found = unsafe { libc::lseek(fd, libc::off_t::try_from(from).unwrap_or(-1), whence) };
        usize::try_from(found).map_err(|_| io::Error::last_os_error())
    };
    let start = match seek(pos, libc::SEEK_DATA) {
        Ok(start) => start,
        Err(err) if err.raw_os_error() == Some(libc::ENXIO) => return None,
        Err(_) => return Some((pos, len)),
    };
    if start >= len {
        return None;
    }
    let end = seek(start, libc::SEEK_HOLE).map_or(len, |end| end.min(len));
    // Never report an empty range: the caller goes on from its end.
    Some((start, if end > start { end } else { len }))
}

pub(super) unsafe fn advise_anon_reclaim(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    // SAFETY: caller guarantees `[ptr, ptr + len)` is page-aligned within a valid private
    // anonymous mapping.
    let _ = unsafe { libc::madvise(ptr.cast(), len, libc::MADV_DONTNEED) };
}

pub(super) unsafe fn advise_anon_reuse(_ptr: *mut u8, _len: usize) {}

pub(super) fn configure_disk_nocache(fd: RawFd, nocache: bool) {
    if nocache {
        // SAFETY: `fd` is an open file descriptor; `POSIX_FADV_DONTNEED` with offset=0, len=0
        // is a best-effort advisory hint covering the whole file.
        let _ = unsafe { libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED) };
    }
}

pub(super) fn sync_file_barrier(file: &File) -> io::Result<()> {
    file.sync_data()
}

pub(super) fn sync_file_full(file: &File) -> io::Result<()> {
    file.sync_all()
}

pub(super) fn punch_hole_file(fd: RawFd, offset: u64, len: u64) -> io::Result<bool> {
    if len == 0 {
        return Ok(false);
    }
    let off = libc::off_t::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hole offset overflows off_t"))?;
    let len_off = libc::off_t::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hole length overflows off_t"))?;
    loop {
        // SAFETY: `fd` is an open writable file descriptor; `fallocate` with
        // `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE` takes no pointer arguments.
        let r = unsafe {
            libc::fallocate(fd, libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, off, len_off)
        };
        if r == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL)) {
            return Ok(false);
        }
        return Err(err);
    }
}

pub(super) fn reflink_file(src_fd: RawFd, dst_fd: RawFd) -> io::Result<bool> {
    if src_fd < 0 {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    // Linux `_IOW(0x94, 9, int)` (`linux/fs.h` `FICLONE`).
    const FICLONE: libc::c_ulong = 0x4004_9409;
    loop {
        // SAFETY: `FICLONE` passes `src_fd` directly as an `unsigned long` value (not a pointer).
        #[allow(clippy::unnecessary_cast)]
        let r = unsafe { libc::ioctl(dst_fd, FICLONE as _, src_fd as libc::c_ulong) };
        if r == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if matches!(
            err.raw_os_error(),
            Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::EPERM | libc::EACCES | libc::ENOTTY)
        ) {
            return Ok(false);
        }
        return Err(err);
    }
}

pub(super) fn host_counter_ticks() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid writable POSIX `timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as u64)
}

pub(super) fn counter_ticks_to_ns(ticks: u64) -> u64 {
    ticks
}

pub(super) fn apply_vcpu_thread_qos() -> bool {
    true
}
