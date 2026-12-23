// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Warm reset of the assembled Q35 machine inside the running process.
//!
//! The launcher, the helpers and the GPU daemon hold sockets, shared memory and `irqfd`s of this
//! process, and firmware reboots a new machine on its first start. So a reset keeps the VM, its
//! threads and every descriptor, and works from inside the jail without opening anything.

use std::time::{Duration, Instant};

use super::AssembledQ35Platform;
use super::boot::X86Boot;
use crate::error::VmmError;
use crate::hypervisor::kvm::reset::{KvmChipState, ResetCause};
use crate::hypervisor::kvm::{KvmVcpuManager, KvmVm};
use crate::mem::GuestMemory;
use crate::psci::ExitReason;

/// Longer than any device handler may keep a vCPU busy (`swtpm` alone gets 5 s per command).
const RESET_PHASE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long all devices and the GPU daemon together get to let go of guest RAM.
const QUIET_TIMEOUT: Duration = Duration::from_secs(10);
/// A guest can reset in a loop. After this many lines only every power of two is logged.
const LOGGED_RESETS: u64 = 32;

impl AssembledQ35Platform {
    /// Return every device to power-on state. Requires all vCPUs parked. Every interrupt line is
    /// low afterwards, and no device starts anything new. What a disc drive or the GPU had under
    /// way can still land in guest RAM until [`Self::wait_quiet`] has returned.
    pub(super) fn reset(&self) -> Result<(), VmmError> {
        // Paravirtual channels first: their rings live in guest RAM and their workers would
        // take the PCI reset below for guest activity. The GPU daemon gets its Reset event, and
        // answers it while the rest is reset.
        if let Some(vmbus) = &self.vmbus {
            vmbus.reset();
        }
        // Unmaps all BARs with their memory slots and ioeventfds, then resets each function.
        // NVMe and virtio wait for their I/O there, the AHCI doesn't. The host bridge reopens SMRAM, wiping what was closed.
        self.pci_bus.reset_all();
        if let Some(smm) = &self.smm
            && !smm.is_power_on_layout()
        {
            return Err(VmmError::hypervisor("SMRAM could not be reopened"));
        }
        if let Some(ramfb) = &self.ramfb {
            ramfb.reset();
        }
        // Port devices: fw_cfg, COM1, RTC, PM and SMI registers, PCI address latch, port B.
        self.pio.reset_all();
        // Fixed MMIO devices: TPM, GED, and the variable flash, which is also written back.
        self.mmio.reset_all();
        Ok(())
    }

    /// After [`Self::reset`], wait until nothing the last guest started can still reach guest RAM:
    /// neither a device here, nor a GPU worker or the GPU daemon, nor the card for them. An error
    /// says that this is not certain, and the next guest must not start in this RAM then.
    /// Passed-through USB devices need no wait, as they transfer into buffers of ours.
    pub(super) fn wait_quiet(&self, cancelled: impl Fn() -> bool) -> Result<(), VmmError> {
        let deadline = Instant::now() + QUIET_TIMEOUT;
        self.pci_bus.wait_quiet(QUIET_TIMEOUT).map_err(VmmError::hypervisor)?;
        for channel in [&self.gpupv_global, &self.gpupv_vgpu].into_iter().flatten() {
            channel.wait_at_rest(deadline, &cancelled).map_err(VmmError::hypervisor)?;
        }
        Ok(())
    }

    /// Clear guest RAM if the OS asked for that through the TPM's memory clear interface. Call
    /// after [`Self::wait_quiet`] and before anything is loaded into RAM.
    ///
    /// This is guest RAM only. Not cleared are the card's memory, which the GPU daemon or worker has
    /// given back to the host's driver by now, and the shared memory of the Kosm bus, which belongs
    /// to its hubs on the host and which the next guest finds in the BARs as the last one left it.
    pub(super) fn clear_memory_if_requested(&self, mem: &GuestMemory) {
        if self.tpm_ppi.as_ref().is_some_and(|ppi| ppi.memory_clear_requested()) {
            let started = Instant::now();
            let mib = mem.zero_all() >> 20;
            eprintln!(
                "guesthouse-vmm: cleared {mib} MiB of guest RAM in {} ms, as the guest asked",
                started.elapsed().as_millis()
            );
        }
    }
}

