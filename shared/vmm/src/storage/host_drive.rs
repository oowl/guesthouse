// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The host's drives given to the guest, which the launcher opened and handed over.
//!
//! The confined VMM can't open a drive by its path, so it is given each one open: a whole drive as its
//! block device, opened `O_EXCL | O_DIRECT` so the host can't mount it meanwhile, and some of a drive's
//! partitions as a socket to the `guesthouse-partitions` that serves a disk made around them (see
//! [`super::nbd`]). A handed drive is the drive itself: it never gets a throwaway overlay, and a flush
//! always reaches it, whatever `--disk-cow` and `--disk-flush` say of the machine's own images.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::nbd::NbdBackend;
use super::sectors::{
    SectorIo, SectorLocks, SectorsHeld, around, check_sectors, read_bounced, read_in_parts, write_bounced,
    write_in_parts, write_zero_sectors,
};
use super::uring::positioned_rw_iov;
use super::{BlockBackend, check_range, checked_len, transfer};
use crate::machine::{HandedDrive, HandedDriveKind};

// `linux/fs.h` block device ioctls.
const BLKSSZGET: u32 = 0x1268;
const BLKDISCARD: u32 = 0x1277;
const BLKPBSZGET: u32 = 0x127b;
const BLKGETSIZE64: u32 = 0x8008_1272;

const SMALLEST_SECTOR: u32 = 512;
const LARGEST_SECTOR: u32 = 4096;
/// What the guest is told, whatever the drive has: QEMU's `ide-hd` has 512-byte sectors and no others, and
/// a table and filesystems written in those are only found at that size. The drive's own is said to be
/// the physical one, which guests keep their writes to where they can.
const GUEST_SECTOR: u32 = 512;

/// Takes over what the launcher left open at `fd` for a disk, for this process alone.
pub(super) fn take_handed(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: F_SETFD on a plain number reports EBADF if nothing is open there.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open, by the call above, and nothing else here owns it: the launcher left the number open
    // for one disk, and `MachineConfig::validate` made sure no other option names it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Takes over the drive the launcher left open at `handed.fd` for this process alone.
pub fn open_handed_drive(handed: HandedDrive, serial: String) -> io::Result<Arc<dyn BlockBackend>> {
    let fd = take_handed(handed.fd)?;
    Ok(match handed.kind {
        HandedDriveKind::Block => Arc::new(HostDriveBackend::adopt(fd, serial)?),
        HandedDriveKind::Nbd => Arc::new(NbdBackend::connect(fd.into(), serial)?),
    })
}

/// What the kernel says of a drive. It is asked before confinement, where these ioctls end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    capacity: u64,
    /// The least the drive reads or writes.
    sector: u32,
    physical: u32,
}

impl Geometry {
    fn of(file: &File) -> io::Result<Self> {
        let mut capacity = 0u64;
        let mut logical: libc::c_int = 0;
        let mut physical: libc::c_uint = 0;
        let fd = file.as_raw_fd();
        // SAFETY: each of these writes one number of the type it is given a live pointer to.
        let failed = unsafe {
            libc::ioctl(fd, BLKGETSIZE64 as libc::Ioctl, &raw mut capacity) < 0
                || libc::ioctl(fd, BLKSSZGET as libc::Ioctl, &raw mut logical) < 0
                || libc::ioctl(fd, BLKPBSZGET as libc::Ioctl, &raw mut physical) < 0
        };
        if failed {
            return Err(io::Error::last_os_error());
        }
        Self::checked(capacity, u32::try_from(logical).unwrap_or(0), physical)
    }

    fn checked(capacity: u64, sector: u32, physical: u32) -> io::Result<Self> {
        if !sector.is_power_of_two() || !(SMALLEST_SECTOR..=LARGEST_SECTOR).contains(&sector) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("the drive has {sector}-byte sectors, and a guest can be given 512 to 4096"),
            ));
        }
        // A partial last sector can't be addressed by anyone.
        let capacity = capacity - capacity % u64::from(sector);
        if capacity == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the drive is empty"));
        }
        // Only a hint to the guest, so one that makes no sense is not worth refusing the drive for.
        let physical = if physical.is_power_of_two() { physical.max(sector) } else { sector };
        Ok(Self { capacity, sector, physical })
    }
}

