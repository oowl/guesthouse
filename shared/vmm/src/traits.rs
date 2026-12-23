// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Core device, interrupt, Stage-2 mapping, and runtime control traits for `guesthouse-vmm`.
//!
//! Devices, PCIe host bridges, VirtIO transports, and the JSON RPC control server plug into
//! these thread-safe boundaries without modifying the core hypervisor modules.

use std::fmt;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::control::held::InputOrder;
pub use crate::hypervisor::{
    FakeIoeventEntry, FakeIoeventRegistry, IoeventAddr, IoeventDataMatch, IoeventRegistry, IrqChip,
    IrqChip as IrqSink, MsiMessage, NoopIoeventRegistry, Stage2Mapper, VmClock,
};

/// Thread-safe memory-mapped I/O device registered with [`crate::mmio::MmioRouter`].
pub trait MmioDevice: Send + Sync {
    /// Perform a little-endian read of `size` bytes (`1`, `2`, `4`, or `8`) at `offset` bytes
    /// relative to this device's base IPA.
    fn read(&self, offset: u64, size: usize) -> u64;

    /// Perform a little-endian write of the low `size` bytes (`1`, `2`, `4`, or `8`) of `value`
    /// at `offset` bytes relative to this device's base IPA.
    fn write(&self, offset: u64, size: usize, value: u64);

    /// Return guest-visible registers to power-on values and drop any interrupt line this
    /// device drives. Called with every vCPU parked. Stateless regions need nothing.
    fn reset(&self) {}

    /// Short static name used in diagnostics and error reporting.
    fn name(&self) -> &'static str;
}

/// Snapshot of overall VM execution state reported by `{"op": "status"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStatus {
    pub running: bool,
    pub paused: bool,
    pub online_vcpus: u32,
    pub total_vcpus: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<String>,
}

/// Cumulative block-device transfer counters reported by `{"op": "blockstats"}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockStats {
    pub hd_wr_bytes: u64,
    pub hd_rd_bytes: u64,
    pub cd_rd_bytes: u64,
}

/// Cumulative per-vCPU VM exit breakdown for runtime performance diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcpuExitCounts {
    pub mmio_isv1: u64,
    pub mmio_isv0: u64,
    pub sysreg: u64,
    pub sysreg_unknown: u64,
    pub wfi: u64,
    pub wfe: u64,
    pub hvc: u64,
    pub smc: u64,
    pub vtimer: u64,
    pub canceled: u64,
    /// Masked `ESR_EL2` sysreg encoding of the most recent unknown/unhandled sysreg trap.
    pub last_unknown_sysreg: u32,
}

/// Per-vCPU HVF acceleration telemetry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcpuAccelStats {
    pub vcpu_index: u32,
    pub online: bool,
    pub exec_time_ns: u64,
    pub wfi_time_ns: u64,
    #[serde(default)]
    pub thread_cpu_ns: u64,
    pub psci_suspend_count: u64,
    pub tso_enabled: bool,
    #[serde(default)]
    pub cntv_ctl_el0: u32,
    #[serde(default)]
    pub cntp_ctl_el0: u32,
    #[serde(default)]
    pub exits: VcpuExitCounts,
}

/// Aggregate and per-vCPU HVF acceleration telemetry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccelStats {
    pub tso_enabled: bool,
    pub online_vcpus: u32,
    pub total_vcpus: u32,
    pub wfi_time_ns: u64,
    pub psci_suspend_count: u64,
    pub vcpus: Vec<VcpuAccelStats>,
}

/// Host-to-guest input event accepted by `{"op": "send_input"}` on `<run_dir>/vmm.sock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmmInputEvent {
    /// Keyboard key press/release using a Linux evdev `KEY_*` code (`1..=767`).
    Key { code: u16, down: bool },
    /// Pointer button press/release using a canonical Kosm-Input button code
    /// (`0 = left, 1 = middle, 2 = right, 3 = wheel_up, 4 = wheel_down, 5 = side, 6 = extra, 7 = wheel_left, 8 = wheel_right`).
    Button { code: u32, down: bool },
    /// Relative mouse motion on axis (`0 = X, 1 = Y`).
    Rel { axis: u32, value: i32 },
    /// Absolute tablet position (`0..=32767`) on axis (`0 = X, 1 = Y`).
    Abs { axis: u32, value: i32 },
    /// Scroll wheel notch delta on axis (`0 = vertical [+up/-down], 1 = horizontal [+right/-left]`).
    Wheel { axis: u32, value: i32 },
    /// Explicit synchronization barrier (`SYN_REPORT`).
    Sync,
}

