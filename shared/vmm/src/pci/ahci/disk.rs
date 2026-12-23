// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A SATA disk on an AHCI port: the ATA commands that `storahci`, Linux' `ahci` and EDK2 give one.
//!
//! What moves data, flushes or discards runs on the controller's worker, one command at a time in the
//! order of the slots, so a write that a reset of the port cancelled is over before a later one starts.
//! There is no native command queuing, which the controller and the disk both say.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::media::{OwnedPrdt, PrdtError, PrdtWriter};
use super::port::{AhciPort, fail_host_bus, write_prdbc};
use super::regs::*;
use super::worker::JobMemory;
use crate::mem::GuestMemory;
use crate::storage::BlockBackend;

/// ATA's logical sector. Every image is served in these.
const SECTOR: u64 = 512;
/// The most a command moves: a sector count of zero in a 48-bit command.
const MOST_SECTORS: u64 = 65_536;
const MOST_SECTORS_28: u64 = 256;
const MOST_LBA28: u64 = (1 << 28) - 1;
/// What a guest may put in one READ or WRITE MULTIPLE block.
const MULTIPLE: u8 = 16;
/// The ranges to discard come in blocks of 64 entries, and this many blocks are taken at once.
const TRIM_BLOCKS: u16 = 8;
const TRIM_ENTRY: usize = 8;

const CMD_DATA_SET_MANAGEMENT: u8 = 0x06;
const CMD_READ_SECTORS: u8 = 0x20;
const CMD_READ_SECTORS_EXT: u8 = 0x24;
const CMD_READ_DMA_EXT: u8 = 0x25;
const CMD_READ_MULTIPLE_EXT: u8 = 0x29;
const CMD_WRITE_SECTORS: u8 = 0x30;
const CMD_WRITE_SECTORS_EXT: u8 = 0x34;
const CMD_WRITE_DMA_EXT: u8 = 0x35;
const CMD_WRITE_MULTIPLE_EXT: u8 = 0x39;
const CMD_WRITE_DMA_FUA_EXT: u8 = 0x3d;
const CMD_READ_VERIFY: u8 = 0x40;
const CMD_READ_VERIFY_EXT: u8 = 0x42;
const CMD_READ_MULTIPLE: u8 = 0xc4;
const CMD_WRITE_MULTIPLE: u8 = 0xc5;
const CMD_SET_MULTIPLE: u8 = 0xc6;
const CMD_READ_DMA: u8 = 0xc8;
const CMD_WRITE_DMA: u8 = 0xca;
const CMD_WRITE_MULTIPLE_FUA_EXT: u8 = 0xce;
const CMD_STANDBY: u8 = 0xe2;
const CMD_IDLE: u8 = 0xe3;
const CMD_SLEEP: u8 = 0xe6;

const FEATURE_WRITE_CACHE_ON: u8 = 0x02;
const FEATURE_TRANSFER_MODE: u8 = 0x03;
const FEATURE_READ_AHEAD_OFF: u8 = 0x55;
const FEATURE_WRITE_CACHE_OFF: u8 = 0x82;
const FEATURE_READ_AHEAD_ON: u8 = 0xaa;
const FEATURE_TRIM: u8 = 0x01;

/// The sector could not be read, or was not found.
const ERR_UNCORRECTABLE: u8 = 0x40;
const ERR_NOT_FOUND: u8 = 0x10;

const GOOD: u8 = ATA_STAT_DRDY | ATA_STAT_DSC;

/// The disk behind a port.
pub(super) struct AtaDisk {
    backend: Arc<dyn BlockBackend>,
    write_cache: bool,
    multiple: u8,
    counts: Arc<Counts>,
}

/// Bytes the guest has read and written since the machine started.
#[derive(Default)]
struct Counts {
    read: AtomicU64,
    written: AtomicU64,
}

/// What a command does on the worker.
pub(super) struct DiskJob {
    backend: Arc<dyn BlockBackend>,
    counts: Arc<Counts>,
    work: DiskWork,
    /// The guest is told of a read that comes sector by sector in a FIS of its own.
    pio_in: bool,
}

enum DiskWork {
    Read { offset: u64, len: u64 },
    Write { offset: u64, len: u64, through: bool },
    Flush,
    Trim { len: usize },
}