/// A whole drive of the host's, past the system's cache, as the guest has its own.
pub struct HostDriveBackend {
    file: File,
    geometry: Geometry,
    serial: String,
    /// The drive said it has no discard, so it isn't asked again.
    no_discard: AtomicBool,
    locks: SectorLocks,
}

impl HostDriveBackend {
    /// Takes the drive open at `fd`, which must be a block device opened to read and write.
    pub fn adopt(fd: OwnedFd, serial: String) -> io::Result<Self> {
        let file = File::from(fd);
        if !file.metadata()?.file_type().is_block_device() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the handed drive is no block device"));
        }
        // SAFETY: F_GETFL takes no pointer, and `file` is open.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // The guest has a cache of its own, and only past the host's is a write on the drive when it ends.
        if flags & libc::O_ACCMODE != libc::O_RDWR || flags & libc::O_DIRECT == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the handed drive is not open to read and write past the cache",
            ));
        }
        let geometry = Geometry::of(&file)?;
        Ok(Self::with_geometry(file, geometry, serial))
    }

    fn with_geometry(file: File, geometry: Geometry, serial: String) -> Self {
        Self { file, geometry, serial, no_discard: AtomicBool::new(false), locks: SectorLocks::default() }
    }

    /// Whether the kernel can be expected to take these spans as they are. One it refuses anyway, for a
    /// DMA alignment above the sector size, is bounced after all.
    fn fits_direct<P>(&self, spans: &[(P, usize)], address: impl Fn(&P) -> usize) -> bool {
        let sector = self.geometry.sector as usize;
        spans.iter().all(|(pointer, len)| (address(pointer) | len).is_multiple_of(sector))
    }

    /// Whether a range is whole sectors of the drive's.
    fn is_whole(&self, offset: u64, len: u64) -> bool {
        (offset | len).is_multiple_of(u64::from(self.geometry.sector))
    }

    /// The sectors a write touches. On a drive with the guest's own sectors no write has to read first,
    /// and nothing is waited for.
    fn hold(&self, offset: u64, len: u64) -> Option<SectorsHeld<'_>> {
        let sector = u64::from(self.geometry.sector);
        if self.geometry.sector == GUEST_SECTOR || len == 0 {
            return None;
        }
        let (start, end) = around(sector, offset, len);
        Some(self.locks.hold(start, end, !self.is_whole(offset, len)))
    }

    /// Less than two of the drive's sectors, which the caller holds.
    fn zero_part(&self, offset: u64, len: u64) -> io::Result<()> {
        const ZEROS: [u8; 2 * LARGEST_SECTOR as usize] = [0; 2 * LARGEST_SECTOR as usize];
        // SAFETY: the span is within `ZEROS`, as `len` is below two sectors.
        unsafe { write_in_parts(self, self.geometry.sector, offset, &[(ZEROS.as_ptr(), len as usize)], len) }
    }

    /// Whole sectors of the drive's.
    fn zero_sectors(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        let keep = libc::FALLOC_FL_KEEP_SIZE;
        if unmap && self.fallocate(libc::FALLOC_FL_PUNCH_HOLE | keep, offset, len)? {
            return Ok(());
        }
        if self.fallocate(libc::FALLOC_FL_ZERO_RANGE | keep, offset, len)? {
            return Ok(());
        }
        write_zero_sectors(self, offset, len)
    }

    /// `false` if this drive can't do `mode`.
    fn fallocate(&self, mode: libc::c_int, offset: u64, len: u64) -> io::Result<bool> {
        let past_end = |_| io::Error::new(io::ErrorKind::InvalidInput, "offset past what the system takes");
        let from = libc::off_t::try_from(offset).map_err(past_end)?;
        let count = libc::off_t::try_from(len).map_err(past_end)?;
        loop {
            // SAFETY: no pointers, and `self.file` is open.
            if unsafe { libc::fallocate(self.file.as_raw_fd(), mode, from, count) } == 0 {
                return Ok(true);
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::ENODEV) => return Ok(false),
                _ => return Err(error),
            }
        }
    }
}

impl SectorIo for HostDriveBackend {
    fn read_sectors(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(buffer, offset)
    }

    fn write_sectors(&self, offset: u64, buffer: &[u8]) -> io::Result<()> {
        self.file.write_all_at(buffer, offset)
    }
}

impl BlockBackend for HostDriveBackend {
    fn capacity_bytes(&self) -> u64 {
        self.geometry.capacity
    }

