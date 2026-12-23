// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What is above the guest's memory, and where.

use super::*;

/// Resolved high-GPA (> 4 GiB) apertures for Q35 PCI MMIO64, optional VMBus IOMEM window, and
/// optional GPU-PV arena bounds — guaranteed pairwise disjoint and within physical limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Q35HighMmioLayout {
    pub(crate) pci_mmio64_base: u64,
    pub(crate) pci_mmio64_size: u64,
    pub(crate) vmbus: Option<(u64, u64)>,
    pub(crate) gpupv_arena: Option<Range<u64>>,
}

fn validate_disjoint_high_mmio(
    ram_ceiling: u64,
    pci_mmio64: Range<u64>,
    vmbus: Range<u64>,
    arena: Range<u64>,
    phys_limit: u64,
) -> Result<(), String> {
    let regions = [
        ("RAM/chipset", 0..ram_ceiling),
        ("PCI MMIO64", pci_mmio64),
        ("VMBus MMIO", vmbus.clone()),
        ("GPU-PV arena", arena.clone()),
    ];
    for (label, range) in &regions {
        if range.start >= range.end {
            return Err(format!("{label} window [0x{:x}, 0x{:x}) is empty", range.start, range.end));
        }
        if range.end > phys_limit {
            return Err(format!(
                "{label} window [0x{:x}, 0x{:x}) exceeds physical limit 0x{phys_limit:x}",
                range.start, range.end
            ));
        }
    }
    if arena.start < vmbus.end {
        return Err(format!(
            "GPU-PV arena [0x{:x}, 0x{:x}) must lie strictly above VMBus window [0x{:x}, 0x{:x})",
            arena.start, arena.end, vmbus.start, vmbus.end
        ));
    }
    for (i, (la, ra)) in regions.iter().enumerate() {
        for (lb, rb) in &regions[i + 1..] {
            if ra.start < rb.end && rb.start < ra.end {
                return Err(format!(
                    "{la} [0x{:x}, 0x{:x}) overlaps {lb} [0x{:x}, 0x{:x})",
                    ra.start, ra.end, rb.start, rb.end
                ));
            }
        }
    }
    Ok(())
}