/// Why a command failed, as the disk or the controller says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiskError {
    Disk(u8),
    HostBus,
}

impl From<PrdtError> for DiskError {
    fn from(_: PrdtError) -> Self {
        Self::HostBus
    }
}

/// The registers of a command that names sectors.
struct Sectors {
    lba: u64,
    count: u64,
}

impl Sectors {
    fn of(cfis: &[u8; 20], ext: bool) -> Self {
        let byte = |at: usize| u64::from(cfis[at]);
        let low = byte(4) | (byte(5) << 8) | (byte(6) << 16);
        if ext {
            let lba = low | (byte(8) << 24) | (byte(9) << 32) | (byte(10) << 40);
            let count = byte(12) | (byte(13) << 8);
            Self { lba, count: if count == 0 { MOST_SECTORS } else { count } }
        } else {
            let count = byte(12);
            Self {
                lba: low | ((byte(7) & 0x0f) << 24),
                count: if count == 0 { MOST_SECTORS_28 } else { count },
            }
        }
    }
}

impl AtaDisk {
    pub(super) fn new(backend: Arc<dyn BlockBackend>) -> io::Result<Self> {
        if u64::from(backend.logical_block_size()) != SECTOR || backend.capacity_bytes() < SECTOR {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a SATA disk has sectors of 512 bytes, and at least one",
            ));
        }
        Ok(Self { backend, write_cache: true, multiple: MULTIPLE, counts: Arc::default() })
    }

    fn sectors(&self) -> u64 {
        self.backend.capacity_bytes() / SECTOR
    }

    /// A reset of the machine or the controller is one of the disk's power too.
    pub(super) fn reset(&mut self) {
        self.write_cache = true;
        self.multiple = MULTIPLE;
    }

    pub(super) fn backend(&self) -> Arc<dyn BlockBackend> {
        Arc::clone(&self.backend)
    }

    /// Bytes read and written by the guest.
    pub(super) fn moved(&self) -> (u64, u64) {
        (self.counts.read.load(Ordering::Relaxed), self.counts.written.load(Ordering::Relaxed))
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn count(&self, read: u64, written: u64) {
        self.counts.read.fetch_add(read, Ordering::Relaxed);
        self.counts.written.fetch_add(written, Ordering::Relaxed);
    }

    fn job(&self, work: DiskWork, pio_in: bool) -> Started {
        let (backend, counts) = (Arc::clone(&self.backend), Arc::clone(&self.counts));
        Started::Later(DiskJob { backend, counts, work, pio_in })
    }

    /// The byte range of a command's sectors, if the disk has them and the guest gave memory for them.
    fn range(&self, sectors: &Sectors, room: Option<usize>) -> Result<(u64, u64), DiskError> {
        let end = sectors.lba.checked_add(sectors.count).filter(|end| *end <= self.sectors());
        if end.is_none() {
            return Err(DiskError::Disk(ERR_NOT_FOUND));
        }
        let len = sectors.count * SECTOR;
        if room.is_some_and(|room| (room as u64) < len) {
            return Err(DiskError::HostBus);
        }
        Ok((sectors.lba * SECTOR, len))
    }

    fn start(&mut self, cfis: &[u8; 20], prdt: &mut PrdtWriter<'_>) -> Result<Started, DiskError> {
        let abort = Err(DiskError::Disk(ATA_ERR_ABRT));
        let command = cfis[2];
        let ext = matches!(
            command,
            CMD_READ_SECTORS_EXT
                | CMD_READ_DMA_EXT
                | CMD_READ_MULTIPLE_EXT
                | CMD_WRITE_SECTORS_EXT
                | CMD_WRITE_DMA_EXT
                | CMD_WRITE_MULTIPLE_EXT
                | CMD_WRITE_DMA_FUA_EXT
                | CMD_WRITE_MULTIPLE_FUA_EXT
                | CMD_READ_VERIFY_EXT
        );
        let sectors = Sectors::of(cfis, ext);
        match command {
            ATA_CMD_IDENTIFY => {
                let page = self.identify();
                if prdt.write(&page)? < page.len() {
                    return Err(DiskError::HostBus);
                }
                Ok(Started::PioIn)
            }
            CMD_READ_SECTORS
            | CMD_READ_SECTORS_EXT
            | CMD_READ_MULTIPLE
            | CMD_READ_MULTIPLE_EXT
            | CMD_READ_DMA
            | CMD_READ_DMA_EXT => {
                let (offset, len) = self.range(&sectors, Some(prdt.total_capacity()))?;
                let pio = !matches!(command, CMD_READ_DMA | CMD_READ_DMA_EXT);
                Ok(self.job(DiskWork::Read { offset, len }, pio))
            }
            CMD_WRITE_SECTORS
            | CMD_WRITE_SECTORS_EXT
            | CMD_WRITE_MULTIPLE
            | CMD_WRITE_MULTIPLE_EXT
            | CMD_WRITE_MULTIPLE_FUA_EXT
            | CMD_WRITE_DMA
            | CMD_WRITE_DMA_EXT
            | CMD_WRITE_DMA_FUA_EXT => {
                if self.backend.read_only() {
                    return abort;
                }
                let (offset, len) = self.range(&sectors, Some(prdt.total_capacity()))?;
                let asked = matches!(command, CMD_WRITE_DMA_FUA_EXT | CMD_WRITE_MULTIPLE_FUA_EXT);
                let through = asked || !self.write_cache;
                Ok(self.job(DiskWork::Write { offset, len, through }, false))
            }
            CMD_READ_VERIFY | CMD_READ_VERIFY_EXT => {
                self.range(&sectors, None)?;
                Ok(Started::Done(0))
            }
            ATA_CMD_FLUSH_CACHE | ATA_CMD_FLUSH_CACHE_EXT => Ok(self.job(DiskWork::Flush, false)),
            CMD_DATA_SET_MANAGEMENT => {
                let blocks = u16::from_le_bytes([cfis[12], cfis[13]]);
                if cfis[3] != FEATURE_TRIM || blocks > TRIM_BLOCKS || self.backend.read_only() {
                    return abort;
                }
                let len = usize::from(blocks) * SECTOR as usize;
                if prdt.total_capacity() < len {
                    return Err(DiskError::HostBus);
                }
                Ok(self.job(DiskWork::Trim { len }, false))
            }
            ATA_CMD_SET_FEATURES => {
                match cfis[3] {
                    FEATURE_WRITE_CACHE_ON => self.write_cache = true,
                    FEATURE_WRITE_CACHE_OFF => {
                        // What the cache holds is on the disk before the guest goes on without one.
                        self.write_cache = false;
                        return Ok(self.job(DiskWork::Flush, false));
                    }
                    FEATURE_TRANSFER_MODE | FEATURE_READ_AHEAD_ON | FEATURE_READ_AHEAD_OFF => {}
                    _ => return abort,
                }
                Ok(Started::Done(0))
            }
            CMD_SET_MULTIPLE => {
                let count = cfis[12];
                if count > MULTIPLE || !(count == 0 || count.is_power_of_two()) {
                    return abort;
                }
                self.multiple = count;
                Ok(Started::Done(0))
            }
            ATA_CMD_STANDBY_IMMEDIATE | CMD_STANDBY | CMD_SLEEP => Ok(self.job(DiskWork::Flush, false)),
            ATA_CMD_IDLE_IMMEDIATE | CMD_IDLE => Ok(Started::Done(0)),
            // Active or idle.
            ATA_CMD_CHECK_POWER_MODE => Ok(Started::Done(0xff)),
            _ => abort,
        }
    }

    /// The answer to IDENTIFY DEVICE. The numbers of the words are the standard's (ATA8-ACS, table 22).
    fn identify(&self) -> [u8; 512] {
        let mut w = [0u16; 256];
        let sectors = self.sectors();
        w[0] = 0x0040; // A fixed ATA device.
        // The geometry programs from before LBA ask for.
        let cylinders = (sectors / (16 * 63)).min(16_383) as u16;
        (w[1], w[3], w[6]) = (cylinders, 16, 63);
        put_ata_string(&mut w, 10, 10, self.backend.serial().as_bytes());
        put_ata_string(&mut w, 23, 4, b"1.0");
        put_ata_string(&mut w, 27, 20, b"Guesthouse SATA Disk");
        w[47] = 0x8000 | u16::from(MULTIPLE);
        w[49] = 0x0f00; // DMA, LBA, IORDY and that it can be switched off.
        w[50] = 0x4000;
        w[53] = 0x0006;
        w[59] = if self.multiple == 0 { 0 } else { 0x0100 | u16::from(self.multiple) };
        let sectors_28 = sectors.min(MOST_LBA28) as u32;
        (w[60], w[61]) = (sectors_28 as u16, (sectors_28 >> 16) as u16);
        w[63] = 0x0007;
        w[64] = 0x0003;
        w[65..=68].fill(120);
        // A sector that was discarded reads the same each time.
        w[69] = 0x4000;
        w[76] = 0x000e; // SATA generations 1 to 3, and no command queuing.
        w[80] = 0x01f0; // ATA/ATAPI-4 to ATA8-ACS.
        w[82] = 0x0060; // A write cache and read-ahead.
        w[83] = 0x7400; // FLUSH CACHE, FLUSH CACHE EXT and 48-bit addresses.
        w[84] = 0x4040; // The writes that go through the cache.
        w[85] = if self.write_cache { 0x0060 } else { 0x0040 };
        w[86] = 0x3400;
        w[87] = 0x4040;
        w[88] = 0x407f; // UDMA modes up to 6, and that one on.
        for (at, word) in w[100..104].iter_mut().enumerate() {
            *word = (sectors >> (16 * at)) as u16;
        }
        w[105] = TRIM_BLOCKS;
        let per_physical = (u64::from(self.backend.physical_block_size()) / SECTOR).max(1);
        w[106] = 0x4000;
        if per_physical > 1 {
            w[106] |= 0x2000 | per_physical.ilog2() as u16;
        }
        w[169] = 0x0001; // DATA SET MANAGEMENT can discard.
        w[217] = 0x0001; // Nothing in it turns.
        w[222] = 0x101f;
        identify_page(&w)
    }
}

