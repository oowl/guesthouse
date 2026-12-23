// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! macOS OS-primitive implementations (`kqueue`, `getpeereid`, POSIX SHM, Mach residency discard,
//! `F_BARRIERFSYNC`/`F_FULLFSYNC`/`F_PUNCHHOLE`, `mach_absolute_time`, Mach latency QoS).

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::PollEvent;

const STACK_POLL_EVENTS: usize = 64;
const SHM_CREATE_RETRIES: usize = 8;

pub(super) struct PollerInner {
    fd: OwnedFd,
}

impl PollerInner {
    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: `kqueue()` creates a new kernel event queue descriptor.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly created valid kqueue descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `raw` is owned by `fd`; mark it close-on-exec.
        if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    #[inline]
    pub(super) fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn kevent_ctl(&self, fd: RawFd, filter: i16, flags: u16, token: u64) -> io::Result<()> {
        let ev = kevent_entry(fd, filter, flags, token);
        // SAFETY: `self.fd` is a valid kqueue descriptor; `ev` is an initialized `kevent`.
        let rc = unsafe {
            libc::kevent(self.raw_fd(), &raw const ev, 1, core::ptr::null_mut(), 0, core::ptr::null())
        };
        if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn delete_filter(&self, fd: RawFd, filter: i16, ignore_ebadf: bool) -> io::Result<()> {
        if let Err(err) = self.kevent_ctl(fd, filter, libc::EV_DELETE, 0) {
            let raw = err.raw_os_error();
            if raw == Some(libc::ENOENT) || (ignore_ebadf && raw == Some(libc::EBADF)) {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn register(&self, fd: RawFd, token: u64, readable: bool, writable: bool) -> io::Result<()> {
        if readable {
            self.kevent_ctl(fd, libc::EVFILT_READ, libc::EV_ADD, token)?;
        }
        if writable && let Err(err) = self.kevent_ctl(fd, libc::EVFILT_WRITE, libc::EV_ADD, token) {
            if readable {
                let _ = self.delete_filter(fd, libc::EVFILT_READ, true);
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn modify(&self, fd: RawFd, token: u64, readable: bool, writable: bool) -> io::Result<()> {
        if readable {
            self.kevent_ctl(fd, libc::EVFILT_READ, libc::EV_ADD, token)?;
        } else {
            self.delete_filter(fd, libc::EVFILT_READ, false)?;
        }
        if writable {
            self.kevent_ctl(fd, libc::EVFILT_WRITE, libc::EV_ADD, token)?;
        } else {
            self.delete_filter(fd, libc::EVFILT_WRITE, false)?;
        }
        Ok(())
    }

    pub(super) fn deregister(&self, fd: RawFd) -> io::Result<()> {
        self.delete_filter(fd, libc::EVFILT_READ, true)?;
        self.delete_filter(fd, libc::EVFILT_WRITE, true)?;
        Ok(())
    }

    pub(super) fn wait(&self, out: &mut [PollEvent], timeout: Option<Duration>) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let timeout_ts = timeout.map(|d| {
            let secs = d.as_secs();
            if secs > libc::time_t::MAX as u64 {
                libc::timespec { tv_sec: libc::time_t::MAX, tv_nsec: 0 }
            } else {
                libc::timespec { tv_sec: secs as libc::time_t, tv_nsec: d.subsec_nanos() as _ }
            }
        });
        let timeout_ptr = timeout_ts.as_ref().map_or(core::ptr::null(), |ts| ts as *const libc::timespec);

        let mut stack = [kevent_entry(0, 0, 0, 0); STACK_POLL_EVENTS];
        let mut heap;
        let ev_buf: &mut [libc::kevent] = if out.len() <= stack.len() {
            &mut stack[..out.len()]
        } else {
            let cap = out.len().min(libc::c_int::MAX as usize);
            heap = vec![kevent_entry(0, 0, 0, 0); cap];
            &mut heap[..]
        };

        // SAFETY: `self.fd` is a valid kqueue descriptor; `ev_buf` is valid writable memory and
        // `timeout_ptr` is NULL (wait indefinitely -> 0 idle wakeups/s) or a valid `timespec`.
        let n = unsafe {
            libc::kevent(
                self.raw_fd(),
                core::ptr::null(),
                0,
                ev_buf.as_mut_ptr(),
                ev_buf.len() as libc::c_int,
                timeout_ptr,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = n as usize;
        for (dst, ev) in out[..count].iter_mut().zip(&ev_buf[..count]) {
            *dst = PollEvent {
                token: ev.udata as u64,
                readable: ev.filter == libc::EVFILT_READ,
                writable: ev.filter == libc::EVFILT_WRITE,
                error_or_hup: (ev.flags & (libc::EV_EOF | libc::EV_ERROR)) != 0,
            };
        }
        Ok(count)
    }
}

#[inline]
fn kevent_entry(fd: RawFd, filter: i16, flags: u16, token: u64) -> libc::kevent {
    libc::kevent { ident: fd as usize, filter, flags, fflags: 0, data: 0, udata: token as *mut libc::c_void }
}

pub(super) fn disable_sigpipe(fd: RawFd) {
    let on: libc::c_int = 1;
    // SAFETY: `fd` is an open socket descriptor; `on` is a valid `c_int` option value.
    let _ = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const on).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
}

pub(super) fn set_pipe_nosigpipe(fd: RawFd) {
    // SAFETY: `fd` is an open pipe write descriptor; `F_SETNOSIGPIPE` takes an integer flag.
    let _ = unsafe { libc::fcntl(fd, libc::F_SETNOSIGPIPE, 1 as libc::c_int) };
}

pub(super) fn peer_euid(fd: RawFd) -> io::Result<libc::uid_t> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `fd` is a connected AF_UNIX stream socket; `euid`/`egid` are writable locals.
    if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(euid)
}

pub(super) fn get_random_bytes(buf: &mut [u8]) -> io::Result<()> {
    for chunk in buf.chunks_mut(256) {
        // SAFETY: `chunk` is a valid writable slice of length <= 256 as required by `getentropy(2)`.
        if unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn create_guest_ram_fd(size: usize) -> io::Result<OwnedFd> {
    let len_off = libc::off_t::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "RAM size overflows off_t"))?;
    let mut last_err = io::Error::new(io::ErrorKind::AlreadyExists, "failed to allocate unique SHM name");
    for _ in 0..SHM_CREATE_RETRIES {
        let rnd = super::get_random_u64()?;
        // 20-byte unpredictable name, well within macOS `PSHMNAMLEN` (31 bytes).
        let name = format!("/gh-{rnd:016x}");
        let cname = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid SHM name"))?;

        // SAFETY: `cname` is a valid NUL-terminated C string; `shm_open` creates a new SHM fd.
        let raw_fd = unsafe {
            libc::shm_open(cname.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint)
        };
        if raw_fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                last_err = err;
                continue;
            }
            return Err(err);
        }
        // SAFETY: `raw_fd` is a valid newly opened file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // Immediately unlink the SHM name so no kernel entry leaks if the process terminates;
        // the open `OwnedFd` remains valid for `ftruncate`, `mmap`, and `SCM_RIGHTS`.
        // SAFETY: `cname` is a valid NUL-terminated C string.
        unsafe {
            libc::shm_unlink(cname.as_ptr());
        }

        // Set `FD_CLOEXEC` explicitly (macOS `shm_open` does not accept `O_CLOEXEC`).
        // SAFETY: `raw_fd` is open and owned by `fd`.
        if unsafe { libc::fcntl(raw_fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }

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

        return Ok(fd);
    }
    Err(last_err)
}

pub(super) unsafe fn advise_guest_ram(_ptr: *mut u8, _len: usize) {}

// ---------------------------------------------------------------------------
// macOS Mach page residency query + MADV_FREE_REUSABLE discard
// ---------------------------------------------------------------------------

const VM_PAGE_QUERY_PAGE_PRESENT: i32 = 0x0001;

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_page_range_query(
        target_map: libc::mach_port_t,
        address: u64,
        size: u64,
        dispositions: u64,
        dispositions_count: *mut u64,
    ) -> libc::kern_return_t;
}

pub(super) unsafe fn discard_guest_ram(ptr: *mut u8, len: usize, _fd: RawFd, _file_offset: u64) {
    if len == 0 {
        return;
    }
    const QUERY_PAGES: usize = 1024;
    let page = super::host_page_size();
    let mut disposition = [0i32; QUERY_PAGES];
    let mut done = 0usize;

    // SAFETY: `mach_task_self_` holds the current task's Mach send right (initialized by libSystem).
    let task = unsafe { mach_task_self_ };

    while done < len {
        let span = (len - done).min(QUERY_PAGES * page);
        let mut count = (span / page) as u64;
        // SAFETY: `done + span <= len`.
        let chunk_ptr = unsafe { ptr.add(done) };

        // SAFETY: `disposition` holds at least `count` `i32` entries; `count` is valid writable.
        let kr = unsafe {
            mach_vm_page_range_query(
                task,
                chunk_ptr as usize as u64,
                span as u64,
                disposition.as_mut_ptr() as usize as u64,
                &mut count,
            )
        };
        if kr == libc::KERN_SUCCESS {
            let n = (count as usize).min(QUERY_PAGES);
            for (i, &disp) in disposition[..n].iter().enumerate() {
                if (disp & VM_PAGE_QUERY_PAGE_PRESENT) != 0 {
                    // SAFETY: `i * page < span`, pulling the Stage-2 dirty page into this
                    // process's page table so `MADV_FREE_REUSABLE` cleans it.
                    let _ = unsafe { core::ptr::read_volatile(chunk_ptr.add(i * page)) };
                }
            }
        }
        done += span;
    }

    // SAFETY: `ptr..ptr+len` is a valid shared mmap range owned by the caller.
    unsafe {
        libc::madvise(ptr.cast(), len, libc::MADV_FREE_REUSABLE);
        libc::madvise(ptr.cast(), len, libc::MADV_FREE);
    }
}

pub(super) unsafe fn advise_anon_reclaim(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    // SAFETY: caller guarantees `[ptr, ptr + len)` is page-aligned within a valid private
    // anonymous mapping.
    unsafe {
        if libc::madvise(ptr.cast(), len, libc::MADV_FREE_REUSABLE) != 0 {
            libc::madvise(ptr.cast(), len, libc::MADV_FREE);
        }
    }
}

pub(super) unsafe fn advise_anon_reuse(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    // SAFETY: caller guarantees `[ptr, ptr + len)` is page-aligned within a valid private
    // anonymous mapping.
    unsafe {
        libc::madvise(ptr.cast(), len, libc::MADV_FREE_REUSE);
    }
}

pub(super) fn configure_disk_nocache(fd: RawFd, nocache: bool) {
    if nocache {
        // SAFETY: valid file descriptor; `F_NOCACHE` takes an integer flag (1 = enabled).
        // Best-effort: some virtual filesystems reject `F_NOCACHE`, so ignore non-fatal errors.
        let _ = unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1 as libc::c_int) };
    }
}

pub(super) fn sync_file_barrier(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: valid open file descriptor.
        let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) };
        if r == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        // Fallback to `sync_data` if a non-APFS volume rejects `F_BARRIERFSYNC`.
        if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) {
            return file.sync_data();
        }
        return Err(err);
    }
}

