// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lock-free binary-search x86 I/O port (`PIO`) router dispatching guest `IN`/`OUT` accesses
//! across the 16-bit port space (`0x0000..=0xFFFF`) in O(log N).

use core::fmt;
use std::sync::Arc;

/// Thread-safe x86 I/O port device registered with [`PioRouter`].
pub trait PioDevice: Send + Sync {
    /// Perform a little-endian read of `size` bytes (`1`, `2`, or `4`) at `offset` bytes
    /// relative to this device's base I/O port.
    fn pio_read(&self, offset: u16, size: usize) -> u32;

    /// Perform a little-endian write of the low `size` bytes (`1`, `2`, or `4`) of `value`
    /// at `offset` bytes relative to this device's base I/O port.
    fn pio_write(&self, offset: u16, size: usize, value: u32);

    /// Return guest-visible registers to power-on values and drop any interrupt line this
    /// device drives. Called with every vCPU parked. Stateless ports need nothing.
    fn reset(&self) {}

    /// Short static name used in diagnostics and error reporting.
    fn name(&self) -> &'static str;
}

/// One non-overlapping I/O port range registered in [`PioRouter`].
#[derive(Clone)]
pub struct PioRegion {
    pub base: u16,
    pub size: u32,
    pub dev: Arc<dyn PioDevice>,
}

impl PioRegion {
    /// Exclusive end port address (`<= 0x1_0000`).
    #[inline]
    pub const fn end(&self) -> u32 {
        (self.base as u32) + self.size
    }
}

impl fmt::Debug for PioRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PioRegion")
            .field("base", &format_args!("0x{:04x}", self.base))
            .field("size", &format_args!("0x{:x}", self.size))
            .field("dev", &self.dev.name())
            .finish()
    }
}

/// Error returned when constructing a [`PioRouter`] with invalid or overlapping port ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PioRouterError {
    ZeroSize { name: &'static str, base: u16 },
    PortOverflow { name: &'static str, base: u16, size: u32 },
    Overlap { first: &'static str, first_end: u32, second: &'static str, second_base: u16 },
}

impl fmt::Display for PioRouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::ZeroSize { name, base } => {
                write!(f, "PIO region '{name}' at 0x{base:04x} has zero size")
            }
            Self::PortOverflow { name, base, size } => {
                write!(f, "PIO region '{name}' (0x{base:04x} + 0x{size:x}) exceeds 16-bit I/O space")
            }
            Self::Overlap { first, first_end, second, second_base } => {
                write!(
                    f,
                    "PIO region '{second}' at 0x{second_base:04x} overlaps '{first}' ending at 0x{first_end:04x}"
                )
            }
        }
    }
}

impl std::error::Error for PioRouterError {}

/// Builder for constructing a validated, sorted, immutable [`PioRouter`].
#[derive(Default)]
pub struct PioRouterBuilder {
    regions: Vec<PioRegion>,
}

impl PioRouterBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add port range `[base, base + size)` backed by `dev`.
    pub fn register(&mut self, base: u16, size: u32, dev: Arc<dyn PioDevice>) -> &mut Self {
        self.regions.push(PioRegion { base, size, dev });
        self
    }

    /// Sort regions by `base`, verify no overlaps or 16-bit overflow, and freeze into a
    /// lock-free [`PioRouter`].
    pub fn build(mut self) -> Result<PioRouter, PioRouterError> {
        for r in &self.regions {
            if r.size == 0 {
                return Err(PioRouterError::ZeroSize { name: r.dev.name(), base: r.base });
            }
            if u32::from(r.base).checked_add(r.size).is_none_or(|end| end > 0x1_0000) {
                return Err(PioRouterError::PortOverflow { name: r.dev.name(), base: r.base, size: r.size });
            }
        }
        self.regions.sort_by_key(|r| r.base);
        for pair in self.regions.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            if a.end() > u32::from(b.base) {
                return Err(PioRouterError::Overlap {
                    first: a.dev.name(),
                    first_end: a.end(),
                    second: b.dev.name(),
                    second_base: b.base,
                });
            }
        }
        Ok(PioRouter { regions: self.regions.into_boxed_slice() })
    }
}

/// Immutable, lock-free x86 I/O port dispatcher using O(log N) binary search.
#[derive(Debug, Default)]
pub struct PioRouter {
    regions: Box<[PioRegion]>,
}

impl PioRouter {
    pub fn builder() -> PioRouterBuilder {
        PioRouterBuilder::new()
    }

    /// Reset every registered device, in ascending port order.
    pub fn reset_all(&self) {
        for region in &self.regions {
            region.dev.reset();
        }
    }

