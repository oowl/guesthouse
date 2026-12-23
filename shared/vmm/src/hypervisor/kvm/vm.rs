// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux KVM system/VM handle, capability probing, in-kernel IRQCHIP/PIT2, and per-VM halt-poll.

use std::io;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::os::raw::c_ulong;
use std::sync::Arc;

use kvm_bindings::{KVM_API_VERSION, KVM_CAP_HALT_POLL, KVM_CAP_MULTI_ADDRESS_SPACE, kvm_enable_cap};
#[cfg(target_arch = "x86_64")]
use kvm_bindings::{KVM_PIT_SPEAKER_DUMMY, kvm_pit_config};
use kvm_ioctls::{Cap, Kvm, VmFd};

use super::clock::KvmVmClock;
#[cfg(target_arch = "x86_64")]
use super::hyperv::{KvmHypervCaps, KvmSynicBackend};
use super::ioevent::KvmIoeventRegistry;
use super::irq::KvmIrqChip;
#[cfg(target_arch = "x86_64")]
use super::irq::build_x86_irq_routing;
use super::kvm_err;
use super::memory::KvmStage2Mapper;
use crate::error::VmmError;

/// Linux UAPI `KVM_CAP_DEVICE_CTRL` (`uapi/linux/kvm.h`).
pub const KVM_CAP_DEVICE_CTRL_NUM: c_ulong = 89;
/// Linux UAPI `KVM_CAP_ARM_PSCI_0_2` (`uapi/linux/kvm.h`).
pub const KVM_CAP_ARM_PSCI_0_2_NUM: c_ulong = 102;
/// Linux UAPI `KVM_CAP_ARM_PMU_V3` (`uapi/linux/kvm.h`).
pub const KVM_CAP_ARM_PMU_V3_NUM: c_ulong = 126;
/// Linux UAPI `KVM_CAP_ARM_VM_IPA_SIZE` (`uapi/linux/kvm.h`).
pub const KVM_CAP_ARM_VM_IPA_SIZE_NUM: c_ulong = 165;
/// Linux UAPI `KVM_CAP_ARM_SVE` (`uapi/linux/kvm.h`).
pub const KVM_CAP_ARM_SVE_NUM: c_ulong = 170;

/// Host KVM capabilities probed from `/dev/kvm` (and the VM descriptor when supported).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct KvmCaps {
    /// `KVM_CAP_IRQCHIP`: in-kernel interrupt controller support.
    pub irqchip: bool,
    /// `KVM_CAP_IRQFD`: kernel `eventfd` interrupt injection support.
    pub irqfd: bool,
    /// `KVM_CAP_IOEVENTFD`: kernel `eventfd` MMIO/PIO doorbell support.
    pub ioeventfd: bool,
    /// `KVM_CAP_USER_MEMORY2`: `KVM_SET_USER_MEMORY_REGION2` ioctl support.
    pub user_memory2: bool,
    /// `KVM_CAP_ADJUST_CLOCK`: `KVM_GET_CLOCK` / `KVM_SET_CLOCK` support.
    pub adjust_clock: bool,
    /// `KVM_CAP_HALT_POLL`: per-VM `KVM_CAP_HALT_POLL` enablement support.
    pub halt_poll: bool,
    /// `KVM_CAP_X86_SMM`: x86 System Management Mode support.
    pub x86_smm: bool,
    /// `KVM_CAP_MULTI_ADDRESS_SPACE`: number of guest physical address spaces.
    pub multi_address_space: u32,
    /// `KVM_CAP_MAX_VCPUS` (falling back to `KVM_CAP_NR_VCPUS`).
    pub max_vcpus: u32,
    /// `KVM_CAP_NR_MEMSLOTS` (falling back to 32).
    pub max_memslots: u32,
    /// `KVM_CAP_MSI_DEVID`: `KVM_MSI_VALID_DEVID` flag supported in `KVM_SIGNAL_MSI`.
    pub msi_devid: bool,
    /// `KVM_CAP_DEVICE_CTRL`: `KVM_CREATE_DEVICE` ioctl support (required for ARM64 vGICv3 / ITS).
    pub device_ctrl: bool,
    /// `KVM_CAP_ARM_VM_IPA_SIZE`: max guest IPA address width in bits (0 on non-ARM64 or legacy 40-bit).
    pub arm_vm_ipa_size: u32,
    /// `KVM_CAP_ARM_PSCI_0_2`: in-kernel PSCI 0.2+ support on ARM64.
    pub arm_psci_0_2: bool,
    /// `KVM_CAP_ARM_PMU_V3`: in-kernel PMUv3 support on ARM64.
    pub arm_pmu_v3: bool,
    /// `KVM_CAP_ARM_SVE`: Scalable Vector Extension support on ARM64.
    pub arm_sve: bool,
}

