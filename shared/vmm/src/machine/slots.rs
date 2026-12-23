// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Which PCI slot each device is in.

use super::*;

/// Non-overlapping PCI bus 0 device-slot plan guaranteed never to collide with `pvg_slot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PciSlotPlan {
    pub net_bdf: Option<PciBdf>,
    pub primary_disk_bdf: Option<PciBdf>,
    pub ram_swap_bdf: Option<PciBdf>,
    pub rng_bdf: PciBdf,
    pub balloon_bdf: Option<PciBdf>,
    pub extra_disk_bdfs: Vec<PciBdf>,
    pub gpupv_render_bdf: Option<PciBdf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub nvfwd_bdf: Option<PciBdf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub virtio_gpu_bdf: Option<PciBdf>,
    pub ahci_bdf: Option<PciBdf>,
    pub xhci_bdf: Option<PciBdf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub link_net_bdf: Option<PciBdf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub virtio_serial_bdf: Option<PciBdf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub sound_bdf: Option<PciBdf>,
    pub pvg_slot: u8,
}

/// The private link's slot, as with QEMU. It's allocated last, so that nothing else moves with it.
const LINK_NET_SLOT: u8 = 0x1e;

/// Allocated after that one, in the slot of the controller QEMU gives Windows.
const VIRTIO_SERIAL_SLOT: u8 = 0x1d;

/// And the sound card's after that, where such a chipset has its own.
const SOUND_SLOT: u8 = 0x1b;

impl PciSlotPlan {
    /// Compute deterministic non-overlapping bus 0 slots for `cfg`, reserving slot `0` for the
    /// host bridge and `cfg.pvg_slot` exclusively for Profil B (`pvg-fwd` + `kosm-bus`).
    pub(crate) fn from_config(cfg: &MachineConfig) -> Result<Self, String> {
        Self::from_config_with_reserved(cfg, 0)
    }