pub(super) fn sync_file_full(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: valid open file descriptor.
        let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
        if r == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

pub(super) fn punch_hole_file(fd: RawFd, offset: u64, len: u64) -> io::Result<bool> {
    if len == 0 {
        return Ok(false);
    }
    let fp_offset = libc::off_t::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hole offset overflows off_t"))?;
    let fp_length = libc::off_t::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hole length overflows off_t"))?;
    let mut arg = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset, fp_length };
    let ret = loop {
        // SAFETY: `arg` is a valid initialized `fpunchhole_t` matching Darwin `F_PUNCHHOLE`.
        let r = unsafe { libc::fcntl(fd, libc::F_PUNCHHOLE, &mut arg) };
        if r == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break r;
    };
    if ret == 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL | libc::EOPNOTSUPP)) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

pub(super) fn reflink_file(_src_fd: RawFd, _dst_fd: RawFd) -> io::Result<bool> {
    Ok(false)
}

// ---------------------------------------------------------------------------
// macOS Mach timebase & vCPU thread QoS tier 0 (matching QEMU patch 0011)
// ---------------------------------------------------------------------------

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[repr(C)]
struct ThreadLatencyQosPolicyData {
    thread_latency_qos_tier: i32,
}

#[repr(C)]
struct ThreadPrecedencePolicyData {
    importance: i32,
}

