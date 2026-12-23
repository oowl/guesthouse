// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Apple Silicon `Hypervisor.framework` backend (`cfg(all(target_os = "macos", target_arch = "aarch64"))`).

pub(crate) mod exit;
mod gic;
mod run;
mod stage2;

pub use gic::GicController;
pub use run::{VcpuManager, VcpuStartGuard};
pub use stage2::HvfStage2Mapper;

/// Eagerly resolves direct and weak-linked `Hypervisor.framework` symbols so no lazy `dlopen`
/// or dyld filesystem probe can occur after entering Seatbelt `(deny default)`.
pub fn preresolve_hvf_symbols() {
    let _ = guesthouse_hvf_sys::VmConfig::max_ipa_size();
    let _ = guesthouse_hvf_sys::sys::has_ipa_granule_symbols();
    let _ = guesthouse_hvf_sys::sys::has_wfi_time_symbol();
    let _ = guesthouse_hvf_sys::sys::has_invalidate_tlb_symbol();
    let _ = guesthouse_hvf_sys::sys::has_serror_symbols();
}

/// Force immediate exit of the given HVF vCPU handle IDs (`hv_vcpus_exit`).
pub fn exit_vcpus(vcpu_ids: &[u64]) {
    if !vcpu_ids.is_empty() {
        let _ = guesthouse_hvf_sys::Vm::exit_vcpus(vcpu_ids);
    }
}