/// Resolve non-overlapping Q35 PCI MMIO64, VMBus MMIO window, and GPU-PV arena bounds.
///
/// - On wide-address hosts (`vmbus_mmio_base >= 1 TiB` or default), starts with PCI MMIO64 at
///   `[256 GiB, 768 GiB)` (or above huge RAM), VMBus at `[1 TiB, 1 TiB + 64 GiB)`, and GPU-PV
///   arena at `[vmbus_end, vmbus_end + 64 GiB)`.
/// - On compact physical-address hosts (such as 39-bit Intel desktop CPUs passing
///   `--vmbus-mmio-base 0x4000000000` `[256 GiB, 320 GiB)`), places the GPU-PV arena above VMBus
///   (`[320 GiB, 352 GiB)`) and relocates PCI MMIO64 cleanly above VMBus + arena within the host
///   physical limit (`[352 GiB, 512 GiB)` for 39-bit, `[640 GiB, 1024 GiB)` for 40-bit).
pub(crate) fn resolve_q35_high_mmio_layout(
    cfg: &MachineConfig,
    high_ram_end: u64,
) -> Result<Q35HighMmioLayout, String> {
    const GIB: u64 = 1 << 30;
    const MAX_HOST_PHYS_ADDR: u64 = 1u64 << 48;
    const PHYS_39BIT_LIMIT: u64 = 1u64 << 39;
    const PHYS_40BIT_LIMIT: u64 = 1u64 << 40;
    const GPUPV_ARENA_SIZE_WIDE: u64 = 64 * GIB;
    const GPUPV_ARENA_SIZE_COMPACT: u64 = 32 * GIB;
    const MIN_PCI_MMIO64_SIZE: u64 = 16 * GIB;

    let (default_pci_base, default_pci_size) = x86_pcie_mmio64_window(high_ram_end);
    if !cfg.hyperv_enabled() {
        return Ok(Q35HighMmioLayout {
            pci_mmio64_base: default_pci_base,
            pci_mmio64_size: default_pci_size,
            vmbus: None,
            gpupv_arena: None,
        });
    }

    let page = (host_page_size() as u64).max(4096);
    let ram_ceiling = high_ram_end.max(X86_HIGH_RAM_BASE);
    let explicit_base = cfg.vmbus_mmio_base_explicit || cfg.vmbus_mmio_base != GPUPV_VMBUS_WINDOW_BASE;
    let default_pci_end = default_pci_base
        .checked_add(default_pci_size)
        .ok_or_else(|| "Q35 PCI MMIO64 window overflows u64".to_string())?;

    if explicit_base && cfg.vmbus_mmio_base < GPUPV_VMBUS_WINDOW_BASE {
        let base = cfg.vmbus_mmio_base;
        let size = cfg.vmbus_mmio_size;
        if base == 0 || !base.is_multiple_of(page) {
            return Err(format!("--vmbus-mmio-base 0x{base:x} must be non-zero and {page}-byte aligned"));
        }
        if size == 0 || !size.is_multiple_of(page) {
            return Err(format!("--vmbus-mmio-size 0x{size:x} must be non-zero and {page}-byte aligned"));
        }
        let vmbus_end = base
            .checked_add(size)
            .ok_or_else(|| format!("VMBus MMIO window [0x{base:x} + 0x{size:x}] overflows u64"))?;
        if base < ram_ceiling {
            return Err(format!(
                "--vmbus-mmio-base 0x{base:x} overlaps Q35 RAM/chipset below 0x{ram_ceiling:x}"
            ));
        }

        let (phys_limit, arena_size) = if vmbus_end <= PHYS_39BIT_LIMIT {
            (PHYS_39BIT_LIMIT, GPUPV_ARENA_SIZE_COMPACT)
        } else if vmbus_end <= PHYS_40BIT_LIMIT {
            (PHYS_40BIT_LIMIT, GPUPV_ARENA_SIZE_WIDE)
        } else {
            (MAX_HOST_PHYS_ADDR, GPUPV_ARENA_SIZE_WIDE)
        };
        let arena_start = vmbus_end;
        let arena_end = arena_start
            .checked_add(arena_size)
            .ok_or_else(|| "GPU-PV arena aperture overflows u64".to_string())?;
        if arena_end > phys_limit {
            return Err(format!(
                "VMBus + GPU-PV arena [0x{base:x}, 0x{arena_end:x}) exceeds physical limit 0x{phys_limit:x}"
            ));
        }

        let (pci_base, pci_size) = if base < default_pci_end && default_pci_base < arena_end {
            let relocated_base = arena_end
                .checked_next_multiple_of(GIB)
                .ok_or_else(|| "relocated Q35 PCI MMIO64 base overflows u64".to_string())?;
            let available = phys_limit.saturating_sub(relocated_base);
            if available < MIN_PCI_MMIO64_SIZE {
                return Err(format!(
                    "cannot relocate Q35 PCI MMIO64 above VMBus+arena 0x{arena_end:x} within physical limit 0x{phys_limit:x}"
                ));
            }
            (relocated_base, available.min(default_pci_size))
        } else {
            (default_pci_base, default_pci_size)
        };
        let pci_end = pci_base
            .checked_add(pci_size)
            .ok_or_else(|| "relocated Q35 PCI MMIO64 window overflows u64".to_string())?;
        validate_disjoint_high_mmio(
            ram_ceiling,
            pci_base..pci_end,
            base..vmbus_end,
            arena_start..arena_end,
            MAX_HOST_PHYS_ADDR,
        )?;
        return Ok(Q35HighMmioLayout {
            pci_mmio64_base: pci_base,
            pci_mmio64_size: pci_size,
            vmbus: Some((base, size)),
            gpupv_arena: Some(arena_start..arena_end),
        });
    }

    let (vmbus_base, vmbus_size) =
        resolve_vmbus_mmio_window(cfg, high_ram_end, default_pci_base, default_pci_size)?;
    let vmbus_end = vmbus_base
        .checked_add(vmbus_size)
        .ok_or_else(|| format!("VMBus MMIO window [0x{vmbus_base:x} + 0x{vmbus_size:x}] overflows u64"))?;
    let arena_start = vmbus_end;
    let arena_end = arena_start
        .checked_add(GPUPV_ARENA_SIZE_WIDE)
        .ok_or_else(|| "GPU-PV arena aperture overflows u64".to_string())?;
    validate_disjoint_high_mmio(
        ram_ceiling,
        default_pci_base..default_pci_end,
        vmbus_base..vmbus_end,
        arena_start..arena_end,
        MAX_HOST_PHYS_ADDR,
    )?;

    Ok(Q35HighMmioLayout {
        pci_mmio64_base: default_pci_base,
        pci_mmio64_size: default_pci_size,
        vmbus: Some((vmbus_base, vmbus_size)),
        gpupv_arena: Some(arena_start..arena_end),
    })
}

/// Follow OVMF's CPUID limits without changing the address width presented
/// to the OS. Without 1 GiB pages OVMF caps its identity map at 40 bits.
pub(super) fn ovmf_gpa_limit(cpuid: &[CpuidEntry]) -> u64 {
    let has_1g_pages = cpuid.iter().any(|e| e.function == 0x8000_0001 && e.edx & (1 << 26) != 0);
    let widths = cpuid.iter().find(|e| e.function == 0x8000_0008).map_or(36, |e| e.eax);
    let mut bits = widths & 0xff;
    let guest_bits = (widths >> 16) & 0xff;
    if guest_bits != 0 {
        bits = bits.min(guest_bits);
    }
    1 << bits.clamp(36, if has_1g_pages { 48 } else { 40 })
}

