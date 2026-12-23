//! The GPU's physical memory and the guest's share of it. A small BAR1
//! limits CPU access to a discrete card, not the size of its GPU heap.

use guesthouse_backend::Refusal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryArchitecture {
    Discrete { vram_bytes: u64, bar1_bytes: u64 },
    Unified { pool_bytes: u64, guest_share_bytes: u64 },
}

impl MemoryArchitecture {
    /// NV2080_CTRL_FB_INFO_RAM_LOCATION_SYS_SHARED. A dedicated system
    /// carve-out (SYS_DEDICATED) with a usable heap still has its own budget.
    pub(crate) const SYS_SHARED: u32 = 1;

    /// Sizes from NV2080_CTRL_FB_GET_INFO_V2 are in KiB. Only a shared
    /// location or an explicitly zero heap selects system memory. A missing
    /// heap reading gives a discrete card no known budget.
    pub(crate) fn from_rm(
        location: Option<u32>,
        heap_kib: Option<u64>,
        bar1_kib: u32,
        host_ram_kib: u64,
        requested_share: Option<u64>,
    ) -> Result<Self, Refusal> {
        let heap = heap_kib
            .unwrap_or_default()
            .checked_mul(1024)
            .ok_or_else(|| Refusal("The GPU heap size is out of range.".into()))?;
        if location != Some(Self::SYS_SHARED) && heap_kib != Some(0) {
            return Ok(Self::Discrete { vram_bytes: heap, bar1_bytes: u64::from(bar1_kib) << 10 });
        }
        let pool = host_ram_kib
            .checked_mul(1024)
            .ok_or_else(|| Refusal("The host memory size is out of range.".into()))?;
        // A shared heap may itself be partitioned. A missing or zero-sized
        // heap provides no limit beyond the host's available pool.
        Self::unified(if heap == 0 { pool } else { pool.min(heap) }, requested_share)
    }

    /// The guest can explicitly reserve more than half of a shared pool.
    /// Without a cap, leave half for the host. Keep whole GPU pages only.
    pub fn unified(pool_bytes: u64, requested_share: Option<u64>) -> Result<Self, Refusal> {
        let share = requested_share.unwrap_or(pool_bytes / 2).min(pool_bytes);
        let guest_share_bytes = share - share % crate::host_pages::GPU_PAGE;
        if guest_share_bytes == 0 {
            return Err(Refusal("The unified memory share is smaller than one GPU page.".into()));
        }
        Ok(Self::Unified { pool_bytes, guest_share_bytes })
    }

    /// The core charges GPU allocations to this budget even when their
    /// physical backing is system RAM.
    pub fn video_budget(self) -> u64 {
        match self {
            Self::Discrete { vram_bytes, .. } => vram_bytes,
            Self::Unified { guest_share_bytes, .. } => guest_share_bytes,
        }
    }

    pub fn unified_share(self) -> Option<u64> {
        match self {
            Self::Discrete { .. } => None,
            Self::Unified { guest_share_bytes, .. } => Some(guest_share_bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_or_small_bar_does_not_change_a_discrete_heap() {
        for bar in [0, 128 << 10] {
            let memory =
                MemoryArchitecture::from_rm(Some(0), Some(8 << 20), bar, 64 << 20, Some(4 << 30)).unwrap();
            assert_eq!(
                memory,
                MemoryArchitecture::Discrete { vram_bytes: 8 << 30, bar1_bytes: u64::from(bar) << 10 }
            );
        }
    }

    #[test]
    fn an_unavailable_heap_is_distinct_from_an_explicit_zero() {
        for location in [None, Some(0)] {
            let unknown = MemoryArchitecture::from_rm(location, None, 0, 8 << 20, Some(4 << 30)).unwrap();
            assert_eq!(unknown, MemoryArchitecture::Discrete { vram_bytes: 0, bar1_bytes: 0 });
            let empty = MemoryArchitecture::from_rm(location, Some(0), 0, 8 << 20, None).unwrap();
            assert_eq!(empty.unified_share(), Some(4 << 30));
        }
        let shared =
            MemoryArchitecture::from_rm(Some(MemoryArchitecture::SYS_SHARED), None, 0, 8 << 20, None)
                .unwrap();
        assert_eq!(shared.unified_share(), Some(4 << 30));
        assert!(MemoryArchitecture::from_rm(None, Some(0), 0, 0, None).is_err());
    }

    #[test]
    fn unified_shares_fit_the_pool_and_keep_whole_pages() {
        for gib in [4, 8, 64, 96] {
            let share = gib << 30;
            let memory =
                MemoryArchitecture::from_rm(Some(1), Some(128 << 20), 0, 128 << 20, Some(share + 1)).unwrap();
            assert_eq!(
                memory,
                MemoryArchitecture::Unified { pool_bytes: 128 << 30, guest_share_bytes: share }
            );
            assert_eq!(memory.video_budget(), share);
        }
        let partition =
            MemoryArchitecture::from_rm(Some(1), Some(64 << 20), 0, 128 << 20, Some(96 << 30)).unwrap();
        assert_eq!(partition.unified_share(), Some(64 << 30));
        assert_eq!(MemoryArchitecture::unified(8 << 30, Some(u64::MAX)).unwrap().video_budget(), 8 << 30);
        assert!(MemoryArchitecture::unified(0, None).is_err());
        assert!(MemoryArchitecture::unified(8 << 30, Some(0)).is_err());
        assert!(MemoryArchitecture::from_rm(Some(1), Some(0), 0, u64::MAX, None).is_err());
        assert!(MemoryArchitecture::from_rm(None, Some(u64::MAX), 0, 8 << 20, None).is_err());
    }
}
