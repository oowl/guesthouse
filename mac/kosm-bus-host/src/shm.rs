// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared-memory regions (file-backed and anonymous unlinked FDs), non-blocking
//! wake FIFOs, pipes, Unix domain socket listeners, and queue doorbells.

mod doorbell;

use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_HDR_OFF, KOSM_BUS_PAGE_SIZE, KOSM_NET_HDR_OFF, KosmAdminPage, KosmAudioHeader, KosmNetHeader,
    KosmNetRingCtrl, KosmRingHdr,
};
use std::ffi::CString;
use std::io;
use std::mem::{align_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

pub(crate) use doorbell::{Doorbell, doorbell_fds, drain_doorbell_fd, kick_doorbell_fd};
pub use doorbell::{PipePair, WakeFifo};

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mkostemp(template: *mut libc::c_char, oflags: libc::c_int) -> libc::c_int;
}

#[cfg(target_os = "linux")]
pub(crate) fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts is writable, CLOCK_MONOTONIC is a Linux system clock.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub(crate) fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))
}

/// Atomically increments a host-private epoch counter, skipping `0` on wrap.
#[inline]
pub(crate) fn bump_private_epoch(epoch: &AtomicU32) -> u32 {
    loop {
        let cur = epoch.load(Ordering::Relaxed);
        let next = cur.wrapping_add(1).max(1);
        if epoch.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            return next;
        }
    }
}

#[cfg(target_os = "macos")]
/// Generates 64 bits of CSPRNG randomness via macOS `getentropy(2)`.
pub(crate) fn csprng_u64() -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    // SAFETY: `bytes` is a valid 8-byte buffer (<= 256 byte limit for `getentropy`).
    if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from_ne_bytes(bytes))
}

#[cfg(target_os = "macos")]
/// Formats a Darwin-valid (`<= 31` byte `PSHMNAMLEN`) POSIX SHM name from `prefix`
/// and 64 bits of CSPRNG entropy.
pub(crate) fn format_random_pshm_name(prefix: &str, rand_u64: u64) -> String {
    let trimmed = prefix.strip_prefix("kosm-").unwrap_or(prefix);
    let mut tag = String::with_capacity(4);
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            tag.push(ch.to_ascii_lowercase());
            if tag.len() == 4 {
                break;
            }
        }
    }
    if tag.is_empty() { format!("/kb_{rand_u64:016x}") } else { format!("/kb_{tag}_{rand_u64:016x}") }
}

#[cfg(target_os = "linux")]
pub(crate) fn csprng_u64() -> io::Result<u64> {
    let mut bytes = [0; 8];
    let mut remaining = &mut bytes[..];
    while !remaining.is_empty() {
        // SAFETY: remaining is a writable slice, flags 0 requests the initialized kernel RNG.
        let n = unsafe { libc::getrandom(remaining.as_mut_ptr().cast(), remaining.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty getrandom result"));
        }
        remaining = &mut remaining[n as usize..];
    }
    Ok(u64::from_ne_bytes(bytes))
}

#[cfg(target_os = "linux")]
fn peer_uid(fd: RawFd) -> io::Result<libc::uid_t> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are writable and len is the exact size of cred.
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) }
        < 0
    {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid SO_PEERCRED length"));
    }
    if cred.pid == 0 {
        return Err(io::Error::from_raw_os_error(libc::ENOTCONN));
    }
    Ok(cred.uid)
}

#[cfg(target_os = "macos")]
fn peer_uid(fd: RawFd) -> io::Result<libc::uid_t> {
    let mut euid = 0;
    let mut egid = 0;
    // SAFETY: getpeereid writes to the two scalar output arguments.
    if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(euid)
}

/// Verifies that the peer connected on an `AF_UNIX` socket has effective UID
/// equal to the expected uid.
pub(crate) fn verify_peer_uid(fd: RawFd, expected_uid: libc::uid_t) -> io::Result<libc::uid_t> {
    let euid = peer_uid(fd)?;
    if euid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer euid {euid} does not match expected euid {expected_uid}"),
        ));
    }
    Ok(euid)
}

