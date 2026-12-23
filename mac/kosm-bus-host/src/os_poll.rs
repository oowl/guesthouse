// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Level-triggered readiness with independent read and write tags for each descriptor.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

#[derive(Clone, Copy, Default)]
pub(crate) struct Event {
    pub(crate) ident: usize,
    pub(crate) tag: usize,
    pub(crate) writable: bool,
    pub(crate) eof: bool,
}

pub(crate) struct Poller {
    fd: OwnedFd,
    #[cfg(target_os = "linux")]
    interests: std::cell::RefCell<std::collections::HashMap<RawFd, Interests>>,
}

#[cfg(target_os = "macos")]
impl Poller {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` was returned by `kqueue`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        crate::shm::set_cloexec(fd.as_raw_fd())?;
        Ok(Self { fd })
    }

    fn apply(&self, fd: RawFd, filter: i16, flags: u16, tag: usize) -> io::Result<()> {
        let kev = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter,
            flags,
            fflags: 0,
            data: 0,
            udata: tag as *mut libc::c_void,
        };
        // SAFETY: `kev` points to 1 valid kevent; null eventlist/timeout applies synchronously.
        let rc =
            unsafe { libc::kevent(self.fd.as_raw_fd(), &kev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn add_signal(&self, signal: libc::c_int, tag: usize) -> io::Result<()> {
        self.apply(signal, libc::EVFILT_SIGNAL, libc::EV_ADD | libc::EV_ENABLE, tag)
    }

    pub(crate) fn add_read(&self, fd: RawFd, tag: usize) -> io::Result<()> {
        self.apply(fd, libc::EVFILT_READ, libc::EV_ADD | libc::EV_ENABLE, tag)
    }

    pub(crate) fn disable_read(&self, fd: RawFd, tag: usize) {
        let _ = self.apply(fd, libc::EVFILT_READ, libc::EV_DISABLE, tag);
    }

    pub(crate) fn delete_read(&self, fd: RawFd) {
        let _ = self.apply(fd, libc::EVFILT_READ, libc::EV_DELETE, 0);
    }

    pub(crate) fn add_write(&self, fd: RawFd, tag: usize) -> io::Result<()> {
        self.apply(fd, libc::EVFILT_WRITE, libc::EV_ADD | libc::EV_ENABLE, tag)
    }

    pub(crate) fn delete_write(&self, fd: RawFd) {
        let _ = self.apply(fd, libc::EVFILT_WRITE, libc::EV_DELETE, 0);
    }

    /// Waits for events up to `timeout` (`None` = sleep indefinitely with 0 idle wakeups).
    pub(crate) fn wait<const N: usize>(
        &self,
        out: &mut [Event; N],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        self.wait_kevent(out, || timeout)
    }

    /// Keep the FS restart and supervisor deadlines fixed across signal interruptions.
    pub(crate) fn wait_deadline<const N: usize>(
        &self,
        out: &mut [Event; N],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        let deadline = timeout.map(|d| std::time::Instant::now() + d);
        self.wait_kevent(out, || deadline.map(|end| end.saturating_duration_since(std::time::Instant::now())))
    }

    fn wait_kevent<const N: usize>(
        &self,
        out: &mut [Event; N],
        timeout: impl Fn() -> Option<Duration>,
    ) -> io::Result<usize> {
        // SAFETY: zeroed kevents are valid output storage.
        let mut events = [unsafe { std::mem::zeroed::<libc::kevent>() }; N];
        loop {
            let ts = timeout().map(|d| libc::timespec {
                tv_sec: d.as_secs().min(i64::MAX as u64) as libc::time_t,
                tv_nsec: d.subsec_nanos() as libc::c_long,
            });
            let ts_ptr = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
            // SAFETY: `events` is a valid mutable slice; `ts_ptr` is null or valid timespec.
            let n = unsafe {
                libc::kevent(
                    self.fd.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    ts_ptr,
                )
            };
            if n >= 0 {
                for (dst, ev) in out.iter_mut().zip(&events[..n as usize]) {
                    *dst = Event {
                        ident: ev.ident,
                        tag: ev.udata as usize,
                        writable: ev.filter == libc::EVFILT_WRITE,
                        eof: ev.flags & libc::EV_EOF != 0,
                    };
                }
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Default)]
struct Interests {
    read: Option<usize>,
    write: Option<usize>,
}

#[cfg(target_os = "linux")]
fn timeout_ms(timeout: Option<Duration>) -> libc::c_int {
    match timeout {
        None => -1,
        Some(d) => d.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32,
    }
}

#[cfg(target_os = "linux")]
impl Poller {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: epoll_create1 returns a fresh descriptor or -1.
        let raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: take sole ownership of the new epoll instance.
        Ok(Self { fd: unsafe { OwnedFd::from_raw_fd(raw) }, interests: Default::default() })
    }

    // epoll has one registration per fd. Keep both full-width tags in the
    // owning event loop, including when flow control disarms just one direction.
    fn change(&self, fd: RawFd, write: bool, tag: Option<usize>) -> io::Result<()> {
        let mut map = self.interests.borrow_mut();
        let mut previous = map.get(&fd).copied();
        loop {
            let mut next = previous.unwrap_or_default();
            if write {
                next.write = tag;
            } else {
                next.read = tag;
            }
            let mut mask = 0;
            if next.read.is_some() {
                mask |= libc::EPOLLIN | libc::EPOLLRDHUP;
            }
            if next.write.is_some() {
                mask |= libc::EPOLLOUT;
            }
            let op = match (previous.is_some(), mask != 0) {
                (false, false) => return Ok(()),
                (false, true) => libc::EPOLL_CTL_ADD,
                (true, true) => libc::EPOLL_CTL_MOD,
                (true, false) => libc::EPOLL_CTL_DEL,
            };
            let mut ev = libc::epoll_event { events: mask as u32, u64: fd as u64 };
            // SAFETY: ev is initialized and epoll_ctl copies it synchronously.
            if unsafe { libc::epoll_ctl(self.fd.as_raw_fd(), op, fd, &mut ev) } == 0 {
                if mask == 0 {
                    map.remove(&fd);
                } else {
                    map.insert(fd, next);
                }
                return Ok(());
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                // Closing an fd implicitly removes it from epoll. A newly
                // accepted socket can reuse its number, but not its tags.
                Some(libc::ENOENT) if previous.is_some() => {
                    map.remove(&fd);
                    previous = None;
                }
                _ => return Err(err),
            }
        }
    }

    pub(crate) fn add_read(&self, fd: RawFd, tag: usize) -> io::Result<()> {
        self.change(fd, false, Some(tag))
    }

    pub(crate) fn disable_read(&self, fd: RawFd, _tag: usize) {
        self.delete_read(fd);
    }

    pub(crate) fn delete_read(&self, fd: RawFd) {
        let _ = self.change(fd, false, None);
    }

    pub(crate) fn add_write(&self, fd: RawFd, tag: usize) -> io::Result<()> {
        self.change(fd, true, Some(tag))
    }

    pub(crate) fn delete_write(&self, fd: RawFd) {
        let _ = self.change(fd, true, None);
    }

    pub(crate) fn wait_deadline<const N: usize>(
        &self,
        out: &mut [Event; N],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        // The epoll implementation always respects the original deadline.
        self.wait(out, timeout)
    }

    pub(crate) fn wait<const N: usize>(
        &self,
        out: &mut [Event; N],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        // Reserve two output slots per registration for simultaneous IN and OUT.
        const { assert!(N >= 2) };
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; N];
        let start = timeout.map(|_| std::time::Instant::now());
        let mut ms = timeout_ms(timeout);
        let n = loop {
            // SAFETY: events has space for at least N/2 epoll_event records.
            let n = unsafe { libc::epoll_wait(self.fd.as_raw_fd(), events.as_mut_ptr(), (N / 2) as i32, ms) };
            if n >= 0 {
                break n as usize;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
            if let Some((duration, start)) = timeout.zip(start) {
                ms = timeout_ms(Some(duration.saturating_sub(start.elapsed())));
            }
        };
        let map = self.interests.borrow();
        let mut count = 0;
        for ev in &events[..n] {
            let ident = ev.u64 as usize;
            let Some(tags) = map.get(&(ident as RawFd)) else { continue };
            let flags = ev.events as i32;
            let closed = flags & (libc::EPOLLHUP | libc::EPOLLERR) != 0;
            let eof = closed || flags & libc::EPOLLRDHUP != 0;
            if let Some(tag) = tags.read
                && (eof || flags & libc::EPOLLIN != 0)
            {
                out[count] = Event { ident, tag, writable: false, eof };
                count += 1;
            }
            if let Some(tag) = tags.write
                && (closed || flags & libc::EPOLLOUT != 0)
            {
                out[count] = Event { ident, tag, writable: true, eof };
                count += 1;
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    #[test]
    #[cfg(target_os = "linux")]
    fn epoll_timeout_uses_infinite_or_rounded_up_milliseconds() {
        assert_eq!(timeout_ms(None), -1);
        assert_eq!(timeout_ms(Some(Duration::ZERO)), 0);
        assert_eq!(timeout_ms(Some(Duration::from_nanos(1))), 1);
        assert_eq!(timeout_ms(Some(Duration::from_micros(999))), 1);
        assert_eq!(timeout_ms(Some(Duration::from_millis(12))), 12);
        assert_eq!(timeout_ms(Some(Duration::MAX)), i32::MAX);
    }

    #[test]
    fn read_and_write_tags_survive_flow_control() {
        let poller = Poller::new().unwrap();
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let fd = socket.as_raw_fd();
        let mut events = [Event::default(); 4];
        poller.add_read(fd, usize::MAX - 1).unwrap();
        assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 0);
        poller.add_write(fd, usize::MAX).unwrap();
        peer.write_all(b"message").unwrap();
        let n = poller.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
        assert!(events[..n].iter().any(|e| !e.writable && e.tag == usize::MAX - 1));
        assert!(events[..n].iter().any(|e| e.writable && e.tag == usize::MAX));
        poller.disable_read(fd, usize::MAX - 1);
        assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 1);
        assert!(events[0].writable);
        poller.add_read(fd, 7).unwrap();
        poller.delete_write(fd);
        assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 1);
        assert_eq!(events[0].tag, 7);
        assert!(!events[0].writable);
        poller.delete_read(fd);
        assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 0);
    }
}
