// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Q35 PC platform, vCPU state and boot protocols. Only the KVM ABI adapters
//! require a Linux x86_64 host.

pub mod acpi;
pub mod boot;
pub mod cmos;
pub mod cpuid;
pub mod hyperv;
pub mod igvm_params;
pub mod layout;
pub mod msrs;
pub mod pflash;
pub mod pit;
pub mod pm;
pub mod q35;
pub mod serial;
pub mod smm;
pub mod tpm_ppi;

pub use acpi::{X86AcpiConfig, X86VmbusAcpiConfig, build_acpi_tables as build_x86_acpi_tables};
pub use boot::{
    DirectLinuxBootInfo, build_fw_cfg_e820, install_direct_boot_acpi, load_direct_linux_bzimage,
    load_direct_linux_bzimage_with_acpi,
};
pub use cmos::CmosRtc;
pub use cpuid::{CpuidEntry, filter_cpuid_entries};
pub use hyperv::{
    HYPERV_DEFAULT_SPINLOCKS, HYPERV_DEFAULT_VENDOR_ID, HypervConfig, build_hyperv_cpuid_entries,
    merge_hyperv_cpuid,
};
pub use igvm_params::{clear_igvm_parameter_areas, igvm_parameter_areas};
pub use layout::*;
pub use msrs::default_boot_msrs;
pub use pflash::{X86PFlash, X86PFlashBacking};
pub use pit::{I8254Pit, PitSpeakerPort};
pub use pm::{FwCfgPio, Ich9PmDevice, PciLegacyConfigPio, ResetControlPort, x86_acpi_ged};
pub use q35::{Ich9LpcBridge, Q35HostBridge};
pub use serial::{Com1Serial, Com1SerialSocket};
pub use smm::{
    ApmSmiPort, NoopSmiInjector, NoopSmmMemoryController, PORT_APM_CTRL, PORT_APM_STS, SMI_FEATURE_BROADCAST,
    SmiInjector, SmiTarget, SmmCoordinator, SmmMemoryController, SmmMemoryLayout, X86_SMRAM_ASEG_BASE,
    X86_SMRAM_ASEG_SIZE, current_vcpu_in_smm, current_vcpu_index, with_vcpu_smm_context,
};
pub use tpm_ppi::{TPM_PPI_CONFIG_FILE, TpmPpi, tpm_ppi_config};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use cpuid::{cpuid_from_kvm, cpuid_to_kvm};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use msrs::{linux_long_mode_vcpu_state, ovmf_reset_vcpu_state};

#[cfg(test)]
mod tests;