/// Atomically copies `dst.len()` bytes from guest-writable SHM at `src` into `dst`
/// (`AtomicU64` for 8-byte aligned spans, `AtomicU8` for edges), avoiding data-race UB.
///
/// # Safety
/// `src` must point to at least `dst.len()` readable bytes inside a live mapped SHM region.
pub(crate) unsafe fn shm_read_bytes(src: *const u8, dst: &mut [u8]) {
    let (mut s, mut d, mut len) = (src.cast_mut(), dst.as_mut_ptr(), dst.len());
    // SAFETY: Caller guarantees `src[..len]` is mapped SHM and `dst[..len]` is writable;
    // aligned middle loop checks 8-byte alignment before `AtomicU64` loads.
    unsafe {
        while len > 0 && !(s as usize).is_multiple_of(align_of::<AtomicU64>()) {
            *d = AtomicU8::from_ptr(s).load(Ordering::Relaxed);
            s = s.add(1);
            d = d.add(1);
            len -= 1;
        }
        while len >= size_of::<u64>() {
            let word = AtomicU64::from_ptr(s.cast::<u64>()).load(Ordering::Relaxed);
            std::ptr::write_unaligned(d.cast::<u64>(), word);
            s = s.add(size_of::<u64>());
            d = d.add(size_of::<u64>());
            len -= size_of::<u64>();
        }
        while len > 0 {
            *d = AtomicU8::from_ptr(s).load(Ordering::Relaxed);
            s = s.add(1);
            d = d.add(1);
            len -= 1;
        }
    }
}

/// Atomically copies `src.len()` bytes from `src` into guest-writable SHM at `dst`
/// (`AtomicU64` for 8-byte aligned spans, `AtomicU8` for edges), avoiding data-race UB.
///
/// # Safety
/// `dst` must point to at least `src.len()` writable bytes inside a live mapped SHM region.
pub(crate) unsafe fn shm_write_bytes(dst: *mut u8, src: &[u8]) {
    let (mut d, mut s, mut len) = (dst, src.as_ptr(), src.len());
    // SAFETY: Caller guarantees `dst[..len]` is mapped SHM and `src[..len]` is readable;
    // aligned middle loop checks 8-byte alignment before `AtomicU64` stores.
    unsafe {
        while len > 0 && !(d as usize).is_multiple_of(align_of::<AtomicU64>()) {
            AtomicU8::from_ptr(d).store(*s, Ordering::Relaxed);
            d = d.add(1);
            s = s.add(1);
            len -= 1;
        }
        while len >= size_of::<u64>() {
            let word = std::ptr::read_unaligned(s.cast::<u64>());
            AtomicU64::from_ptr(d.cast::<u64>()).store(word, Ordering::Relaxed);
            d = d.add(size_of::<u64>());
            s = s.add(size_of::<u64>());
            len -= size_of::<u64>();
        }
        while len > 0 {
            AtomicU8::from_ptr(d).store(*s, Ordering::Relaxed);
            d = d.add(1);
            s = s.add(1);
            len -= 1;
        }
    }
}

/// Atomically zeroes `len` bytes of guest-writable SHM starting at `dst` using
/// `Relaxed` atomic stores (`AtomicU64` / `AtomicU8`), avoiding data-race UB.
///
/// # Safety
/// `dst` must point to at least `len` writable bytes inside a live mapped SHM region.
pub(crate) unsafe fn shm_zero_bytes(dst: *mut u8, mut len: usize) {
    let mut d = dst;
    // SAFETY: Caller guarantees `dst[..len]` is mapped writable SHM; aligned middle
    // loop checks 8-byte alignment before `AtomicU64` stores.
    unsafe {
        while len > 0 && !(d as usize).is_multiple_of(align_of::<AtomicU64>()) {
            AtomicU8::from_ptr(d).store(0, Ordering::Relaxed);
            d = d.add(1);
            len -= 1;
        }
        while len >= size_of::<u64>() {
            AtomicU64::from_ptr(d.cast::<u64>()).store(0, Ordering::Relaxed);
            d = d.add(size_of::<u64>());
            len -= size_of::<u64>();
        }
        while len > 0 {
            AtomicU8::from_ptr(d).store(0, Ordering::Relaxed);
            d = d.add(1);
            len -= 1;
        }
    }
}