enum Started {
    /// Done, with this in the count register.
    Done(u8),
    /// Done, and the data is in the guest's memory.
    PioIn,
    /// On the worker.
    Later(DiskJob),
}

/// Runs the command in `cfis` on the disk of `port`.
pub(super) fn execute(
    port: &mut AhciPort,
    mem: &GuestMemory,
    hdr_gpa: u64,
    cfis: &[u8; 20],
    prdt: &mut PrdtWriter<'_>,
) -> Option<DiskJob> {
    let disk = port.disk.as_mut()?;
    match disk.start(cfis, prdt) {
        Ok(Started::Later(job)) => {
            port.tfd = (port.tfd & !0xff) | u32::from(ATA_STAT_BSY | ATA_STAT_DRDY);
            return Some(job);
        }
        Ok(Started::Done(count)) => succeed(port, mem, hdr_gpa, 0, false, count),
        Ok(Started::PioIn) => succeed(port, mem, hdr_gpa, prdt.bytes_written(), true, 0),
        Err(error) => fail(port, mem, hdr_gpa, 0, error),
    }
    None
}

fn succeed(port: &mut AhciPort, mem: &GuestMemory, hdr_gpa: u64, moved: usize, pio_in: bool, count: u8) {
    write_prdbc(mem, hdr_gpa, moved as u32);
    port.tfd = PXTFD_READY;
    port.is |= PXIS_DHRS;
    if pio_in {
        let last = moved.min(SECTOR as usize) as u16;
        let pio = build_pio_setup_fis(true, GOOD | ATA_STAT_DRQ, 0, GOOD, last, 0);
        port.write_rx_fis(mem, RX_FIS_PIO_SETUP_OFF, &pio);
        port.is |= PXIS_PSS;
    }
    let d2h = build_d2h_fis(true, GOOD, 0, 0, 0, 0, 0, count);
    port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
}

