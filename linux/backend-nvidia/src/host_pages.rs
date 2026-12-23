//! Linux memory backing a GPU mapping. The GPU and WDDM can address
//! individual 4 KiB pages even on a host with 16 KiB or 64 KiB pages.

use crate::rm::{DmaMap, RmError};
use std::io;
use std::sync::LazyLock;

pub(crate) const GPU_PAGE: u64 = 4096;

pub(crate) fn page_size() -> io::Result<usize> {
    static PAGE: LazyLock<Option<usize>> = LazyLock::new(|| {
        // SAFETY: sysconf returns a process-wide constant and takes no pointers.
        usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .ok()
            .filter(|&n| n.is_power_of_two() && n >= GPU_PAGE as usize)
    });
    PAGE.ok_or_else(|| io::Error::other("invalid Linux page size"))
}

pub(crate) fn mapped_size(bytes: usize) -> io::Result<usize> {
    bytes
        .checked_next_multiple_of(page_size()?)
        .filter(|&n| n != 0)
        .ok_or_else(|| io::Error::other("invalid host mapping size"))
}

/// An OS descriptor must start at a Linux page boundary. Keep the original
/// view so that a DMA map can never include a neighbour sharing that page.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostView {
    pub(crate) offset: u64,
    pub(crate) length: u64,
    size: u64,
}

impl HostView {
    pub(crate) fn covering(address: u64, size: u64, page: u64) -> Result<Self, RmError> {
        let invalid = || RmError::System("invalid host page range".into());
        if !page.is_power_of_two()
            || page < GPU_PAGE
            || size == 0
            || !address.is_multiple_of(GPU_PAGE)
            || !size.is_multiple_of(GPU_PAGE)
        {
            return Err(invalid());
        }
        let offset = address % page;
        let length =
            size.checked_add(offset).and_then(|n| n.checked_next_multiple_of(page)).ok_or_else(invalid)?;
        (address - offset).checked_add(length).ok_or_else(invalid)?;
        Ok(Self { offset, length, size })
    }

    pub(crate) fn mapping(self, map: &DmaMap) -> Result<DmaMap, RmError> {
        if map.length == 0
            || !map.length.is_multiple_of(GPU_PAGE)
            || !map.offset.is_multiple_of(GPU_PAGE)
            || map.offset.checked_add(map.length).is_none_or(|end| end > self.size)
        {
            return Err(RmError::System("DMA map outside the host allocation".into()));
        }
        Ok(DmaMap { offset: self.offset + map.offset, small_pages: true, ..*map })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_registration_keeps_the_guest_subrange() {
        for page in [4096, 16384, 65536] {
            let address = 0x13000;
            let size = 0x5000;
            let view = HostView::covering(address, size, page).unwrap();
            assert_eq!(view.offset, address % page);
            assert_eq!(view.length, (address % page + size).next_multiple_of(page));
            let map = DmaMap {
                device: 1,
                range: 2,
                memory: 3,
                offset: GPU_PAGE,
                length: size - GPU_PAGE,
                address: 0x40000,
                small_pages: false,
                gpu_cached: false,
                page_kind: None,
            };
            let adjusted = view.mapping(&map).unwrap();
            assert_eq!(adjusted.offset, address % page + GPU_PAGE);
            assert_eq!(adjusted.length, map.length);
            assert!(adjusted.small_pages);
            for length in [0, 1, size, u64::MAX] {
                assert!(view.mapping(&DmaMap { length, ..map }).is_err());
            }
        }
    }

    #[test]
    fn invalid_ranges_do_not_wrap_while_rounding() {
        for (address, size) in [(0, 0), (1, 4096), (0x1000, u64::MAX - 4095), (u64::MAX - 4095, 4096)] {
            assert!(HostView::covering(address, size, 65536).is_err());
        }
        for page in [0, 1024, 10240] {
            assert!(HostView::covering(0, GPU_PAGE, page).is_err());
        }
        assert!(mapped_size(usize::MAX).is_err());
        assert_eq!(mapped_size(1).unwrap(), page_size().unwrap());
    }
}