/// Parts of the machine a reset needs besides the platform devices.
pub(super) struct WarmReset<'a> {
    pub(super) platform: &'a AssembledQ35Platform,
    pub(super) chips: &'a KvmChipState,
    pub(super) vm: &'a KvmVm,
    pub(super) boot: &'a X86Boot,
    pub(super) mem: &'a GuestMemory,
}

impl WarmReset<'_> {
    fn reset_machine(&self, cancelled: impl Fn() -> bool) -> Result<(), VmmError> {
        self.platform.reset()?;
        self.platform.wait_quiet(cancelled)?;
        self.platform.clear_memory_if_requested(self.mem);
        // Only now that no device drives a line: KVM would deliver it into the fresh chips.
        self.chips.restore(self.vm.vm_fd())?;
        self.boot.reload(self.mem).map_err(|e| VmmError::hypervisor(format!("reload boot payload: {e}")))
    }

    /// Run the VM to its end on the calling thread, restarting it whenever a reset is due. `restarted` is
    /// called after each restart.
    pub(super) fn run_until_exit(&self, vcpus: &KvmVcpuManager, restarted: impl Fn()) -> ExitReason {
        let mut resets = 0u64;
        while let Some(cause) = vcpus.wait_for_reset() {
            let started = Instant::now();
            let coordinator = vcpus.coordinator();
            let result = coordinator
                .perform_reset(RESET_PHASE_TIMEOUT, || self.reset_machine(|| coordinator.is_shutting_down()));
            match result {
                Ok(()) => {
                    resets += 1;
                    log_reset(resets, &cause, started.elapsed());
                    restarted();
                }
                // Shut down meanwhile. The latched reason stands.
                Err(_) if vcpus.coordinator().is_shutting_down() => {}
                // The machine is in no state to run, but its owner can still start it afresh.
                Err(err) => {
                    eprintln!("guesthouse-vmm: restart in place failed ({cause}): {err}");
                    vcpus.request_shutdown(ExitReason::Reset);
                }
            }
        }
        vcpus.wait()
    }
}

fn log_reset(count: u64, cause: &ResetCause, took: Duration) {
    if count <= LOGGED_RESETS || count.is_power_of_two() {
        eprintln!("guesthouse-vmm: VM restarted in place, #{count} after {} ms ({cause})", took.as_millis());
    }
}