    /// Compute deterministic non-overlapping bus 0 slots for `cfg`, reserving slot `0`,
    /// `cfg.pvg_slot`, and every device bit set in `extra_reserved_mask` (e.g. `1 << 31` for
    /// Q35's `00:1f.0` ICH9 LPC bridge).
    pub(crate) fn from_config_with_reserved(
        cfg: &MachineConfig,
        extra_reserved_mask: u32,
    ) -> Result<Self, String> {
        if !(1..=31).contains(&cfg.pvg_slot) {
            return Err(format!("--pvg-slot {} (0x{:02x}) must be in 1..=31", cfg.pvg_slot, cfg.pvg_slot));
        }

        let mut used_mask: u32 = 1u32 | (1u32 << cfg.pvg_slot) | extra_reserved_mask;

        let alloc_from = |mask: &mut u32, start: u8, err_msg: &str| -> Result<PciBdf, String> {
            for slot in start..32 {
                if (*mask & (1u32 << slot)) == 0 {
                    *mask |= 1u32 << slot;
                    return Ok(PciBdf::new(0, slot, 0));
                }
            }
            Err(err_msg.to_string())
        };

        let alloc_preferred = |mask: &mut u32, preferred: u8| -> Result<PciBdf, String> {
            if (1..32).contains(&preferred) && (*mask & (1u32 << preferred)) == 0 {
                *mask |= 1u32 << preferred;
                return Ok(PciBdf::new(0, preferred, 0));
            }
            alloc_from(mask, 6, "no free PCI bus 0 slots")
                .or_else(|_| alloc_from(mask, 1, "no free PCI bus 0 slots"))
        };

        let net_bdf = if !cfg.no_net && !cfg.kosm_net_active() {
            Some(alloc_preferred(&mut used_mask, 1)?)
        } else {
            None
        };
        let primary_disk_bdf =
            if !cfg.disks.is_empty() { Some(alloc_preferred(&mut used_mask, 2)?) } else { None };
        let ram_swap_bdf = if cfg.ram_swap_mb > 0 { Some(alloc_preferred(&mut used_mask, 3)?) } else { None };
        let rng_bdf = alloc_preferred(&mut used_mask, 4)?;
        let balloon_bdf = if cfg.balloon { Some(alloc_preferred(&mut used_mask, 5)?) } else { None };

        let extra_count = cfg.disks.len().saturating_sub(1);
        let mut extra_disk_bdfs = Vec::with_capacity(extra_count);
        for _ in 0..extra_count {
            extra_disk_bdfs.push(alloc_from(&mut used_mask, 6, "too many --disk devices for PCI bus 0")?);
        }

        // Permanent GPU-PV synthetic render adapter or Linux GPU proxy (`nvfwd` / `virtio-gpu`)
        // sits after disks and before removable CD-ROM/USB controllers so adding/removing
        // installation media never shifts GPU PCI BDFs, while preserving every existing BDF
        // identically when unused.
        let gpupv_render_bdf = if cfg.gpupv_enabled() {
            Some(alloc_from(&mut used_mask, 6, "no free PCI bus 0 slot for gpupv-render")?)
        } else {
            None
        };
        let nvfwd_bdf = if cfg.nvfwd_sock.is_some() {
            Some(alloc_from(&mut used_mask, 6, "no free PCI bus 0 slot for nvfwd proxy")?)
        } else {
            None
        };
        let virtio_gpu_bdf = if cfg.virgl_sock.is_some() {
            Some(alloc_from(&mut used_mask, 6, "no free PCI bus 0 slot for virtio-gpu")?)
        } else {
            None
        };

        // Attach temporary/removable CD-ROM/USB controller strictly AFTER permanent devices
        // and extra disks so GPU and disk PCI device instances never shift.
        let use_xhci = cfg.xhci_active();
        let xhci_bdf = if use_xhci {
            Some(alloc_from(&mut used_mask, 6, "no free PCI bus 0 slot for xHCI controller")?)
        } else {
            None
        };
        let ahci_bdf = if !use_xhci && (cfg.cdrom.is_some() || cfg.answer_disc.is_some()) {
            Some(alloc_from(&mut used_mask, 6, "no free PCI bus 0 slot for AHCI CD-ROM controller")?)
        } else {
            None
        };

        let link_net_bdf = if cfg.link_net_helper_sock.is_some() {
            Some(alloc_preferred(&mut used_mask, LINK_NET_SLOT)?)
        } else {
            None
        };
        let serial = cfg.virtio_serial.enabled();
        let virtio_serial_bdf =
            serial.then(|| alloc_preferred(&mut used_mask, VIRTIO_SERIAL_SLOT)).transpose()?;
        let sound_bdf =
            cfg.sound_sock.is_some().then(|| alloc_preferred(&mut used_mask, SOUND_SLOT)).transpose()?;

        Ok(Self {
            net_bdf,
            primary_disk_bdf,
            ram_swap_bdf,
            rng_bdf,
            balloon_bdf,
            extra_disk_bdfs,
            gpupv_render_bdf,
            nvfwd_bdf,
            virtio_gpu_bdf,
            ahci_bdf,
            xhci_bdf,
            link_net_bdf,
            virtio_serial_bdf,
            sound_bdf,
            pvg_slot: cfg.pvg_slot,
        })
    }
}

/// Assigns PCIe BDF for extra `--disk` index `extra_idx` (0-based, after primary `00:02.0`),
/// starting at `00:06.0` and skipping `pvg_slot` reserved for `pvg-fwd` + `kosm-bus`.
#[cfg(test)]
pub(crate) fn extra_disk_bdf(extra_idx: usize, pvg_slot: u8) -> Result<PciBdf, String> {
    let mut dev = 6usize + extra_idx;
    if pvg_slot >= 6 && dev >= usize::from(pvg_slot) {
        dev += 1;
    }
    if dev >= 32 {
        return Err("too many --disk devices for PCI bus 0".to_string());
    }
    Ok(PciBdf::new(0, dev as u8, 0))
}