const THREAD_PRECEDENCE_POLICY: u32 = 3;
const THREAD_LATENCY_QOS_POLICY: u32 = 7;
const LATENCY_QOS_TIER_0: i32 = (0xFF << 16) | 1;
const LATENCY_QOS_TIER_UNSPECIFIED: i32 = 0;

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
    fn pthread_mach_thread_np(thread: libc::pthread_t) -> libc::mach_port_t;
    fn thread_policy_set(
        thread: libc::mach_port_t,
        flavor: u32,
        policy_info: *mut i32,
        policy_info_cnt: u32,
    ) -> libc::kern_return_t;
    fn thread_policy_get(
        thread: libc::mach_port_t,
        flavor: u32,
        policy_info: *mut i32,
        policy_info_cnt: *mut u32,
        get_default: *mut i32,
    ) -> libc::kern_return_t;
}

pub(super) fn host_counter_ticks() -> u64 {
    // SAFETY: `mach_absolute_time` takes no pointers and is thread-safe.
    unsafe { mach_absolute_time() }
}

pub(super) fn counter_ticks_to_ns(ticks: u64) -> u64 {
    static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `info` is a valid writable local.
        let kr = unsafe { mach_timebase_info(&mut info) };
        if kr == libc::KERN_SUCCESS && info.denom != 0 { (info.numer, info.denom) } else { (1, 1) }
    });
    ((u128::from(ticks) * u128::from(numer)) / u128::from(denom)) as u64
}