    /// Look up the device owning `[port, port + size)`.
    #[inline]
    pub fn find(&self, port: u16, size: usize) -> Option<(&PioRegion, u16)> {
        let len = u32::try_from(size).ok()?;
        let end = u32::from(port).checked_add(len)?;
        let idx = self.regions.partition_point(|r| r.base <= port);
        if idx == 0 {
            return None;
        }
        let region = &self.regions[idx - 1];
        if end <= region.end() { Some((region, port - region.base)) } else { None }
    }

    /// Dispatch a guest `IN` read at `port`. Unmapped x86 I/O ports return all-ones (`0xFFFF_FFFF`
    /// masked to `size`), matching PC hardware bus float behavior.
    #[inline]
    pub fn read(&self, port: u16, size: usize) -> u32 {
        let mask = match size {
            1 => 0xff,
            2 => 0xffff,
            4 => 0xffff_ffff,
            _ => return 0xffff_ffff,
        };
        match self.find(port, size) {
            Some((region, off)) => region.dev.pio_read(off, size) & mask,
            None => mask,
        }
    }

    /// Dispatch a guest `OUT` write at `port`. Unmapped ports are silently ignored (PC hardware).
    #[inline]
    pub fn write(&self, port: u16, size: usize, value: u32) {
        if let Some((region, off)) = self.find(port, size) {
            region.dev.pio_write(off, size, value);
        }
    }

    /// Dispatch a raw KVM `IoIn` byte slice (handles `rep ins` / multi-count accesses too).
    pub fn dispatch_in(&self, port: u16, data: &mut [u8]) {
        let size = data.len();
        let val = self.read(port, size).to_le_bytes();
        let n = size.min(4);
        data[..n].copy_from_slice(&val[..n]);
    }

    /// Dispatch a raw KVM `IoOut` byte slice.
    pub fn dispatch_out(&self, port: u16, data: &[u8]) {
        let size = data.len();
        let mut raw = [0u8; 4];
        let n = size.min(4);
        raw[..n].copy_from_slice(&data[..n]);
        self.write(port, size, u32::from_le_bytes(raw));
    }

    pub fn regions(&self) -> &[PioRegion] {
        &self.regions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct DummyPio {
        name: &'static str,
        last: Mutex<u32>,
    }

    impl PioDevice for DummyPio {
        fn pio_read(&self, offset: u16, _size: usize) -> u32 {
            *self.last.lock().unwrap() ^ u32::from(offset)
        }
        fn pio_write(&self, offset: u16, _size: usize, value: u32) {
            *self.last.lock().unwrap() = value.wrapping_add(u32::from(offset));
        }
        fn name(&self) -> &'static str {
            self.name
        }
    }

    #[test]
    fn pio_router_dispatches_and_returns_all_ones_on_unmapped_ports() {
        let com1 = Arc::new(DummyPio { name: "com1", last: Mutex::new(0) });
        let rtc = Arc::new(DummyPio { name: "rtc", last: Mutex::new(0) });
        let mut b = PioRouter::builder();
        b.register(0x3f8, 8, com1).register(0x70, 2, rtc);
        let router = b.build().unwrap();

        router.write(0x3f8, 1, 0x41);
        assert_eq!(router.read(0x3f8, 1), 0x41);
        assert_eq!(router.read(0x3f9, 1), 0x40);
        // Unmapped ports float high on x86.
        assert_eq!(router.read(0x80, 1), 0xff);
        assert_eq!(router.read(0x80, 2), 0xffff);
        assert_eq!(router.read(0x80, 4), 0xffff_ffff);

        let mut buf = [0u8; 2];
        router.dispatch_out(0x70, &[0x0a, 0x0b]);
        router.dispatch_in(0x70, &mut buf);
        assert_eq!(buf, [0x0a, 0x0b]);
    }

    #[test]
    fn pio_router_rejects_overlaps_zero_size_and_overflow() {
        let a = Arc::new(DummyPio { name: "a", last: Mutex::new(0) });
        let b_dev = Arc::new(DummyPio { name: "b", last: Mutex::new(0) });

        let mut b = PioRouter::builder();
        b.register(0x3f8, 0, a.clone());
        assert!(matches!(b.build(), Err(PioRouterError::ZeroSize { .. })));

        let mut b = PioRouter::builder();
        b.register(0xfffe, 4, a.clone());
        assert!(matches!(b.build(), Err(PioRouterError::PortOverflow { .. })));

        let mut b = PioRouter::builder();
        b.register(0x3f8, 8, a).register(0x3fc, 4, b_dev);
        assert!(matches!(b.build(), Err(PioRouterError::Overlap { .. })));
    }
}