impl KvmCaps {
    /// SMM requires a separate set of memory slots for accesses by the SMI handler.
    pub const fn supports_full_smm(&self) -> bool {
        self.x86_smm && self.multi_address_space >= 2
    }

    /// Query host capabilities directly from `/dev/kvm`.
    pub fn query(kvm: &Kvm) -> Self {
        Self {
            irqchip: kvm.check_extension(Cap::Irqchip),
            irqfd: kvm.check_extension(Cap::Irqfd),
            ioeventfd: kvm.check_extension(Cap::Ioeventfd),
            user_memory2: kvm.check_extension(Cap::UserMemory2),
            adjust_clock: kvm.check_extension(Cap::AdjustClock),
            halt_poll: kvm.check_extension_raw(KVM_CAP_HALT_POLL as c_ulong) > 0,
            x86_smm: query_x86_smm(kvm),
            multi_address_space: kvm.check_extension_raw(KVM_CAP_MULTI_ADDRESS_SPACE as c_ulong).max(0)
                as u32,
            max_vcpus: u32::try_from(kvm.get_max_vcpus()).unwrap_or(u32::MAX),
            max_memslots: u32::try_from(kvm.get_nr_memslots()).unwrap_or(u32::MAX),
            msi_devid: kvm.check_extension(Cap::MsiDevid),
            device_ctrl: kvm.check_extension_raw(KVM_CAP_DEVICE_CTRL_NUM) > 0,
            arm_vm_ipa_size: kvm.check_extension_raw(KVM_CAP_ARM_VM_IPA_SIZE_NUM).max(0) as u32,
            arm_psci_0_2: kvm.check_extension_raw(KVM_CAP_ARM_PSCI_0_2_NUM) > 0,
            arm_pmu_v3: kvm.check_extension_raw(KVM_CAP_ARM_PMU_V3_NUM) > 0,
            arm_sve: kvm.check_extension_raw(KVM_CAP_ARM_SVE_NUM) > 0,
        }
    }

