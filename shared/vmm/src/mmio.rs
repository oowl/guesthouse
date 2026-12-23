// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lock-free binary-search MMIO router dispatching guest DataAbort accesses in O(log N).

use core::fmt;
use std::sync::Arc;

use crate::traits::MmioDevice;

/// One non-overlapping MMIO address region registered in [`MmioRouter`].
#[derive(Clone)]
pub struct MmioRegion {
    pub base: u64,
    pub size: u64,
    pub dev: Arc<dyn MmioDevice>,
}

impl MmioRegion {
    /// Exclusive end guest physical address of this region.
    #[inline]
    pub const fn end(&self) -> u64 {
        self.base + self.size
    }
}

impl fmt::Debug for MmioRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmioRegion")
            .field("base", &format_args!("0x{:x}", self.base))
            .field("size", &format_args!("0x{:x}", self.size))
            .field("dev", &self.dev.name())
            .finish()
    }
}

/// Error returned when constructing an [`MmioRouter`] with invalid or overlapping regions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MmioRouterError {
    ZeroSize { name: &'static str, base: u64 },
    AddressOverflow { name: &'static str, base: u64, size: u64 },
    Overlap { first: &'static str, first_end: u64, second: &'static str, second_base: u64 },
}

impl fmt::Display for MmioRouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::ZeroSize { name, base } => {
                write!(f, "MMIO region '{name}' at 0x{base:x} has zero size")
            }
            Self::AddressOverflow { name, base, size } => {
                write!(f, "MMIO region '{name}' (0x{base:x} + 0x{size:x}) overflows u64")
            }
            Self::Overlap { first, first_end, second, second_base } => {
                write!(
                    f,
                    "MMIO region '{second}' at 0x{second_base:x} overlaps '{first}' ending at 0x{first_end:x}"
                )
            }
        }
    }
}

impl std::error::Error for MmioRouterError {}

/// Builder for constructing a validated, sorted, immutable [`MmioRouter`].
#[derive(Default)]
pub struct MmioRouterBuilder {
    regions: Vec<MmioRegion>,
}

impl MmioRouterBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a region `(base, size)` backed by `dev`. Validation occurs in [`Self::build`].
    pub fn register(&mut self, base: u64, size: u64, dev: Arc<dyn MmioDevice>) -> &mut Self {
        self.regions.push(MmioRegion { base, size, dev });
        self
    }

    /// Sort regions by `base`, verify no overlaps or overflows, and freeze into a lock-free
    /// [`MmioRouter`].
    pub fn build(mut self) -> Result<MmioRouter, MmioRouterError> {
        for r in &self.regions {
            if r.size == 0 {
                return Err(MmioRouterError::ZeroSize { name: r.dev.name(), base: r.base });
            }
            if r.base.checked_add(r.size).is_none() {
                return Err(MmioRouterError::AddressOverflow {
                    name: r.dev.name(),
                    base: r.base,
                    size: r.size,
                });
            }
        }
        self.regions.sort_by_key(|r| r.base);
        for pair in self.regions.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            if a.end() > b.base {
                return Err(MmioRouterError::Overlap {
                    first: a.dev.name(),
                    first_end: a.end(),
                    second: b.dev.name(),
                    second_base: b.base,
                });
            }
        }
        Ok(MmioRouter { regions: self.regions.into_boxed_slice() })
    }
}

/// Immutable, lock-free MMIO dispatcher using O(log N) binary search over sorted regions.
#[derive(Debug, Default)]
pub struct MmioRouter {
    regions: Box<[MmioRegion]>,
}

impl MmioRouter {
    /// Start building a new [`MmioRouter`].
    pub fn builder() -> MmioRouterBuilder {
        MmioRouterBuilder::new()
    }

    /// Registered regions in ascending base IPA order.
    pub fn regions(&self) -> &[MmioRegion] {
        &self.regions
    }

    /// Reset every registered device, in ascending address order. PCI apertures are no-ops
    /// here: `PciBus::reset_all` owns the functions behind them.
    pub fn reset_all(&self) {
        for region in &self.regions {
            region.dev.reset();
        }
    }