pub(super) fn apply_vcpu_thread_qos() -> bool {
    static WARNED: AtomicBool = AtomicBool::new(false);
    // SAFETY: `pthread_self` and `pthread_mach_thread_np` query the current thread's port.
    let mach_thread = unsafe { pthread_mach_thread_np(libc::pthread_self()) };

    let mut want = ThreadLatencyQosPolicyData { thread_latency_qos_tier: LATENCY_QOS_TIER_0 };
    let mut got = ThreadLatencyQosPolicyData { thread_latency_qos_tier: LATENCY_QOS_TIER_UNSPECIFIED };
    let mut precedence = ThreadPrecedencePolicyData { importance: 6 };
    let mut count: u32 = 1;
    let mut get_default: i32 = 0;

    // SAFETY: policy structs are single `i32` fields (`count = 1`) matching Mach ABI.
    let mut kr = unsafe {
        thread_policy_set(mach_thread, THREAD_LATENCY_QOS_POLICY, (&raw mut want).cast::<i32>(), 1)
    };
    if kr == libc::KERN_SUCCESS {
        // SAFETY: valid writable locals.
        kr = unsafe {
            thread_policy_get(
                mach_thread,
                THREAD_LATENCY_QOS_POLICY,
                (&raw mut got).cast::<i32>(),
                &mut count,
                &mut get_default,
            )
        };
    }
    // SAFETY: valid policy struct (`count = 1`).
    let kp = unsafe {
        thread_policy_set(mach_thread, THREAD_PRECEDENCE_POLICY, (&raw mut precedence).cast::<i32>(), 1)
    };

    let ok = kr == libc::KERN_SUCCESS
        && got.thread_latency_qos_tier == LATENCY_QOS_TIER_0
        && kp == libc::KERN_SUCCESS;
    if !ok && !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "guesthouse-vmm: vCPU latency QoS tier 0 not taken (kr={kr}, tier=0x{:x}, prec_kr={kp})",
            got.thread_latency_qos_tier
        );
    }
    ok
}