/// One line on why the process ends. The exit status alone cannot tell a guest that powered off
/// from a `quit`.
pub(super) fn log_exit(reason: &ExitReason) {
    let why = match reason {
        ExitReason::PowerOff => "guest power off",
        ExitReason::Reset => "guest reset, to be started again",
        ExitReason::Quit => "quit requested",
        ExitReason::Fatal(msg) => msg,
    };
    eprintln!("guesthouse-vmm: VM stopped ({why})");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use super::super::{Q35HypervPlatformDeps, assemble_q35_platform};
    use super::*;
    use crate::arch::x86_64::layout::{
        PORT_CMOS_BASE, PORT_COM1_BASE, PORT_FW_CFG_BASE, PORT_PCI_CFG_BASE, PORT_PM_BASE, PORT_SPEAKER,
        X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX, X86_PCIE_ECAM_BASE, X86_TPM_CRB_BASE,
        X86_TPM_PPI_BASE,
    };
    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController, PORT_APM_CTRL};
    use crate::machine::{DiskController, DiskCowMode, DiskSpec, MachineConfig};
    use crate::mem::FakeStage2Mapper;
    use crate::pci::PciBdf;
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventRegistry, IrqChip, MsiMessage};

    #[derive(Default)]
    struct Lines(Mutex<BTreeSet<u32>>);

    impl IrqChip for Lines {
        fn set_irq_line(&self, gsi: u32, level: bool) -> Result<(), VmmError> {
            let mut high = self.0.lock().unwrap();
            if level {
                high.insert(gsi)
            } else {
                high.remove(&gsi)
            };
            Ok(())
        }
        fn send_msi_message(&self, _: MsiMessage) -> Result<(), VmmError> {
            Ok(())
        }
    }

    fn functions() -> impl Iterator<Item = PciBdf> {
        (0..32).flat_map(|dev| (0..2).map(move |func| PciBdf::new(0, dev, func)))
    }

    fn cfg_addr(bdf: PciBdf, reg: u16) -> u64 {
        X86_PCIE_ECAM_BASE + PciEcamDevice::encode_offset(bdf, reg)
    }

    /// Registers a guest can read without side effects.
    fn visible_state(p: &AssembledQ35Platform) -> Vec<(String, u64)> {
        let mut state = Vec::new();
        for bdf in functions() {
            for reg in (0..256).step_by(4) {
                state.push((format!("{bdf:?} {reg:#x}"), p.mmio.read(cfg_addr(bdf, reg), 4).unwrap()));
            }
        }
        let mut port =
            |port: u16, size| state.push((format!("port {port:#x}"), p.pio.read(port, size).into()));
        for reg in [1, 3, 4, 7] {
            port(PORT_COM1_BASE + reg, 1);
        }
        for reg in [0, 4, 0x30, 0x34] {
            port(PORT_PM_BASE + reg, 4);
        }
        port(PORT_CMOS_BASE, 1);
        port(PORT_PCI_CFG_BASE, 4);
        port(PORT_PCI_CFG_BASE + 1, 1);
        port(PORT_APM_CTRL, 2);
        for reg in (0..0x80).step_by(4).chain([0x80, 0x84]) {
            state.push((format!("tpm {reg:#x}"), p.mmio.read(X86_TPM_CRB_BASE + reg, 4).unwrap()));
        }
        state
    }

    /// Run TPM2_Startup(CLEAR) through the CRB and return its response code.
    fn tpm_startup(p: &AssembledQ35Platform) -> u32 {
        let cmd = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x44, 0, 0];
        for (i, byte) in cmd.into_iter().enumerate() {
            p.mmio.write(X86_TPM_CRB_BASE + 0x80 + i as u64, 1, byte);
        }
        p.mmio.write(X86_TPM_CRB_BASE + 0x08, 4, 1); // Request locality 0
        p.mmio.write(X86_TPM_CRB_BASE + 0x4c, 4, 1); // Start
        (p.mmio.read(X86_TPM_CRB_BASE + 0x86, 4).unwrap() as u32).swap_bytes()
    }

    #[test]
    fn reset_returns_every_visible_register_to_power_on_and_lowers_all_lines() {
        for smm_enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let disk = |name: &str, controller| {
                let path = dir.path().join(name);
                fs::write(&path, vec![0u8; 64 * 1024]).unwrap();
                DiskSpec { controller: Some(controller), ..DiskSpec::from_path(path) }
            };
            let cfg = MachineConfig {
                run_dir: dir.path().to_path_buf(),
                memory_mb: 64,
                code_path: PathBuf::from("/fw/OVMF_CODE.fd"),
                disks: vec![disk("a", DiskController::Nvme), disk("b", DiskController::Virtio)],
                disk_cow: DiskCowMode::Off,
                no_net: true,
                tpm_builtin: true,
                ..MachineConfig::default()
            };
            let mem = GuestMemory::new_split(
                X86_LOW_RAM_BASE,
                X86_LOW_RAM_MAX as usize,
                X86_HIGH_RAM_BASE,
                32 << 20,
            );
            let mem = Arc::new(mem.unwrap());
            let lines = Arc::new(Lines::default());
            let p = assemble_q35_platform(
                &cfg,
                Arc::clone(&mem),
                Arc::clone(&lines) as Arc<dyn IrqChip>,
                Arc::new(FakeStage2Mapper::new()),
                Arc::new(FakeIoeventRegistry::new()),
                Arc::new(|| 0),
                Arc::new(|| {}),
                Arc::new(|| {}),
                None,
                None,
                false,
                smm_enabled,
                Arc::new(NoopSmmMemoryController),
                Arc::new(NoopSmiInjector),
                Q35HypervPlatformDeps::for_test(None),
            )
            .unwrap();
            let power_on = visible_state(&p);

            for _ in 0..2 {
                assert_eq!(tpm_startup(&p), 0);
                assert_ne!(tpm_startup(&p), 0, "a started TPM refuses TPM2_Startup");
                for bdf in functions() {
                    for reg in (0..256).step_by(4) {
                        p.mmio.write(cfg_addr(bdf, reg), 4, 0xffff_ffff);
                    }
                }
                for (port, size, value) in [
                    (PORT_COM1_BASE + 7, 1, 0x5a),
                    (PORT_COM1_BASE + 1, 1, 2), // THR empty interrupt
                    (PORT_PM_BASE, 4, 1 << 24), // Power button enable
                    (PORT_PM_BASE + 0x30, 4, 1),
                    (PORT_APM_CTRL, 2, 0xf1f1), // ACPI_ENABLE
                    (PORT_CMOS_BASE, 1, 0x0b),
                    (PORT_CMOS_BASE + 1, 1, 0x86), // SET freezes the clock
                    (PORT_SPEAKER, 1, 3),
                    (PORT_PCI_CFG_BASE, 4, 0x8000_1234),
                    (PORT_PCI_CFG_BASE + 1, 1, 2),
                    (PORT_FW_CFG_BASE, 2, 0x19),
                ] {
                    p.pio.write(port, size, value);
                }
                p.pio.write(PORT_PM_BASE + 4, 2, 1); // SCI_EN with SMM
                p.ich9_pm.power_button();
                p.acpi_ged.trigger_powerdown();
                assert_ne!(visible_state(&p), power_on);
                assert!(lines.0.lock().unwrap().len() >= 3, "COM1, SCI and GED drive their lines");

                // The physical presence request is for the firmware that starts now, and the
                // memory clear request for the reset itself.
                const REQUEST: u64 = X86_TPM_PPI_BASE + 0x109;
                const MEMORY_CLEAR: u64 = X86_TPM_PPI_BASE + 0x15a;
                p.mmio.write(REQUEST, 4, 5);

                p.reset().unwrap();
                p.wait_quiet(|| false).unwrap();
                assert_eq!(p.mmio.read(REQUEST, 4), Some(5));
                for (clear, left) in [(0x10, 0x5ec2e7), (0x01, 0)] {
                    mem.write_u32_le(0xa_1000, 0x5ec2e7).unwrap();
                    mem.write_u32_le((32 << 20) - 4, 0x5ec2e7).unwrap();
                    p.mmio.write(MEMORY_CLEAR, 1, clear);
                    p.clear_memory_if_requested(&mem);
                    assert_eq!(mem.read_u32_le(0xa_1000), Some(left));
                    assert_eq!(mem.read_u32_le((32 << 20) - 4), Some(left));
                    assert_eq!(p.mmio.read(MEMORY_CLEAR, 1), Some(clear), "stands until withdrawn");
                }
                for (now, then) in visible_state(&p).iter().zip(&power_on) {
                    assert_eq!(now, then, "smm={smm_enabled}");
                }
                assert!(lines.0.lock().unwrap().is_empty(), "{:?}", lines.0.lock().unwrap());
                assert_eq!(p.acpi_ged.pending_events(), 0);
                // Selector zero is the signature, read from its start.
                assert_eq!(p.pio.read(PORT_FW_CFG_BASE + 1, 1), u32::from(b'Q'));
                p.pio.write(PORT_FW_CFG_BASE, 2, 0);
            }
        }
    }
}