/// Error returned by removable disc control operations (such as `change_disc_fd`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscError {
    /// No removable disc drive is attached or target does not support the operation.
    Unsupported(String),
    /// Requested AHCI port index is out of range.
    PortOutOfRange { port: usize, ports: usize },
    /// Guest locked the CD-ROM tray and `force` was `false`.
    TrayLocked,
    /// Provided disc media FD is not a valid readable regular file.
    InvalidMedia(String),
}

impl fmt::Display for DiscError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(msg) => f.write_str(msg),
            Self::PortOutOfRange { port, ports } => {
                write!(f, "ahci: port {port} out of range (ports={ports})")
            }
            Self::TrayLocked => f.write_str("tray is locked"),
            Self::InvalidMedia(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for DiscError {}

/// Control surface invoked by the `<run_dir>/vmm.sock` JSON RPC server.
pub trait VmControlTarget: Send + Sync {
    /// Query current VM execution state.
    fn status(&self) -> VmStatus;

    /// Pause all vCPUs synchronously and freeze guest virtual time.
    fn stop(&self) -> Result<(), String>;

    /// Resume all paused vCPUs and advance `vtimer_offset` by the paused interval.
    fn cont(&self) -> Result<(), String>;

    /// Request a graceful guest powerdown (e.g. via GED power button IRQ).
    fn powerdown(&self) -> Result<(), String>;

    /// Request a guest reset.
    fn reset(&self) -> Result<(), String>;

    /// Terminate the VM process cleanly.
    fn quit(&self);

    /// Inject a key press/release by QEMU qcode name (e.g. `"spc"`, `"ret"`).
    fn send_key(&self, qcode: &str) -> Result<(), String>;

    /// Inject a batch of structured input events (`send_input` RPC).
    fn send_input(&self, _events: &[VmmInputEvent]) -> Result<(), String> {
        Err("input device is not attached".to_string())
    }

    /// What the VM's sockets send its input through, one after the other. A VM with one socket needs none.
    fn input_order(&self) -> Option<Arc<InputOrder>> {
        None
    }

    /// Whether the VM has a mouse that moves by steps beside its tablet, which a captured pointer needs.
    fn has_relative_mouse(&self) -> bool {
        false
    }

    /// Which of the two gets the buttons and the wheel from now on. Motion goes by its kind.
    fn select_pointer(&self, _relative: bool) -> Result<(), String> {
        Err("this VM has one pointer".to_string())
    }

    /// Read cumulative block device statistics.
    fn block_stats(&self) -> BlockStats;

    /// Query or update audio playback mixer state `(level_0_255, muted)`.
    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<(u8, bool), String>;

    /// Read HVF acceleration statistics (WFI time, PSCI suspend count, TSO, online vCPUs).
    fn accel_stats(&self) -> AccelStats;

    /// The thread of each vCPU, in the guest's order, by the number it has in this process's PID
    /// namespace (`vcpus` RPC). The host finds its own number for each in `/proc/<pid>/task/*/status`,
    /// as it does for QEMU's. An error while any vCPU has none.
    fn vcpu_threads(&self) -> Result<Vec<u32>, String> {
        Err("vCPU threads are not known on this host".to_string())
    }

    /// Lock-free query of whether TSO is active on online vCPUs (avoids waking vCPUs for `"status"`).
    fn tso_enabled(&self) -> bool {
        self.accel_stats().tso_enabled
    }

    /// The bytes of guest RAM that are in the Mac's memory, if they can be told.
    fn guest_ram_resident_bytes(&self) -> Option<u64> {
        None
    }

    /// Query strict Seatbelt sandbox confinement state `(state, reasons)` for `"status"` RPC.
    fn sandbox_status(&self) -> (&'static str, Vec<String>) {
        ("unknown", Vec::new())
    }

    /// Optional removable disc media change (`disc_change` RPC).
    fn change_disc(&self, _path: Option<&str>, _force: bool) -> Result<(), String> {
        Err("disc drive is not attached".to_string())
    }

    /// Optional removable disc media change via an `SCM_RIGHTS` file descriptor
    /// (`disc_change` RPC with `use_fd: true`), usable under strict Seatbelt confinement.
    fn change_disc_fd(&self, _fd: OwnedFd, _force: bool) -> Result<(), DiscError> {
        Err(DiscError::Unsupported("disc drive is not attached".to_string()))
    }

    /// Optional guest disc eject request (`disc_eject` RPC).
    fn eject_disc(&self) -> Result<(), String> {
        Err("disc drive is not attached".to_string())
    }

    /// List device IDs of host USB devices currently attached via `usb-helper` (`usb_list` RPC).
    fn usb_list(&self) -> Vec<String> {
        Vec::new()
    }

    /// Hot-plug a host USB device via `usb-helper` (`usb_attach` RPC).
    fn usb_attach(&self, _device_id: &str, _vendor_id: u16, _product_id: u16) -> Result<(), String> {
        Err("USB passthrough is not enabled on this machine.".to_string())
    }

    /// Detach a previously attached host USB device (`usb_detach` RPC).
    fn usb_detach(&self, _device_id: &str) -> Result<(), String> {
        Err("USB passthrough is not enabled on this machine.".to_string())
    }
}

impl VmStatus {
    /// Format as a `vmm.sock` JSON RPC reply object matching `NativeControl::is_running`.
    pub fn to_rpc_json(&self) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "ok": true,
            "running": self.running,
            "paused": self.paused,
            "online_vcpus": self.online_vcpus,
            "total_vcpus": self.total_vcpus,
        });
        if let Some(ref reason) = self.exit_reason {
            obj["exit_reason"] = serde_json::Value::String(reason.clone());
        }
        obj
    }
}