/// Drains all currently queued bytes from a non-blocking pipe read FD.
/// Returns `(read_any, saw_eof)`.
pub(crate) fn drain_pipe_fd(fd: RawFd) -> (bool, bool) {
    let mut sink = [0u8; 64];
    let mut any = false;
    loop {
        // SAFETY: `sink` is writable for `sink.len()` bytes; `fd` is non-blocking.
        let n = unsafe { libc::read(fd, sink.as_mut_ptr().cast(), sink.len()) };
        if n > 0 {
            any = true;
            continue;
        }
        if n == 0 {
            return (any, true);
        }
        if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return (any, false);
    }
}

pub(crate) fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid open file descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is valid and `FD_CLOEXEC` is a standard descriptor flag.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn set_nonblock(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid open file descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is valid and `O_NONBLOCK` is a standard status flag.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(target_os = "macos")]
pub(crate) const SEND_FLAGS: libc::c_int = 0;
#[cfg(target_os = "linux")]
pub(crate) const RECV_FD_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(target_os = "macos")]
pub(crate) const RECV_FD_FLAGS: libc::c_int = 0;

#[cfg(target_os = "linux")]
pub(crate) fn set_nosigpipe(_fd: RawFd) -> io::Result<()> {
    // Linux sockets use MSG_NOSIGNAL per send.
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn set_nosigpipe(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid pipe/socket/FIFO descriptor on macOS.
    if unsafe { libc::fcntl(fd, libc::F_SETNOSIGPIPE, 1) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Non-blocking 1-byte write used for doorbell pipes and wake FIFOs.
/// Ignores `EAGAIN`, `EINTR`, and `EPIPE` (caller tracks peer disconnects separately).
pub(crate) fn write_wake_byte(fd: RawFd, byte: u8) {
    loop {
        // SAFETY: `&byte` points to 1 readable byte and `fd` is non-blocking with F_SETNOSIGPIPE.
        let rc = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
        if rc >= 0 {
            return;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return;
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn sealed_memfd(name: &std::ffi::CStr, size: usize) -> io::Result<OwnedFd> {
    // SAFETY: name is NUL terminated. This creates a fresh anonymous file.
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw is newly allocated and exclusively owned.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: raw is our writable memfd, and the seals allow shared writable mappings.
    if unsafe { libc::ftruncate(raw, size as libc::off_t) } < 0
        || unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, seals) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// 16 KiB-sized shared-memory slice mapped with `MAP_SHARED`.
pub struct ShmRegion {
    fd: OwnedFd,
    base: NonNull<u8>,
    size: usize,
    unlink_path: Option<PathBuf>,
}

// SAFETY: `ShmRegion` owns its mapping and fd; concurrent guest/host access to mapped
// headers and ring payloads uses atomic operations or SPSC-synchronized raw pointers.
unsafe impl Send for ShmRegion {}
unsafe impl Sync for ShmRegion {}

impl ShmRegion {
    fn validate_size(size: usize) -> io::Result<()> {
        let page = KOSM_BUS_PAGE_SIZE as usize;
        if size == 0 || !size.is_multiple_of(page) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "SHM size must be non-zero and 16 KiB aligned",
            ));
        }
        Ok(())
    }

    fn map_fd(fd: OwnedFd, size: usize, unlink_path: Option<PathBuf>) -> io::Result<Self> {
        // SAFETY: `fd` is a valid writable file descriptor and `size` fits in `off_t`.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } < 0 {
            let err = io::Error::last_os_error();
            if let Some(ref p) = unlink_path {
                let _ = std::fs::remove_file(p);
            }
            return Err(err);
        }

        Self::map_sized_fd(fd, size, unlink_path)
    }

    fn map_sized_fd(fd: OwnedFd, size: usize, unlink_path: Option<PathBuf>) -> io::Result<Self> {
        // SAFETY: `fd` is truncated to `size` bytes; `MAP_SHARED` mapping is unmapped in Drop.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            if let Some(ref p) = unlink_path {
                let _ = std::fs::remove_file(p);
            }
            return Err(err);
        }
        let base = NonNull::new(ptr.cast::<u8>()).ok_or_else(|| {
            // SAFETY: `ptr` was returned by `mmap`.
            unsafe { libc::munmap(ptr, size) };
            io::Error::other("mmap returned null")
        })?;
        Ok(Self { fd, base, size, unlink_path })
    }

    /// Creates a `0600` file-backed SHM slice at `path` (unlinking any stale file first).
    pub fn create_file_backed(path: PathBuf, size: usize) -> io::Result<Self> {
        Self::validate_size(size)?;
        let _ = std::fs::remove_file(&path);
        let c_p = c_path(&path)?;
        // SAFETY: `c_p` is NUL-terminated; O_CREAT|O_EXCL|O_NOFOLLOW avoids following symlinks.
        let raw_fd = unsafe {
            libc::open(
                c_p.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` was just returned by `open`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        Self::map_fd(fd, size, Some(path))
    }

    /// Linux anonymous slices have a fixed size even when sent to an external helper.
    #[cfg(target_os = "linux")]
    pub fn create_anonymous_unlinked(_dir: &Path, prefix: &str, size: usize) -> io::Result<Self> {
        Self::validate_size(size)?;
        let name = CString::new(prefix)?;
        let fd = sealed_memfd(&name, size)?;
        Self::map_sized_fd(fd, size, None)
    }

    #[cfg(target_os = "macos")]
    /// Creates an anonymous unlinked `0600` SHM slice backed by anonymous POSIX SHM
    /// (`shm_open` + immediate `shm_unlink`) with a CSPRNG random name and `FD_CLOEXEC`,
    /// avoiding APFS `vnode_pager` dirty-page writeback (`PERF-04`). Falls back to
    /// `mkostemp(O_CLOEXEC)` + `unlink` inside `dir` only if `shm_open` fails.
    pub fn create_anonymous_unlinked(dir: &Path, prefix: &str, size: usize) -> io::Result<Self> {
        Self::validate_size(size)?;
        if let Ok(region) = Self::try_create_pshm_fd(prefix).and_then(|fd| Self::map_fd(fd, size, None)) {
            return Ok(region);
        }
        Self::create_anonymous_mkostemp(dir, prefix, size)
    }

    #[cfg(target_os = "macos")]
    fn try_create_pshm_fd(prefix: &str) -> io::Result<OwnedFd> {
        let mut last_err = None;
        for _ in 0..16 {
            let rand_u64 = csprng_u64()?;
            let name = format_random_pshm_name(prefix, rand_u64);
            let c_name = CString::new(name)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid shm name"))?;
            // SAFETY: `c_name` is a valid NUL-terminated POSIX shm name (< 31 bytes);
            // on Darwin `shm_open` takes `(const char *, int, mode_t)` via varargs (`c_uint` promoted).
            let raw_fd = unsafe {
                libc::shm_open(
                    c_name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                    0o600 as libc::c_uint,
                )
            };
            if raw_fd >= 0 {
                // Immediately unlink so no name persists in the global POSIX shm namespace.
                // SAFETY: `c_name` was just created by `shm_open`.
                let _ = unsafe { libc::shm_unlink(c_name.as_ptr()) };
                // SAFETY: `raw_fd` was returned by `shm_open`.
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                set_cloexec(fd.as_raw_fd())?;
                return Ok(fd);
            }
            let err = io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::EEXIST | libc::EINTR)) {
                last_err = Some(err);
                continue;
            }
            return Err(err);
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("shm_open failed")))
    }

    #[cfg(target_os = "macos")]
    fn create_anonymous_mkostemp(dir: &Path, prefix: &str, size: usize) -> io::Result<Self> {
        let mut buf = c_path(&dir.join(format!(".{prefix}-XXXXXX")))?.into_bytes_with_nul();
        // SAFETY: `buf` is a mutable NUL-terminated template ending in `XXXXXX`;
        // `O_CLOEXEC` is applied atomically at open time.
        let raw_fd = unsafe { mkostemp(buf.as_mut_ptr().cast(), libc::O_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` was returned by `mkostemp`; unlink immediately so no entry remains.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let _ = unsafe { libc::unlink(buf.as_ptr().cast()) };
        Self::map_fd(fd, size, None)
    }

    #[inline]
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Returns a raw pointer to `[offset .. offset + len]` if entirely in bounds.
    #[inline]
    pub fn ptr_at(&self, offset: usize, len: usize) -> Option<*mut u8> {
        let end = offset.checked_add(len)?;
        if end > self.size {
            return None;
        }
        // SAFETY: `offset <= end <= self.size` within the mapped region.
        Some(unsafe { self.base.as_ptr().add(offset) })
    }

    /// Zeroes `[offset .. offset + len]` atomically (used for headers/admin pages while
    /// keeping unused data pages sparse/lazy-faulted).
    pub fn zero_range(&self, offset: usize, len: usize) {
        let ptr = self.ptr_at(offset, len).expect("zero_range offset+len exceeds SHM region");
        // SAFETY: `ptr` is valid for `len` writable bytes inside this mapping.
        unsafe { shm_zero_bytes(ptr, len) };
    }

    /// Borrows a `KosmRingHdr` at 8-byte-aligned `offset` inside this SHM region.
    ///
    /// # Panics
    /// Panics if `offset` is misaligned or `offset + sizeof(KosmRingHdr) > self.size`.
    #[inline]
    pub fn ring_hdr_at(&self, offset: usize) -> &KosmRingHdr {
        assert!(offset.is_multiple_of(align_of::<KosmRingHdr>()));
        let ptr =
            self.ptr_at(offset, size_of::<KosmRingHdr>()).expect("KosmRingHdr offset out of SHM bounds");
        // SAFETY: `self.base` is page-aligned (16 KiB), `offset` is 8-byte aligned,
        // the region stays mapped for `&self`, and all runtime fields are atomics.
        unsafe { &*ptr.cast::<KosmRingHdr>() }
    }

    /// Borrows `KosmAdminPage` at offset 0 of this SHM region.
    ///
    /// # Panics
    /// Panics if `self.size < sizeof(KosmAdminPage)`.
    #[inline]
    pub fn admin_page(&self) -> &KosmAdminPage {
        let ptr = self.ptr_at(0, size_of::<KosmAdminPage>()).expect("SHM region smaller than KosmAdminPage");
        // SAFETY: `self.base` is page-aligned (16 KiB >= 8 B), stays mapped for `&self`,
        // and all runtime fields are atomics.
        unsafe { &*ptr.cast::<KosmAdminPage>() }
    }

    /// Borrows `KosmNetHeader` at `KOSM_NET_HDR_OFF` (offset 0) inside a 16 MiB Net SHM slice.
    ///
    /// # Panics
    /// Panics if `self.size < sizeof(KosmNetHeader)`.
    #[inline]
    pub fn net_header(&self) -> &KosmNetHeader {
        let ptr = self
            .ptr_at(KOSM_NET_HDR_OFF as usize, size_of::<KosmNetHeader>())
            .expect("SHM region smaller than KosmNetHeader");
        // SAFETY: `self.base` is page-aligned (16 KiB >= 4 B), stays mapped for `&self`,
        // and all runtime fields are atomics.
        unsafe { &*ptr.cast::<KosmNetHeader>() }
    }

    /// Borrows `KosmNetRingCtrl` at 8-byte-aligned `offset` inside a Net SHM slice.
    ///
    /// # Panics
    /// Panics if `offset` is misaligned or out of SHM bounds.
    #[inline]
    pub fn net_ring_ctrl_at(&self, offset: usize) -> &KosmNetRingCtrl {
        assert!(offset.is_multiple_of(align_of::<KosmNetRingCtrl>()));
        let ptr = self
            .ptr_at(offset, size_of::<KosmNetRingCtrl>())
            .expect("KosmNetRingCtrl offset out of SHM bounds");
        // SAFETY: `self.base` is page-aligned, `offset` is 8-byte aligned, stays mapped for `&self`,
        // and all runtime fields are atomics.
        unsafe { &*ptr.cast::<KosmNetRingCtrl>() }
    }

    /// Borrows `KosmAudioHeader` at `KOSM_AUDIO_HDR_OFF` (offset 0) inside a 2 MiB Audio SHM slice.
    ///
    /// # Panics
    /// Panics if `self.size < sizeof(KosmAudioHeader)`.
    #[inline]
    pub fn audio_header(&self) -> &KosmAudioHeader {
        let ptr = self
            .ptr_at(KOSM_AUDIO_HDR_OFF as usize, size_of::<KosmAudioHeader>())
            .expect("SHM region smaller than KosmAudioHeader");
        // SAFETY: `self.base` is page-aligned (16 KiB >= 8 B), stays mapped for `&self`,
        // and all runtime fields are atomics.
        unsafe { &*ptr.cast::<KosmAudioHeader>() }
    }
}

impl Drop for ShmRegion {
    fn drop(&mut self) {
        // SAFETY: `self.base` and `self.size` were returned by `mmap`.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.size);
        }
        if let Some(ref p) = self.unlink_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Non-blocking 0600 Unix stream socket listener that verifies peer effective UID
/// on `accept()` and removes its path on Drop.
pub struct UnixStreamListener {
    fd: OwnedFd,
    path: PathBuf,
    expected_peer_uid: libc::uid_t,
}

impl UnixStreamListener {
    pub fn bind(path: PathBuf) -> io::Result<Self> {
        // SAFETY: `geteuid` is always safe to call.
        let my_uid = unsafe { libc::geteuid() };
        Self::bind_with_expected_uid(path, my_uid)
    }

    pub(crate) fn bind_with_expected_uid(path: PathBuf, expected_peer_uid: libc::uid_t) -> io::Result<Self> {
        let path_bytes = path.as_os_str().as_bytes();
        // SAFETY: zeroed sockaddr_un is valid for measuring `sun_path` capacity.
        let addr_cap = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path.len();
        if path_bytes.is_empty() || path_bytes.len() >= addr_cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unix socket path length invalid ({} bytes)", path_bytes.len()),
            ));
        }
        if path_bytes.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path contains NUL"));
        }

        // SAFETY: creating an AF_UNIX SOCK_STREAM socket.
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` was returned by `socket`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        set_cloexec(fd.as_raw_fd())?;
        set_nonblock(fd.as_raw_fd())?;
        set_nosigpipe(fd.as_raw_fd())?;

        // Bind to a CSPRNG staging name in the same directory, verify `lstat`, chmod 0600,
        // start listening, and atomically rename into `path` so no world-readable socket ever
        // appears at `path` (and no socket is ever listening with permissions > 0600).
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        let mut used_staging = false;
        if let Some(dir) = parent {
            for _ in 0..8 {
                let rand_suffix = (csprng_u64()? & 0xffff_ffff) as u32;
                let staging = dir.join(format!(".s{rand_suffix:08x}"));
                let staging_bytes = staging.as_os_str().as_bytes();
                if staging_bytes.len() >= addr_cap {
                    break;
                }
                match Self::bind_path_raw(fd.as_raw_fd(), staging_bytes) {
                    Ok(()) => {
                        if let Err(err) = Self::harden_and_listen(fd.as_raw_fd(), &staging) {
                            let _ = std::fs::remove_file(&staging);
                            return Err(err);
                        }
                        let c_src = c_path(&staging)?;
                        let c_dst = c_path(&path)?;
                        // SAFETY: both `c_src` and `c_dst` are valid NUL-terminated paths.
                        if unsafe { libc::rename(c_src.as_ptr(), c_dst.as_ptr()) } < 0 {
                            let err = io::Error::last_os_error();
                            let _ = std::fs::remove_file(&staging);
                            return Err(err);
                        }
                        used_staging = true;
                        break;
                    }
                    Err(e) if e.raw_os_error() == Some(libc::EADDRINUSE) => continue,
                    Err(e) => return Err(e),
                }
            }
        }

        if !used_staging {
            let _ = std::fs::remove_file(&path);
            Self::bind_path_raw(fd.as_raw_fd(), path_bytes)?;
            if let Err(err) = Self::harden_and_listen(fd.as_raw_fd(), &path) {
                let _ = std::fs::remove_file(&path);
                return Err(err);
            }
        }

        Ok(Self { fd, path, expected_peer_uid })
    }

    fn bind_path_raw(sock_fd: RawFd, path_bytes: &[u8]) -> io::Result<()> {
        // SAFETY: zero-initializing `sockaddr_un` before filling family and path bytes.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (dst, &src) in addr.sun_path.iter_mut().zip(path_bytes.iter()) {
            *dst = src as libc::c_char;
        }
        let addr_len =
            (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1) as libc::socklen_t;
        // SAFETY: `addr` is initialized for `addr_len` bytes.
        if unsafe { libc::bind(sock_fd, (&addr as *const libc::sockaddr_un).cast(), addr_len) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn harden_and_listen(sock_fd: RawFd, bound_path: &Path) -> io::Result<()> {
        let c_p = c_path(bound_path)?;
        // SAFETY: zero-initialized `stat` filled by `lstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::lstat(c_p.as_ptr(), &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `geteuid` is always safe to call.
        let my_uid = unsafe { libc::geteuid() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK || st.st_uid != my_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("bound socket {} failed ownership/type check", bound_path.display()),
            ));
        }
        // Restrict to 0600 BEFORE `listen()` so no peer can connect while broader bits exist.
        // SAFETY: `c_p` is NUL-terminated and verified to be a socket owned by `my_uid`.
        if unsafe { libc::chmod(c_p.as_ptr(), 0o600) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `sock_fd` is a bound AF_UNIX stream socket.
        if unsafe { libc::listen(sock_fd, 8) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[inline]
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Accepts one pending authorized client connection in non-blocking mode,
    /// rejecting and closing peers whose effective UID does not match `expected_peer_uid`.
    /// Returns `Ok(None)` if the backlog is empty (`EAGAIN` / `EWOULDBLOCK`).
    pub fn accept_nonblocking(&self) -> io::Result<Option<OwnedFd>> {
        loop {
            // SAFETY: null address/len pointers are valid for `accept`.
            let raw =
                unsafe { libc::accept(self.fd.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut()) };
            if raw < 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => return Ok(None),
                    _ => return Err(err),
                }
            }
            // SAFETY: `raw` is a newly accepted socket descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            set_cloexec(fd.as_raw_fd())?;
            set_nonblock(fd.as_raw_fd())?;
            set_nosigpipe(fd.as_raw_fd())?;
            if verify_peer_uid(fd.as_raw_fd(), self.expected_peer_uid).is_err() {
                drop(fd);
                continue;
            }
            return Ok(Some(fd));
        }
    }
}

