// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 platform peripherals for `guesthouse-vmm`: PL011 UART, PL031 RTC,
//! QEMU-compatible `fw_cfg` MMIO+DMA, PL061 GPIO / DT powerdown, ACPI GED (`ACPI0013`),
//! and TCG PTP TPM 2.0 CRB (`MSFT0101`).

pub mod acpi_ged;
pub mod capped_log;
pub mod fw_cfg;
pub mod ged;
#[cfg(target_os = "linux")]
pub mod gpupv;
pub mod pl011;
pub mod pl031;
pub mod ramfb;
pub mod tpm_crb;
pub mod vmbus;

pub use acpi_ged::{ACPI_GED_EVT_PWRBTN, AcpiGed};
pub use fw_cfg::FwCfg;
pub use ged::Ged;
pub use pl011::Pl011;
pub use pl031::Pl031;
pub use tpm_crb::{BuiltinTpm2Backend, SwtpmBackend, TpmBackend, TpmCrb};