impl BlockStats {
    /// Format as a `vmm.sock` JSON RPC reply object matching `NativeControl::bytes_written`.
    pub fn to_rpc_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "hd_wr_bytes": self.hd_wr_bytes,
            "hd_rd_bytes": self.hd_rd_bytes,
            "cd_rd_bytes": self.cd_rd_bytes,
        })
    }
}

impl AccelStats {
    /// Format as a `vmm.sock` JSON RPC reply object for HVF telemetry queries.
    pub fn to_rpc_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "tso_enabled": self.tso_enabled,
            "online_vcpus": self.online_vcpus,
            "total_vcpus": self.total_vcpus,
            "wfi_time_ns": self.wfi_time_ns,
            "psci_suspend_count": self.psci_suspend_count,
            "vcpus": self.vcpus,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_json_helpers_match_native_control_wire_schema() {
        let st =
            VmStatus { running: true, paused: false, online_vcpus: 4, total_vcpus: 4, exit_reason: None };
        let j = st.to_rpc_json();
        assert_eq!(j["ok"], true);
        assert_eq!(j["running"], true);
        assert_eq!(j["online_vcpus"], 4);

        let bs = BlockStats { hd_wr_bytes: 1234, hd_rd_bytes: 5678, cd_rd_bytes: 90 };
        let bj = bs.to_rpc_json();
        assert_eq!(bj["ok"], true);
        assert_eq!(bj["hd_wr_bytes"], 1234);
        assert_eq!(bj["cd_rd_bytes"], 90);

        let acc = AccelStats {
            tso_enabled: true,
            online_vcpus: 2,
            total_vcpus: 4,
            wfi_time_ns: 999_000,
            psci_suspend_count: 42,
            vcpus: vec![VcpuAccelStats {
                vcpu_index: 0,
                online: true,
                exec_time_ns: 1000,
                wfi_time_ns: 999_000,
                thread_cpu_ns: 2000,
                psci_suspend_count: 42,
                tso_enabled: true,
                cntv_ctl_el0: 0,
                cntp_ctl_el0: 0,
                exits: VcpuExitCounts::default(),
            }],
        };
        let aj = acc.to_rpc_json();
        assert_eq!(aj["ok"], true);
        assert_eq!(aj["tso_enabled"], true);
        assert_eq!(aj["psci_suspend_count"], 42);
    }
}