    /// Refine system-level capabilities with VM-scoped `KVM_CHECK_EXTENSION` queries when
    /// `KVM_CAP_CHECK_EXTENSION_VM` is available.
    pub fn query_with_vm(kvm: &Kvm, vm: &VmFd) -> Self {
        let mut caps = Self::query(kvm);
        if kvm.check_extension(Cap::CheckExtensionVm) {
            caps.irqchip |= vm.check_extension(Cap::Irqchip);
            caps.irqfd |= vm.check_extension(Cap::Irqfd);
            caps.ioeventfd |= vm.check_extension(Cap::Ioeventfd);
            caps.user_memory2 |= vm.check_extension(Cap::UserMemory2);
            caps.adjust_clock |= vm.check_extension(Cap::AdjustClock);
            caps.halt_poll |= vm.check_extension_raw(KVM_CAP_HALT_POLL as c_ulong) > 0;
            #[cfg(target_arch = "x86_64")]
            {
                caps.x86_smm |= vm.check_extension(Cap::X86Smm);
            }
            caps.multi_address_space = caps
                .multi_address_space
                .max(vm.check_extension_raw(KVM_CAP_MULTI_ADDRESS_SPACE as c_ulong).max(0) as u32);
            caps.msi_devid |= vm.check_extension(Cap::MsiDevid);
            caps.device_ctrl |= vm.check_extension_raw(KVM_CAP_DEVICE_CTRL_NUM) > 0;
            caps.arm_vm_ipa_size =
                caps.arm_vm_ipa_size.max(vm.check_extension_raw(KVM_CAP_ARM_VM_IPA_SIZE_NUM).max(0) as u32);
            caps.arm_psci_0_2 |= vm.check_extension_raw(KVM_CAP_ARM_PSCI_0_2_NUM) > 0;
            caps.arm_pmu_v3 |= vm.check_extension_raw(KVM_CAP_ARM_PMU_V3_NUM) > 0;
            caps.arm_sve |= vm.check_extension_raw(KVM_CAP_ARM_SVE_NUM) > 0;
        }
        caps
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn query_x86_smm(kvm: &Kvm) -> bool {
    kvm.check_extension(Cap::X86Smm)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn query_x86_smm(_kvm: &Kvm) -> bool {
    false
}

/// Configuration for creating a [`KvmVm`] instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvmVmConfig {
    /// Create the in-kernel interrupt controller (`KVM_CREATE_IRQCHIP`).
    /// Defaults to `true` on `x86_64` (in-kernel LAPIC/IOAPIC/PIC).
    pub create_irqchip: bool,
    /// Create the in-kernel x86 8254 PIT (`KVM_CREATE_PIT2`). Requires `create_irqchip = true`.
    /// Defaults to `true` on `x86_64`, `false` on other architectures.
    pub create_pit2: bool,
    /// Flags passed to `KVM_CREATE_PIT2` (default: `KVM_PIT_SPEAKER_DUMMY` on `x86_64`).
    pub pit_flags: u32,
    /// Optional per-VM KVM halt-polling cap in nanoseconds (`KVM_CAP_HALT_POLL`).
    /// Pass `Some(0)` to disable halt-polling for minimal idle power/wakeups.
    pub halt_poll_ns: Option<u32>,
    /// Optional x86_64 3-page TSS guest physical address (`KVM_SET_TSS_ADDR`).
    pub tss_addr: Option<u64>,
    /// Optional x86_64 1-page identity map guest physical address (`KVM_SET_IDENTITY_MAP_ADDR`).
    pub identity_map_addr: Option<u64>,
    /// Optional ARM64 IPA width passed via `KVM_CREATE_VM` machine type (`KVM_VM_TYPE_ARM_IPA_SIZE`).
    pub ipa_bits: Option<u32>,
}

impl Default for KvmVmConfig {
    fn default() -> Self {
        #[cfg(target_arch = "x86_64")]
        let (create_irqchip, create_pit2, pit_flags) = (true, true, KVM_PIT_SPEAKER_DUMMY);
        #[cfg(not(target_arch = "x86_64"))]
        let (create_irqchip, create_pit2, pit_flags) = (false, false, 0);

        Self {
            create_irqchip,
            create_pit2,
            pit_flags,
            halt_poll_ns: None,
            tss_addr: None,
            identity_map_addr: None,
            ipa_bits: None,
        }
    }
}

/// Owned Linux KVM system handle and VM file descriptor with probed capabilities.
pub struct KvmVm {
    kvm: Kvm,
    vm_fd: Arc<VmFd>,
    caps: KvmCaps,
}

impl KvmVm {
    /// Open `/dev/kvm`, verify the KVM API version, create a VM, and apply `config`.
    pub fn new(config: KvmVmConfig) -> Result<Self, VmmError> {
        let kvm = Kvm::new().map_err(kvm_err)?;
        Self::from_kvm(kvm, config)
    }

    /// Adopt a pre-opened `/dev/kvm` file descriptor (passed into a jailed `guesthouse-vmm`
    /// process so the VMM never calls `open("/dev/kvm")` after entering Landlock/seccomp).
    pub fn from_kvm_fd(fd: OwnedFd, config: KvmVmConfig) -> Result<Self, VmmError> {
        let raw = fd.into_raw_fd();
        // SAFETY: `raw` is a valid, exclusively owned `/dev/kvm` descriptor transferred via
        // `OwnedFd::into_raw_fd`; `Kvm` takes ownership and closes it on drop.
        let kvm = unsafe { Kvm::from_raw_fd(raw) };
        Self::from_kvm(kvm, config)
    }

    fn from_kvm(kvm: Kvm, config: KvmVmConfig) -> Result<Self, VmmError> {
        let api_version = kvm.get_api_version();
        if api_version < 0 {
            return Err(VmmError::from(io::Error::last_os_error()));
        }
        if api_version as u32 != KVM_API_VERSION {
            return Err(VmmError::unsupported(format!(
                "unsupported KVM API version {api_version} (expected {KVM_API_VERSION})"
            )));
        }

        if config.create_pit2 && !config.create_irqchip {
            return Err(VmmError::bad_argument(
                "KVM_CREATE_PIT2 requires in-kernel IRQCHIP (create_irqchip = true)",
            ));
        }

        let vm_fd = {
            #[cfg(target_arch = "aarch64")]
            {
                let host_ipa_cap = if config.ipa_bits.is_some() {
                    kvm.check_extension_raw(KVM_CAP_ARM_VM_IPA_SIZE_NUM)
                } else {
                    0
                };
                match resolve_arm64_vm_type(config.ipa_bits, host_ipa_cap)? {
                    Some(vm_type) => kvm.create_vm_with_type(vm_type).map_err(kvm_err)?,
                    None => kvm.create_vm().map_err(kvm_err)?,
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                kvm.create_vm().map_err(kvm_err)?
            }
        };
        let caps = KvmCaps::query_with_vm(&kvm, &vm_fd);

        #[cfg(target_arch = "x86_64")]
        {
            if let Some(tss_addr) = config.tss_addr {
                let offset = usize::try_from(tss_addr)
                    .map_err(|_| VmmError::bad_argument("KVM TSS address overflows usize"))?;
                vm_fd.set_tss_address(offset).map_err(kvm_err)?;
            }
            if let Some(ident_addr) = config.identity_map_addr {
                vm_fd.set_identity_map_address(ident_addr).map_err(kvm_err)?;
            }
        }

        if config.create_irqchip {
            if !caps.irqchip {
                return Err(VmmError::unsupported("KVM_CAP_IRQCHIP is not supported by host kernel"));
            }
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            vm_fd.create_irq_chip().map_err(kvm_err)?;
            // Replace KVM's identity routing before PIT2 can generate timer interrupts.
            #[cfg(target_arch = "x86_64")]
            vm_fd.set_gsi_routing(&build_x86_irq_routing(&[])?).map_err(kvm_err)?;
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            return Err(VmmError::unsupported("KVM_CREATE_IRQCHIP is unsupported on this architecture"));
        }

        if config.create_pit2 {
            #[cfg(target_arch = "x86_64")]
            {
                if !kvm.check_extension(Cap::Pit2) {
                    return Err(VmmError::unsupported("KVM_CAP_PIT2 is not supported by host kernel"));
                }
                let pit_cfg = kvm_pit_config { flags: config.pit_flags, ..Default::default() };
                vm_fd.create_pit2(pit_cfg).map_err(kvm_err)?;
            }
            #[cfg(not(target_arch = "x86_64"))]
            return Err(VmmError::unsupported("KVM_CREATE_PIT2 is only available on x86_64"));
        }

        if let Some(halt_poll_ns) = config.halt_poll_ns {
            enable_halt_poll_cap(&vm_fd, halt_poll_ns, caps.halt_poll)?;
        }

        Ok(Self { kvm, vm_fd: Arc::new(vm_fd), caps })
    }

    /// Underlying shared KVM VM file descriptor.
    #[inline]
    pub fn vm_fd(&self) -> &Arc<VmFd> {
        &self.vm_fd
    }

    /// Underlying `/dev/kvm` system handle.
    #[inline]
    pub fn kvm(&self) -> &Kvm {
        &self.kvm
    }

    /// Probed KVM host/VM capabilities.
    #[inline]
    pub const fn caps(&self) -> KvmCaps {
        self.caps
    }

    /// Query the host's Hyper-V capabilities using the existing system descriptor.
    #[cfg(target_arch = "x86_64")]
    pub fn probe_hyperv_caps(&self) -> KvmHypervCaps {
        KvmSynicBackend::probe_caps(&self.kvm)
    }

    /// Configure the x86_64 3-page TSS region (`KVM_SET_TSS_ADDR`) before creating vCPUs.
    #[cfg(target_arch = "x86_64")]
    pub fn set_tss_address(&self, addr: u64) -> Result<(), VmmError> {
        let offset =
            usize::try_from(addr).map_err(|_| VmmError::bad_argument("KVM TSS address overflows usize"))?;
        self.vm_fd.set_tss_address(offset).map_err(kvm_err)
    }

    /// Configure the x86_64 1-page identity map region (`KVM_SET_IDENTITY_MAP_ADDR`) before creating vCPUs.
    #[cfg(target_arch = "x86_64")]
    pub fn set_identity_map_address(&self, addr: u64) -> Result<(), VmmError> {
        self.vm_fd.set_identity_map_address(addr).map_err(kvm_err)
    }

    /// Update the per-VM KVM halt-poll cap (`KVM_CAP_HALT_POLL`) in nanoseconds.
    pub fn set_halt_poll_ns(&self, halt_poll_ns: u32) -> Result<(), VmmError> {
        enable_halt_poll_cap(&self.vm_fd, halt_poll_ns, self.caps.halt_poll)
    }

    /// Create a [`KvmStage2Mapper`] bound to this VM's file descriptor and slot capacity.
    pub fn stage2_mapper(&self) -> KvmStage2Mapper {
        KvmStage2Mapper::new(Arc::clone(&self.vm_fd), self.caps.max_memslots, self.caps.user_memory2)
    }

    /// Create a [`KvmIrqChip`] bound to this VM's file descriptor and MSI capabilities.
    pub fn irq_chip(&self) -> KvmIrqChip {
        KvmIrqChip::new(Arc::clone(&self.vm_fd), self.caps.msi_devid)
    }

    /// Create a [`KvmIoeventRegistry`] bound to this VM's file descriptor.
    pub fn ioevent_registry(&self) -> KvmIoeventRegistry {
        KvmIoeventRegistry::new(Arc::clone(&self.vm_fd))
    }

    /// Create a [`KvmVmClock`] bound to this VM's file descriptor.
    pub fn vm_clock(&self) -> KvmVmClock {
        KvmVmClock::new(Arc::clone(&self.vm_fd), self.caps.adjust_clock)
    }
}

/// Validate an optional ARM64 guest IPA width and resolve the `KVM_CREATE_VM` machine type.
///
/// Returns `Ok(None)` when default machine type `0` (`kvm.create_vm()`) should be used, including
/// legacy ARM64 kernels where `KVM_CAP_ARM_VM_IPA_SIZE == 0` and the caller requested `40` bits.
#[cfg(any(target_arch = "aarch64", test))]
fn resolve_arm64_vm_type(ipa_bits: Option<u32>, host_ipa_cap: i32) -> Result<Option<u64>, VmmError> {
    let Some(ipa_bits) = ipa_bits else {
        return Ok(None);
    };
    if !(32..=52).contains(&ipa_bits) {
        return Err(VmmError::bad_argument(format!(
            "unsupported ARM64 IPA width {ipa_bits} (expected 32..=52)"
        )));
    }
    if host_ipa_cap <= 0 {
        if ipa_bits == 40 {
            return Ok(None);
        }
        return Err(VmmError::unsupported(format!(
            "KVM_CAP_ARM_VM_IPA_SIZE is unsupported by host kernel; cannot select {ipa_bits}-bit \
             IPA (only legacy 40-bit is available)"
        )));
    }
    Ok(Some(u64::from(ipa_bits)))
}

/// Enable `KVM_CAP_HALT_POLL` on `vm_fd` with `halt_poll_ns` nanoseconds.
pub(crate) fn enable_halt_poll_cap(
    vm_fd: &VmFd,
    halt_poll_ns: u32,
    cap_advertised: bool,
) -> Result<(), VmmError> {
    let cap = kvm_enable_cap {
        cap: KVM_CAP_HALT_POLL,
        args: [u64::from(halt_poll_ns), 0, 0, 0],
        ..Default::default()
    };
    vm_fd.enable_cap(&cap).map_err(|err| {
        if !cap_advertised && matches!(err.errno(), libc::EINVAL | libc::ENOSYS) {
            VmmError::unsupported("KVM_CAP_HALT_POLL is not supported by host kernel")
        } else {
            kvm_err(err)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm64_vm_type_allows_up_to_52_bits_and_handles_legacy_cap_zero() {
        assert_eq!(resolve_arm64_vm_type(None, 0), Ok(None));
        assert_eq!(resolve_arm64_vm_type(None, 48), Ok(None));
        assert_eq!(resolve_arm64_vm_type(Some(32), 48), Ok(Some(32)));
        assert_eq!(resolve_arm64_vm_type(Some(40), 48), Ok(Some(40)));
        assert_eq!(resolve_arm64_vm_type(Some(48), 48), Ok(Some(48)));
        assert_eq!(resolve_arm64_vm_type(Some(52), 52), Ok(Some(52)));

        // Legacy kernels reporting KVM_CAP_ARM_VM_IPA_SIZE == 0 support only fixed 40-bit via type 0.
        assert_eq!(resolve_arm64_vm_type(Some(40), 0), Ok(None));
        assert!(matches!(resolve_arm64_vm_type(Some(48), 0), Err(VmmError::Unsupported(_))));
        assert!(matches!(resolve_arm64_vm_type(Some(52), 0), Err(VmmError::Unsupported(_))));
        assert!(matches!(resolve_arm64_vm_type(Some(36), 0), Err(VmmError::Unsupported(_))));

        assert!(matches!(resolve_arm64_vm_type(Some(31), 52), Err(VmmError::BadArgument(_))));
        assert!(matches!(resolve_arm64_vm_type(Some(53), 52), Err(VmmError::BadArgument(_))));
    }
}
