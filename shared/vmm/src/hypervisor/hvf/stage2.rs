// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Apple Silicon `Hypervisor.framework` Stage-2 guest physical memory mapper (`hv_vm_map` /
//! `hv_vm_unmap`).

use std::sync::Arc;

use guesthouse_hvf_sys::{MemoryFlags, Vm};

use crate::error::VmmError;
use crate::hypervisor::Stage2Mapper;
use crate::layout::{IPA_LIMIT, host_page_size};

/// Live Hypervisor.framework [`Stage2Mapper`] backed by `hv_vm_map` / `hv_vm_unmap`.
pub struct HvfStage2Mapper {
    vm: Arc<Vm>,
    ipa_limit: u64,
}

impl HvfStage2Mapper {
    pub fn new(vm: Arc<Vm>) -> Self {
        Self::with_ipa_limit(vm, IPA_LIMIT)
    }

    pub fn with_ipa_limit(vm: Arc<Vm>, ipa_limit: u64) -> Self {
        Self { vm, ipa_limit }
    }
}

impl Stage2Mapper for HvfStage2Mapper {
    fn map(&self, host_ptr: *mut u8, ipa: u64, size: usize, writable: bool) -> Result<(), VmmError> {
        let page_usize = host_page_size();
        let page = page_usize as u64;
        if host_ptr.is_null()
            || size == 0
            || !(host_ptr as usize).is_multiple_of(page_usize)
            || !ipa.is_multiple_of(page)
            || !(size as u64).is_multiple_of(page)
        {
            return Err(VmmError::bad_argument(format!(
                "Stage-2 map requires non-null {page_usize}-byte aligned host_ptr/ipa/size (ipa=0x{ipa:x}, size=0x{size:x})"
            )));
        }
        let end = ipa
            .checked_add(size as u64)
            .ok_or_else(|| VmmError::bad_argument("Stage-2 map IPA range overflow"))?;
        if end > self.ipa_limit {
            return Err(VmmError::bad_argument(format!(
                "Stage-2 map end 0x{end:x} exceeds IPA limit 0x{:x}",
                self.ipa_limit
            )));
        }
        let flags = if writable { MemoryFlags::READ_WRITE } else { MemoryFlags::READ };
        // SAFETY: alignment and bounds validated; caller upholds backing lifetime per `Stage2Mapper`.
        unsafe { self.vm.map(host_ptr.cast(), ipa, size, flags).map_err(VmmError::from) }
    }

    fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
        let page_usize = host_page_size();
        let page = page_usize as u64;
        if size == 0 || !ipa.is_multiple_of(page) || !(size as u64).is_multiple_of(page) {
            return Err(VmmError::bad_argument(format!(
                "Stage-2 unmap requires non-zero {page_usize}-byte aligned ipa/size (ipa=0x{ipa:x}, size=0x{size:x})"
            )));
        }
        self.vm.unmap(ipa, size).map_err(VmmError::from)
    }
}