    fn logical_block_size(&self) -> u32 {
        GUEST_SECTOR
    }

    fn physical_block_size(&self) -> u32 {
        self.geometry.physical
    }

    fn discard_granularity(&self) -> u32 {
        self.geometry.physical
    }

    fn writeback(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        false
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        let total = checked_len(self.geometry.capacity, offset, slices)?;
        check_sectors(GUEST_SECTOR, offset, total)?;
        if total == 0 {
            return Ok(());
        }
        if !self.is_whole(offset, total) {
            // SAFETY: the caller's spans are writable, and `total` is their length.
            return unsafe { read_in_parts(self, self.geometry.sector, offset, slices, total) };
        }
        if self.fits_direct(slices, |pointer| pointer.addr()) {
            let direct = transfer(
                offset,
                slices,
                |pointer| pointer,
                false,
                // SAFETY: the caller's spans are writable, and `self.file` is open.
                |at, iovs| unsafe { positioned_rw_iov(self.file.as_raw_fd(), at, iovs, false) },
            );
            if !direct.as_ref().is_err_and(|error| error.raw_os_error() == Some(libc::EINVAL)) {
                return direct;
            }
        }
        // SAFETY: the caller's spans are writable.
        unsafe { read_bounced(self, offset, slices, total) }
    }

    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        let total = checked_len(self.geometry.capacity, offset, slices)?;
        check_sectors(GUEST_SECTOR, offset, total)?;
        // Holds no sector below, so it must not get as far as reading one and writing it back.
        if total == 0 {
            return Ok(());
        }
        let _held = self.hold(offset, total);
        if !self.is_whole(offset, total) {
            // SAFETY: the caller's spans are readable, and `total` is their length.
            return unsafe { write_in_parts(self, self.geometry.sector, offset, slices, total) };
        }
        if self.fits_direct(slices, |pointer| pointer.addr()) {
            let direct = transfer(
                offset,
                slices,
                |pointer: *const u8| pointer.cast_mut(),
                true,
                // SAFETY: the caller's spans are readable, a write only reads them, and the file is open.
                |at, iovs| unsafe { positioned_rw_iov(self.file.as_raw_fd(), at, iovs, true) },
            );
            if !direct.as_ref().is_err_and(|error| error.raw_os_error() == Some(libc::EINVAL)) {
                return direct;
            }
        }
        // SAFETY: the caller's spans are readable.
        unsafe { write_bounced(self, offset, slices, total) }
    }

    /// Nothing is in the host's cache, so this is for the drive's own.
    fn flush(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// The drive's own discard, as QEMU's `discard=unmap` has it. Punching a hole would need no ioctl,
    /// but promises zeros: the kernel refuses that on many SSDs that do trim, and has a hard disk write
    /// them all out.
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        check_range(self.geometry.capacity, offset, len)?;
        // A part of a sector stays: it is only advice, and the rest of the sector is someone's.
        let sector = u64::from(self.geometry.sector);
        let start = offset.next_multiple_of(sector);
        let end = (offset + len) & !(sector - 1);
        if start >= end || self.no_discard.load(Ordering::Relaxed) {
            return Ok(());
        }
        let _held = self.hold(start, end - start);
        let range = [start, end - start];
        loop {
            // SAFETY: BLKDISCARD reads two u64 at the pointer, and `range` lives through the call.
            if unsafe { libc::ioctl(self.file.as_raw_fd(), BLKDISCARD as libc::Ioctl, range.as_ptr()) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS) => {
                    // Discard is only advice, and a drive without it does the rest as well.
                    self.no_discard.store(true, Ordering::Relaxed);
                    return Ok(());
                }
                _ => return Err(error),
            }
        }
    }

    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        check_range(self.geometry.capacity, offset, len)?;
        check_sectors(GUEST_SECTOR, offset, len)?;
        if len == 0 {
            return Ok(());
        }
        let _held = self.hold(offset, len);
        let sector = u64::from(self.geometry.sector);
        let end = offset + len;
        let whole = (offset.next_multiple_of(sector), end - end % sector);
        if whole.0 >= whole.1 {
            return self.zero_part(offset, len);
        }
        if offset < whole.0 {
            self.zero_part(offset, whole.0 - offset)?;
        }
        self.zero_sectors(whole.0, whole.1 - whole.0, unmap)?;
        if whole.1 < end {
            self.zero_part(whole.1, end - whole.1)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::sectors::{BOUNCE_BYTES, Bounce};
    use super::*;
    use std::fs::OpenOptions;
    use std::os::fd::IntoRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    const CAPACITY: u64 = 4 << 20;

    /// A file that stands in for the drive, open past the cache where this filesystem has that.
    fn stand_in(logical: u32) -> (tempfile::TempDir, HostDriveBackend) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("drive");
        File::create(&path).unwrap().set_len(CAPACITY).unwrap();
        let open = |flags| OpenOptions::new().read(true).write(true).custom_flags(flags).open(&path);
        let file = open(libc::O_DIRECT).or_else(|_| open(0)).unwrap();
        let geometry = Geometry::checked(CAPACITY, logical, 4096).unwrap();
        (folder, HostDriveBackend::with_geometry(file, geometry, "gh0".into()))
    }

    /// The one thing no stand-in shows: a block device, as the app opens it. It is a file's, and never a
    /// drive's: `cargo test -p guesthouse-vmm --lib loop_device -- --ignored --test-threads=1`, as root.
    #[test]
    #[ignore = "needs root and loop devices"]
    fn a_loop_device_is_held_read_written_zeroed_and_discarded_in_its_own_sectors() {
        use std::process::Command;
        struct Loop(String);
        impl Drop for Loop {
            fn drop(&mut self) {
                let _ = Command::new("losetup").args(["--detach", &self.0]).status();
            }
        }
        for sector in [512u32, 4096] {
            let folder = tempfile::tempdir().unwrap();
            let image = folder.path().join("image");
            File::create(&image).unwrap().set_len(CAPACITY).unwrap();
            let size = sector.to_string();
            let made = Command::new("losetup")
                .args(["--find", "--show", "--sector-size", &size])
                .arg(&image)
                .output()
                .unwrap();
            assert!(made.status.success(), "losetup: {}", String::from_utf8_lossy(&made.stderr));
            let device = Loop(String::from_utf8(made.stdout).unwrap().trim().to_owned());
            let open = |flags| OpenOptions::new().read(true).write(true).custom_flags(flags).open(&device.0);

            // Through the cache it is refused.
            let handed = |file: File| HandedDrive { fd: file.into_raw_fd(), kind: HandedDriveKind::Block };
            assert!(open_handed_drive(handed(open(libc::O_EXCL).unwrap()), "gh0".into()).is_err());

            let file = open(libc::O_EXCL | libc::O_DIRECT).unwrap();
            let drive = HostDriveBackend::adopt(OwnedFd::from(file), "gh0".into()).unwrap();
            assert_eq!((drive.capacity_bytes(), drive.geometry.sector), (CAPACITY, sector));
            assert_eq!(open(libc::O_EXCL).unwrap_err().raw_os_error(), Some(libc::EBUSY));

            // From an odd address, so that it goes through the bounce buffer, and back the same way.
            let bytes: Vec<u8> = (0..65_537usize).map(|at| (at % 251) as u8 | 1).collect();
            // SAFETY: the span is all of `bytes` but the first.
            unsafe { drive.writev(0, &[(bytes[1..].as_ptr(), 65_536)]) }.unwrap();
            drive.write_zeroes(4096, 4096, false).unwrap();
            drive.write_zeroes(12_288, 4096, true).unwrap();
            drive.discard(16_384, 8192).unwrap();
            assert!(!drive.no_discard.load(Ordering::Relaxed), "a loop device discards");
            drive.flush().unwrap();
            let mut back = vec![0u8; 65_537];
            // SAFETY: the span is all of `back` but the first.
            unsafe { drive.readv(0, &mut [(back[1..].as_mut_ptr(), 65_536)]) }.unwrap();
            for (at, byte) in back[1..].iter().enumerate() {
                // Discarded blocks of a loop device are holes in its file.
                let zero = matches!(at, 4096..8192 | 12_288..24_576);
                assert_eq!(*byte, if zero { 0 } else { bytes[1 + at] }, "{sector}-byte sectors, byte {at}");
            }
            // A part of one of the drive's sectors, which the drive itself refuses.
            let part = [0x77u8; 512];
            // SAFETY: the span is all of `part`.
            unsafe { drive.writev(512, &[(part.as_ptr(), 512)]) }.unwrap();
            // SAFETY: the span is the first 4096 bytes of `back`.
            unsafe { drive.readv(0, &mut [(back.as_mut_ptr(), 4096)]) }.unwrap();
            assert!(back[..512] == bytes[1..513] && back[1024..4096] == bytes[1025..4097]);
            assert_eq!(back[512..1024], part);
            let mut sector_less = [0u8; 256];
            // SAFETY: refused before a byte is touched.
            assert!(unsafe { drive.readv(0, &mut [(sector_less.as_mut_ptr(), 256)]) }.is_err());
            drop(drive);
            assert!(open(libc::O_EXCL).is_ok(), "it is let go");
        }
    }

    #[test]
    fn a_drive_s_sectors_are_checked_and_its_size_is_whole_sectors() {
        let geometry = Geometry::checked(10_000, 4096, 512).unwrap();
        assert_eq!(geometry, Geometry { capacity: 8192, sector: 4096, physical: 4096 });
        assert_eq!(Geometry::checked(1 << 30, 512, 4096).unwrap().physical, 4096);
        assert_eq!(Geometry::checked(1 << 30, 512, 0).unwrap().physical, 512);
        for bad in [0, 256, 520, 8192] {
            assert!(Geometry::checked(1 << 30, bad, 4096).is_err(), "{bad}");
        }
        assert!(Geometry::checked(4095, 4096, 4096).is_err());
    }

    #[test]
    fn only_a_block_device_is_adopted_and_a_number_with_nothing_open_is_refused() {
        let file = tempfile::tempfile().unwrap();
        let handed = HandedDrive { fd: file.into_raw_fd(), kind: HandedDriveKind::Block };
        let error = open_handed_drive(handed, "gh0".into()).err().unwrap();
        assert!(error.to_string().contains("no block device"), "{error}");
        let nothing = HandedDrive { fd: 1 << 20, kind: HandedDriveKind::Block };
        let error = open_handed_drive(nothing, "gh0".into()).err().unwrap();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    fn memory_the_drive_cannot_take_is_bounced_and_every_byte_lands_in_its_place() {
        for sector in [512u32, 4096] {
            let (_folder, drive) = stand_in(sector);
            assert_eq!((drive.logical_block_size(), drive.physical_block_size()), (512, 4096));
            // More than one bounce buffer, in odd pieces at odd addresses.
            let total = BOUNCE_BYTES + 3 * sector as usize;
            let bytes: Vec<u8> = (0..total).map(|at| (at * 7 + at / 251) as u8).collect();
            let cuts = [0, 1, 1, 513, 4099, BOUNCE_BYTES - 5, total];
            let out: Vec<(*const u8, usize)> =
                cuts.windows(2).map(|cut| (bytes[cut[0]..cut[1]].as_ptr(), cut[1] - cut[0])).collect();
            let offset = 8 * u64::from(sector);
            // SAFETY: the spans are pieces of `bytes`, which outlives the call.
            unsafe { drive.writev(offset, &out) }.unwrap();
            drive.flush().unwrap();

            let mut back = vec![0u8; total];
            let base = back.as_mut_ptr();
            let mut into: Vec<(*mut u8, usize)> = cuts
                .windows(2)
                // SAFETY: each cut is within `back`.
                .map(|cut| (unsafe { base.add(cut[0]) }, cut[1] - cut[0]))
                .collect();
            // SAFETY: the spans are disjoint pieces of `back`.
            unsafe { drive.readv(offset, &mut into) }.unwrap();
            assert!(back == bytes, "{sector}-byte sectors");
        }
    }

    #[test]
    fn aligned_memory_goes_straight_and_what_no_guest_may_ask_is_refused() {
        let (_folder, drive) = stand_in(4096);
        let mut bounce = Bounce::new(8192);
        bounce.first(8192).fill(0x5a);
        let span = bounce.first(8192);
        assert!(drive.fits_direct(&[(span.as_ptr(), 8192)], |pointer| pointer.addr()));
        // SAFETY: the span is live and readable.
        unsafe { drive.writev(4096, &[(span.as_ptr(), 8192)]) }.unwrap();
        let mut back = [0u8; 4096];
        // SAFETY: the span is live and writable.
        unsafe { drive.readv(8192, &mut [(back.as_mut_ptr(), 4096)]) }.unwrap();
        assert_eq!(back, [0x5a; 4096]);

        for (offset, len) in [(100, 512), (0, 100), (CAPACITY, 512), (CAPACITY - 512, 1024)] {
            // SAFETY: refused before a byte is touched, and the span is live.
            assert!(unsafe { drive.writev(offset, &[(span.as_ptr(), len)]) }.is_err(), "{offset} {len}");
        }
    }

    #[test]
    fn parts_of_a_sector_written_at_once_all_stay_and_zeros_and_discard_keep_to_their_own() {
        let (_folder, drive) = stand_in(4096);
        let ones = vec![1u8; 32_768];
        // SAFETY: the span is all of `ones`.
        unsafe { drive.writev(0, &[(ones.as_ptr(), ones.len())]) }.unwrap();
        // Sixteen writers in two of the drive's sectors, eight in each.
        std::thread::scope(|scope| {
            for part in 0..16u64 {
                let drive = &drive;
                scope.spawn(move || {
                    for round in 0..40u8 {
                        let bytes = [round.wrapping_mul(16) + part as u8; 512];
                        // SAFETY: the span is all of `bytes`.
                        unsafe { drive.writev(part * 512, &[(bytes.as_ptr(), 512)]) }.unwrap();
                    }
                });
            }
        });
        let mut back = vec![0u8; 32_768];
        // SAFETY: the span is all of `back`.
        unsafe { drive.readv(0, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
        for part in 0..16 {
            let wanted = 39u8.wrapping_mul(16) + part as u8;
            assert!(back[part * 512..][..512].iter().all(|byte| *byte == wanted), "part {part}");
        }
        assert!(back[8192..].iter().all(|byte| *byte == 1));

        // Within one sector, over an edge, and over whole ones with a part at each end.
        for (offset, len) in [(8704u64, 512u64), (15_872, 1024), (17_408, 11_776)] {
            drive.write_zeroes(offset, len, true).unwrap();
            // SAFETY: the span is all of `back`.
            unsafe { drive.readv(0, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
            let zeroed = offset as usize..(offset + len) as usize;
            assert!(back[zeroed.clone()].iter().all(|byte| *byte == 0), "{offset} {len}");
            assert_eq!((back[zeroed.start - 1], back[zeroed.end]), (1, 1), "{offset} {len}");
        }
        // Less than a sector is no discard at all, and would be the neighbours' loss.
        drive.discard(30_208, 1024).unwrap();
        assert!(!drive.no_discard.load(Ordering::Relaxed));
    }

    #[test]
    fn a_transfer_of_no_bytes_touches_no_sector() {
        let (_folder, mut drive) = stand_in(4096);
        // Any I/O would fail on this file, whichever sector it is for.
        drive.file = OpenOptions::new().write(true).open("/dev/full").unwrap();
        let mut byte = 0u8;
        for offset in [0, 512, 4096, CAPACITY - 512, CAPACITY] {
            // SAFETY: the spans are empty.
            unsafe {
                drive.writev(offset, &[(&raw const byte, 0)]).unwrap();
                drive.writev(offset, &[]).unwrap();
                drive.readv(offset, &mut [(&raw mut byte, 0)]).unwrap();
            }
        }
        let part = [0u8; 512];
        // SAFETY: the span is all of `part`.
        assert!(unsafe { drive.writev(512, &[(part.as_ptr(), 512)]) }.is_err());
    }

    #[test]
    fn zeros_are_written_and_a_drive_with_no_discard_is_asked_only_once() {
        let (_folder, drive) = stand_in(512);
        let ones = vec![1u8; 16384];
        // SAFETY: the span is live and readable.
        unsafe { drive.writev(0, &[(ones.as_ptr(), ones.len())]) }.unwrap();
        drive.write_zeroes(512, 1024, false).unwrap();
        drive.write_zeroes(4096, 4096, true).unwrap();
        assert!(drive.write_zeroes(100, 512, false).is_err());
        let mut back = vec![9u8; 16384];
        // SAFETY: the span is live and writable.
        unsafe { drive.readv(0, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
        for (at, byte) in back.iter().enumerate() {
            let zero = (512..1536).contains(&at) || (4096..8192).contains(&at);
            assert_eq!(*byte, u8::from(!zero), "byte {at}");
        }
        // A file has no such ioctl, as a drive may have no trim: neither is the guest's problem.
        drive.discard(0, 4096).unwrap();
        assert!(drive.no_discard.load(Ordering::Relaxed));
        assert!(drive.discard(CAPACITY, 512).is_err());
    }
}