fn fail(port: &mut AhciPort, mem: &GuestMemory, hdr_gpa: u64, moved: usize, error: DiskError) {
    write_prdbc(mem, hdr_gpa, moved as u32);
    let DiskError::Disk(error) = error else {
        fail_host_bus(port, mem, PXIS_HBDS);
        return;
    };
    let status = GOOD | ATA_STAT_ERR;
    port.tfd = (u32::from(error) << 8) | u32::from(status);
    let d2h = build_d2h_fis(true, status, error, 0, 0, 0, 0, 0);
    port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
    port.is |= PXIS_DHRS | PXIS_TFES;
    port.halt_disk();
}

/// Tells the guest how a job on the worker ended.
pub(super) fn complete(
    port: &mut AhciPort,
    mem: &GuestMemory,
    hdr_gpa: u64,
    job: &DiskJob,
    prdt: &OwnedPrdt,
    outcome: Result<(), DiskError>,
) {
    let moved = prdt.bytes_written();
    match outcome {
        Ok(()) => {
            succeed(port, mem, hdr_gpa, moved, job.pio_in, 0);
            if prdt.saw_interrupt() {
                port.is |= PXIS_DPS;
            }
        }
        Err(error) => fail(port, mem, hdr_gpa, moved, error),
    }
}

fn read_into(backend: &dyn BlockBackend, offset: u64, chunk: &mut [u8]) -> io::Result<()> {
    // SAFETY: `chunk` is this thread's own and writable for its whole length during the read.
    unsafe { backend.readv(offset, &mut [(chunk.as_mut_ptr(), chunk.len())]) }
}