    /// Locate the device containing `[ipa, ipa + size)` and return `(device, offset)`.
    #[inline]
    pub fn lookup(&self, ipa: u64, size: usize) -> Option<(&dyn MmioDevice, u64)> {
        if size == 0 {
            return None;
        }
        let idx = self.regions.partition_point(|r| r.base <= ipa);
        if idx == 0 {
            return None;
        }
        let region = &self.regions[idx - 1];
        let offset = ipa - region.base;
        let access_end = offset.checked_add(size as u64)?;
        if access_end <= region.size { Some((region.dev.as_ref(), offset)) } else { None }
    }

    /// Dispatch a read of `size` bytes at guest physical address `ipa`.
    /// Returns `None` if `[ipa, ipa + size)` is not fully mapped to a single device.
    #[inline]
    pub fn read(&self, ipa: u64, size: usize) -> Option<u64> {
        let (dev, offset) = self.lookup(ipa, size)?;
        Some(dev.read(offset, size))
    }

    /// Dispatch a write of `size` bytes at guest physical address `ipa`.
    /// Returns `true` if handled by a mapped device, `false` if unmapped.
    #[inline]
    pub fn write(&self, ipa: u64, size: usize, value: u64) -> bool {
        let Some((dev, offset)) = self.lookup(ipa, size) else {
            return false;
        };
        dev.write(offset, size, value);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct TestRegDevice {
        name: &'static str,
        last: Mutex<(u64, usize, u64)>,
        read_base: u64,
    }

    impl TestRegDevice {
        fn new(name: &'static str, read_base: u64) -> Arc<Self> {
            Arc::new(Self { name, last: Mutex::new((0, 0, 0)), read_base })
        }
    }

    impl MmioDevice for TestRegDevice {
        fn read(&self, offset: u64, size: usize) -> u64 {
            self.read_base + offset + (size as u64)
        }

        fn write(&self, offset: u64, size: usize, value: u64) {
            *self.last.lock().unwrap() = (offset, size, value);
        }

        fn name(&self) -> &'static str {
            self.name
        }
    }

    #[test]
    fn binary_search_dispatch_and_boundary_checks() {
        let uart = TestRegDevice::new("pl011", 0x1000);
        let rtc = TestRegDevice::new("pl031", 0x2000);
        let ged = TestRegDevice::new("ged", 0x3000);

        // Register out of order to verify sorting.
        let mut b = MmioRouter::builder();
        b.register(0x0908_0000, 0x1000, ged.clone());
        b.register(0x0900_0000, 0x1000, uart.clone());
        b.register(0x0901_0000, 0x1000, rtc.clone());
        let router = b.build().unwrap();

        assert_eq!(router.read(0x0900_0000, 4), Some(0x1004));
        assert_eq!(router.read(0x0900_0ffc, 4), Some(0x1000 + 0x0ffc + 4));
        assert_eq!(router.read(0x0901_0010, 8), Some(0x2018));
        assert_eq!(router.read(0x0908_0004, 1), Some(0x3005));

        assert!(router.write(0x0901_0008, 4, 0xdead_beef));
        assert_eq!(*rtc.last.lock().unwrap(), (0x8, 4, 0xdead_beef));

        // Unmapped holes and cross-boundary accesses return None / false.
        assert_eq!(router.read(0x08ff_fffc, 4), None);
        assert_eq!(router.read(0x0900_0ffe, 4), None);
        assert_eq!(router.read(0x0900_1000, 4), None);
        assert_eq!(router.read(0x0902_0000, 4), None);
        assert!(!router.write(0x0900_0ffe, 4, 1));
        assert_eq!(router.read(u64::MAX - 2, 4), None);
    }

    #[test]
    fn builder_rejects_overlap_zero_size_and_overflow() {
        let a = TestRegDevice::new("a", 0);
        let b_dev = TestRegDevice::new("b", 0);

        let mut b = MmioRouter::builder();
        b.register(0x1000, 0x2000, a.clone());
        b.register(0x2fff, 0x1000, b_dev.clone());
        assert!(matches!(b.build(), Err(MmioRouterError::Overlap { .. })));

        let mut b = MmioRouter::builder();
        b.register(0x1000, 0, a.clone());
        assert!(matches!(b.build(), Err(MmioRouterError::ZeroSize { .. })));

        let mut b = MmioRouter::builder();
        b.register(u64::MAX - 0x10, 0x100, a);
        assert!(matches!(b.build(), Err(MmioRouterError::AddressOverflow { .. })));
    }
}