impl Drop for UnixStreamListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os_poll::Poller;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn pipe_pair_coalesces_rapid_kicks_and_never_loses_wakeups() {
        let pipe = PipePair::new().unwrap();
        for _ in 0..1000 {
            pipe.kick();
        }
        // 1000 rapid kicks must write only a single wake byte to the pipe.
        let mut raw = [0u8; 64];
        // SAFETY: reading from valid non-blocking pipe read end.
        let n = unsafe { libc::read(pipe.read_fd(), raw.as_mut_ptr().cast(), raw.len()) };
        assert_eq!(n, 1, "1000 rapid kicks should coalesce to 1 byte in pipe, got {n}");
        assert!(pipe.drain());
        assert!(!pipe.drain());

        // Subsequent kick after drain writes a fresh byte immediately.
        pipe.kick();
        let n2 = unsafe { libc::read(pipe.read_fd(), raw.as_mut_ptr().cast(), raw.len()) };
        assert_eq!(n2, 1);
        assert!(pipe.drain());

        // Concurrent producer/consumer stress with blocking waits: zero lost wakeups.
        const TARGET: u64 = 5_000;
        let shared_pipe = Arc::new(PipePair::new().unwrap());
        let counter = Arc::new(AtomicU64::new(0));
        let p_pipe = Arc::clone(&shared_pipe);
        let p_cnt = Arc::clone(&counter);
        let producer = thread::spawn(move || {
            for i in 1..=TARGET {
                p_cnt.store(i, Ordering::Release);
                p_pipe.kick();
                if i % 64 == 0 {
                    thread::yield_now();
                }
            }
        });

        let kq = Poller::new().unwrap();
        kq.add_read(shared_pipe.read_fd(), 1).unwrap();

        let mut ev = [crate::os_poll::Event::default(); 4];
        let mut wakes = 0u64;
        loop {
            shared_pipe.drain();
            if counter.load(Ordering::Acquire) >= TARGET {
                break;
            }
            let n = kq.wait(&mut ev, None).unwrap();
            assert!(n >= 1);
            wakes += 1;
        }
        producer.join().unwrap();
        assert_eq!(counter.load(Ordering::Acquire), TARGET);
        assert!(wakes <= TARGET, "unexpected wake count {wakes}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn mkostemp_fallback_sets_cloexec_atomically_and_unlinks() {
        let dir = PathBuf::from(format!("/tmp/kb-mkostemp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = ShmRegion::create_anonymous_mkostemp(&dir, "test", KOSM_BUS_PAGE_SIZE as usize).unwrap();
        assert_ne!(unsafe { libc::fcntl(reg.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