fn write_from(backend: &dyn BlockBackend, offset: u64, chunk: &[u8]) -> io::Result<()> {
    // SAFETY: `chunk` is this thread's own and readable for its whole length during the write.
    unsafe { backend.writev(offset, &[(chunk.as_ptr(), chunk.len())]) }
}

impl DiskJob {
    /// Does the command's work through `buffer`. `None` is a job that a reset cancelled on the way.
    pub(super) fn run(
        &self,
        memory: &JobMemory<'_>,
        prdt: &mut OwnedPrdt,
        buffer: &mut [u8; STREAM_CHUNK_BYTES],
    ) -> Option<Result<(), DiskError>> {
        let backend = self.backend.as_ref();
        let (mut offset, mut left, writes) = match self.work {
            DiskWork::Flush => return Some(backend.flush().map_err(|_| DiskError::Disk(ATA_ERR_ABRT))),
            DiskWork::Trim { len } => return self.trim(memory, prdt, &mut buffer[..len]),
            DiskWork::Read { offset, len } => (offset, len, false),
            DiskWork::Write { offset, len, .. } => (offset, len, true),
        };
        while left > 0 {
            if memory.is_cancelled() {
                return None;
            }
            let chunk = &mut buffer[..left.min(STREAM_CHUNK_BYTES as u64) as usize];
            let moved = if writes {
                memory.copy(|mem| prdt.read(mem, chunk))?.map_err(DiskError::from).and_then(|_| {
                    write_from(backend, offset, chunk).map_err(|_| DiskError::Disk(ATA_ERR_ABRT))?;
                    self.counts.written.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    Ok(())
                })
            } else {
                match read_into(backend, offset, chunk) {
                    Err(_) => Err(DiskError::Disk(ERR_UNCORRECTABLE)),
                    Ok(()) => memory.copy(|mem| prdt.write(mem, chunk))?.map_err(DiskError::from).map(|_| {
                        self.counts.read.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    }),
                }
            };
            if let Err(error) = moved {
                return Some(Err(error));
            }
            offset += chunk.len() as u64;
            left -= chunk.len() as u64;
        }
        if matches!(self.work, DiskWork::Write { through: true, .. }) {
            return Some(backend.flush().map_err(|_| DiskError::Disk(ATA_ERR_ABRT)));
        }
        Some(Ok(()))
    }

    /// Discards the ranges in the guest's list, each a sector and how many from there, or none.
    fn trim(
        &self,
        memory: &JobMemory<'_>,
        prdt: &mut OwnedPrdt,
        list: &mut [u8],
    ) -> Option<Result<(), DiskError>> {
        if let Err(error) = memory.copy(|mem| prdt.read(mem, list))? {
            return Some(Err(error.into()));
        }
        let capacity = self.backend.capacity_bytes();
        for entry in list.as_chunks::<TRIM_ENTRY>().0 {
            let entry = u64::from_le_bytes(*entry);
            let (offset, len) = ((entry & ((1 << 48) - 1)) * SECTOR, (entry >> 48) * SECTOR);
            if len == 0 {
                continue;
            }
            if memory.is_cancelled() {
                return None;
            }
            if offset + len > capacity {
                return Some(Err(DiskError::Disk(ERR_NOT_FOUND | ATA_ERR_ABRT)));
            }
            if self.backend.discard(offset, len).is_err() {
                return Some(Err(DiskError::Disk(ATA_ERR_ABRT)));
            }
        }
        Some(Ok(()))
    }
}
