// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 ACPI 6.4+ table generator, AML bytecode encoder, and QEMU
//! `bios-linker-loader` emitter for `guesthouse-vmm`.
//!
//! Exposes `etc/acpi/tables`, `etc/acpi/rsdp`, and `etc/table-loader` through
//! [`crate::devices::FwCfg`] so EDK2 `ArmVirtQemu` `AcpiPlatformDxe` installs
//! the full hardware-reduced ACPI table set for both Linux ARM64 (`acpi=force`
//! / UEFI ACPI) and Windows 11 ARM64 guests.

pub mod aml;
pub mod loader;
pub mod tables;

#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use tests::assert_its_pci_window;

use crate::acpi::loader::{ACPI_LOADER_FILE, ACPI_RSDP_FILE, ACPI_TABLES_FILE};

/// ARM64 GICv3 MSI delivery descriptor emitted in MADT (and optional IORT).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum AcpiGicMsiMode {
    /// GICv2m MSI frame (`MADT` type `0x0D`, used on macOS Apple Silicon HVF).
    #[default]
    MsiFrame,
    /// GICv3 Interrupt Translation Service (`MADT` type `0x0F` + `IORT` table, used on Linux KVM).
    Its {
        /// GIC ITS Translation ID (`0` for single-ITS topologies).
        its_id: u32,
        /// GIC ITS physical base IPA (64 KiB aligned; defaults to [`crate::layout::GIC_ITS_BASE`]).
        base_addr: u64,
    },
}

/// Optional ARM64 Hyper-V / VMBus ACPI exposure.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Arm64HypervAcpiConfig {
    /// GIC INTID (PPI `16..=31` or SPI `32..=1019`) advertised in DSDT `VMBS._CRS`.
    pub vmbus_gsi: u32,
    /// 64-bit guest physical MMIO window base advertised for VMBus / GPU-PV allocations.
    pub mmio_base: u64,
    /// 64-bit guest physical MMIO window size in bytes (must be non-zero).
    pub mmio_size: u64,
}

/// Guest hardware configuration used to generate ACPI tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpiConfig {
    /// Number of guest vCPUs (`1..=256`).
    pub num_cpus: u32,
    /// Guest RAM size in bytes.
    pub ram_size: u64,
    /// Whether to expose the TPM 2.0 CRB ACPI table (`TPM2`) and DSDT device (`TPM0` / `MSFT0101`).
    pub tpm_enabled: bool,
    /// GICv3 MSI delivery model (`MsiFrame` for macOS HVF, `Its` for Linux KVM ARM64).
    pub gic_msi: AcpiGicMsiMode,
    /// Host-selected IPA memory map (`IPA36` or `IPA40` on HVF, up to 48 bits on KVM).
    pub ipa_layout: crate::layout::IpaLayout,
    /// Optional Hyper-V / VMBus ACPI table configuration (`"MsHyperV"` FADT + DSDT `VMOD`/`VMBS`).
    pub hyperv: Option<Arm64HypervAcpiConfig>,
}

impl Default for AcpiConfig {
    fn default() -> Self {
        Self {
            num_cpus: 1,
            ram_size: 256 * 1024 * 1024,
            tpm_enabled: false,
            gic_msi: AcpiGicMsiMode::MsiFrame,
            ipa_layout: crate::layout::IpaLayout::IPA40,
            hyperv: None,
        }
    }
}

/// Generated `fw_cfg` blobs for EDK2 `AcpiPlatformDxe` / QEMU `bios-linker-loader`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpiBlobs {
    /// Payload for `fw_cfg` file `"etc/acpi/tables"`.
    pub tables: Vec<u8>,
    /// Payload for `fw_cfg` file `"etc/acpi/rsdp"`.
    pub rsdp: Vec<u8>,
    /// Payload for `fw_cfg` file `"etc/table-loader"`.
    pub loader: Vec<u8>,
}

/// Build the complete ARM64 ACPI 6.4+ table blob, RSDP, and `bios-linker-loader` script.
pub fn build_acpi_tables(cfg: &AcpiConfig) -> AcpiBlobs {
    tables::build_all(cfg)
}

/// Register `"etc/acpi/tables"`, `"etc/acpi/rsdp"`, and `"etc/table-loader"` in `fw_cfg`.
pub fn install_fw_cfg(fw_cfg: &crate::devices::FwCfg, blobs: &AcpiBlobs) {
    fw_cfg.add_file(ACPI_TABLES_FILE, blobs.tables.clone());
    fw_cfg.add_file(ACPI_RSDP_FILE, blobs.rsdp.clone());
    fw_cfg.add_file(ACPI_LOADER_FILE, blobs.loader.clone());
}