impl Q35HighMmioLayout {
    /// Older OVMF versions can still move BARs to the top quarter of
    /// their physical address space despite an explicit size hint. Route
    /// through that upper bound, moving the lower bound above any GPU-PV
    /// regions in the way. This is a decoder range, with no RAM allocation.
    pub(super) fn fit_ovmf_mmio64(&mut self, high_ram_end: u64, limit: u64) -> Result<(), String> {
        const GIB: u64 = 1 << 30;
        let mut base = self.pci_mmio64_base.min(limit / 2).max(high_ram_end);
        if let (Some((vmbus_base, _)), Some(arena)) = (self.vmbus, &self.gpupv_arena)
            && vmbus_base < limit
        {
            base = base.max(arena.end);
        }
        let base = base.next_multiple_of(GIB);
        if base >= limit {
            return Err(format!("no OVMF PCI MMIO64 space above 0x{base:x} below GPA limit 0x{limit:x}"));
        }
        self.pci_mmio64_base = base;
        self.pci_mmio64_size = limit - base;
        Ok(())
    }
}

/// PlatformGetFirstNonAddress rounds the size up to whole GiB and aligns
/// the base to the largest power of two in that size. The router ends at a
/// power of two, so any power-of-two aperture no larger than it fits.
pub(super) fn install_ovmf_mmio64(
    fw: &FwCfg,
    base: u64,
    size: u64,
    requested: Option<Vec<u8>>,
) -> Result<(), String> {
    let hint = if let Some(data) = requested {
        let mib = std::str::from_utf8(&data)
            .ok()
            .and_then(|v| v.trim_end_matches('\0').trim().parse::<u32>().ok())
            .filter(|&mib| mib <= 16 * 1024 * 1024)
            .ok_or_else(|| format!("{OVMF_MMIO64_MB} must be a decimal MiB value up to 16 TiB"))?;
        // A zero-size override explicitly disables the firmware aperture.
        if mib != 0 {
            let aperture = (u64::from(mib) << 20).next_multiple_of(1 << 30);
            if base.next_multiple_of(1 << aperture.ilog2()) + aperture > base + size {
                return Err(format!("{OVMF_MMIO64_MB}={mib} exceeds the Q35 PCI MMIO64 window"));
            }
        }
        data
    } else {
        let aperture = (1u64 << size.ilog2()).min(256 << 30);
        (aperture >> 20).to_string().into_bytes()
    };
    fw.add_file("etc/reserved-memory-end", base.to_le_bytes().to_vec());
    fw.add_file(OVMF_MMIO64_MB, hint);
    Ok(())
}

/// Compute a non-overlapping VMBus MMIO window `(base, size)` above RAM and Q35 PCI MMIO64.
///
/// When using the default [`GPUPV_VMBUS_WINDOW_BASE`] and `pci_mmio64_end > base`, shifts `base`
/// upward to the next 1 GiB boundary above `pci_mmio64_end`. If the caller explicitly supplied a
/// window that overlaps RAM, Q35 chipset space, or PCI MMIO64, returns a clear config error.
pub(crate) fn resolve_vmbus_mmio_window(
    cfg: &MachineConfig,
    high_ram_end: u64,
    pci_mmio64_base: u64,
    pci_mmio64_size: u64,
) -> Result<(u64, u64), String> {
    const GIB: u64 = 1 << 30;
    let page = (host_page_size() as u64).max(4096);
    let mut base = cfg.vmbus_mmio_base;
    let size = cfg.vmbus_mmio_size;

    if base == 0 || !base.is_multiple_of(page) {
        return Err(format!("--vmbus-mmio-base 0x{base:x} must be non-zero and {page}-byte aligned"));
    }
    if size == 0 || !size.is_multiple_of(page) {
        return Err(format!("--vmbus-mmio-size 0x{size:x} must be non-zero and {page}-byte aligned"));
    }
    let mut end = base
        .checked_add(size)
        .ok_or_else(|| format!("VMBus MMIO window [0x{base:x} + 0x{size:x}] overflows u64"))?;
    let pci_mmio64_end = pci_mmio64_base
        .checked_add(pci_mmio64_size)
        .ok_or_else(|| "Q35 PCI MMIO64 window overflows u64".to_string())?;
    let ram_ceiling = high_ram_end.max(X86_HIGH_RAM_BASE);
    let explicit_base = cfg.vmbus_mmio_base_explicit || base != GPUPV_VMBUS_WINDOW_BASE;

    if !explicit_base && pci_mmio64_end > base {
        let shifted = pci_mmio64_end
            .checked_next_multiple_of(GIB)
            .ok_or_else(|| "shifted VMBus MMIO base overflows u64".to_string())?;
        let shifted_end = shifted
            .checked_add(size)
            .ok_or_else(|| format!("shifted VMBus MMIO window [0x{shifted:x} + 0x{size:x}] overflows u64"))?;
        base = shifted;
        end = shifted_end;
    }

    if base < ram_ceiling {
        return Err(format!("--vmbus-mmio-base 0x{base:x} overlaps Q35 RAM/chipset below 0x{ram_ceiling:x}"));
    }

    if base < pci_mmio64_end && pci_mmio64_base < end {
        return Err(format!(
            "--vmbus-mmio-base/--vmbus-mmio-size [0x{base:x}, 0x{end:x}) overlaps Q35 PCI MMIO64 window [0x{pci_mmio64_base:x}, 0x{pci_mmio64_end:x})"
        ));
    }

    Ok((base, size))
}
