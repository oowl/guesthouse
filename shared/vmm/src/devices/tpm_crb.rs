// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! TCG PC Client Platform TPM Profile (PTP) 2.0 Command Response Buffer (CRB) MMIO device
//! (`MSFT0101` at `0x090A_0000`, 4 KiB) with both an external `swtpm` Unix-socket backend
//! and a self-contained in-process TPM 2.0 backend.

mod builtin;
mod crypto;
mod p256;
mod proto;
mod sessions;
mod storage;
mod swtpm;

use std::sync::{Arc, Mutex};

pub use builtin::BuiltinTpm2Backend;
pub use swtpm::SwtpmBackend;

use crate::layout::TPM_CRB_BASE;
use crate::traits::MmioDevice;

/// Size of the CRB command/response data buffer (`0x0080..0x1000` = 3968 bytes).
pub const TPM_CRB_DATA_BUFFER_SIZE: usize = 0x1000 - 0x80;

// ---------------------------------------------------------------------------
// CRB MMIO register offsets (TCG PTP 1.05 & QEMU `hw/tpm/tpm_crb.c`)
// ---------------------------------------------------------------------------

const REG_LOC_STATE: u64 = 0x00;
const REG_LOC_CTRL: u64 = 0x08;
const REG_LOC_STS: u64 = 0x0C;
const REG_INTF_ID: u64 = 0x30;
const REG_INTF_ID2: u64 = 0x34;
const REG_CTRL_EXT_LO: u64 = 0x38;
const REG_CTRL_EXT_HI: u64 = 0x3C;
const REG_CTRL_REQ: u64 = 0x40;
const REG_CTRL_STS: u64 = 0x44;
const REG_CTRL_CANCEL: u64 = 0x48;
const REG_CTRL_START: u64 = 0x4C;
const REG_CTRL_INT_ENABLE: u64 = 0x50;
const REG_CTRL_INT_STS: u64 = 0x54;
const REG_CTRL_CMD_SIZE: u64 = 0x58;
const REG_CTRL_CMD_PA_LOW: u64 = 0x5C;
const REG_CTRL_CMD_PA_HIGH: u64 = 0x60;
const REG_CTRL_RSP_SIZE: u64 = 0x64;
const REG_CTRL_RSP_PA_LOW: u64 = 0x68;
const REG_CTRL_RSP_PA_HIGH: u64 = 0x6C;
const REG_DATA_BUFFER: u64 = 0x80;
const REG_MMIO_END: u64 = 0x1000;

// CRB_LOC_STATE bitfields.
const CRB_LOC_STATE_TPM_ESTABLISHED: u32 = 1 << 0; // Active-low: 1 = not established (default)
const CRB_LOC_STATE_LOC_ASSIGNED: u32 = 1 << 1;
const CRB_LOC_STATE_ACTIVE_LOC_SHIFT: u32 = 2;
const CRB_LOC_STATE_TPM_REG_VALID_STS: u32 = 1 << 7;

// CRB_LOC_CTRL command bits.
const CRB_LOC_CTRL_REQUEST_ACCESS: u32 = 1 << 0;
const CRB_LOC_CTRL_RELINQUISH: u32 = 1 << 1;
const CRB_LOC_CTRL_SEIZE: u32 = 1 << 2;
const CRB_LOC_CTRL_RESET_ESTABLISHMENT: u32 = 1 << 3;

// CRB_LOC_STS bitfields.
const CRB_LOC_STS_GRANTED: u32 = 1 << 0;
const CRB_LOC_STS_BEEN_SEIZED: u32 = 1 << 1;

// CRB_INTF_ID (0x30) & CRB_INTF_ID2 (0x34), matching QEMU `tpm_crb.c` / TCG PTP 1.05:
//   bits [3:0]   InterfaceType          = 0x1 (CRB active)
//   bits [7:4]   InterfaceVersion       = 0x1 (CRB 1)
//   bit  [8]     CapLocality            = 0x0 (Locality 0 only)
//   bit  [9]     CapCRBIdleBypass       = 0x0 (Idle/Ready transitions required)
//   bit  [10]    CapCRBChunk            = 0x0 (single buffer up to 3968 bytes)
//   bits [12:11] CapDataXferSizeSupport = 0x3 (up to 64-byte transfers)
//   bit  [13]    CapFIFO                = 0x0 (FIFO unsupported)
//   bit  [14]    CapCRB                 = 0x1 (CRB supported)
//   bits [16:15] CapIFRes               = 0x0
//   bits [18:17] InterfaceSelector      = 0x1 (CRB selected)
//   bit  [19]    IntfSelLock            = 0x0
//   bits [31:24] RID                    = 0x00
const CRB_INTF_ID_LOW: u32 = (0x1) | (0x1 << 4) | (0x3 << 11) | (0x1 << 14) | (0x1 << 17);
//   bits [15:0]  VID = 0x1014 (IBM, matching QEMU `PCI_VENDOR_ID_IBM`)
//   bits [31:16] DID = 0x0000
const CRB_INTF_ID_HIGH: u32 = 0x0000_1014;

// CRB_CTRL_REQ bits.
const CRB_CTRL_REQ_CMD_READY: u32 = 1 << 0;
const CRB_CTRL_REQ_GO_IDLE: u32 = 1 << 1;

// CRB_CTRL_STS bits.
const CRB_CTRL_STS_TPM_STS: u32 = 1 << 0; // 1 = fatal error
const CRB_CTRL_STS_TPM_IDLE: u32 = 1 << 1; // 1 = idle

// CRB_CTRL_START bits.
const CRB_CTRL_START_INVOKE: u32 = 1 << 0;

// ---------------------------------------------------------------------------
// Public Backend Trait
// ---------------------------------------------------------------------------

/// Pluggable TPM 2.0 execution backend used by [`TpmCrb`].
pub trait TpmBackend: Send + Sync {
    /// Execute one raw TPM 2.0 command buffer and return the raw TPM 2.0 response buffer.
    fn execute(&self, cmd: &[u8]) -> Vec<u8>;
    /// Notify backend of active CRB locality (`0..=4`).
    fn set_locality(&self, _locality: u8) {}
    /// Gracefully shut down the backend (e.g. `CMD_SHUTDOWN` on `swtpm`).
    fn shutdown(&self) {}
    /// Pulse `_TPM_Init`, as a platform reset does: volatile state and PCRs are lost, and the
    /// next command must be `TPM2_Startup`.
    fn reset(&self) -> std::io::Result<()> {
        Ok(())
    }
    /// Short backend name for logs and diagnostics.
    fn backend_name(&self) -> &'static str;
}

// ---------------------------------------------------------------------------
// `TpmCrb`: TCG PTP 2.0 CRB MMIO Device (`0x090A_0000`, 4 KiB)
// ---------------------------------------------------------------------------

struct CrbState {
    loc_assigned: bool,
    active_locality: u8,
    loc_granted: bool,
    been_seized: bool,
    ctrl_ext: u64,
    ctrl_sts: u32,
    ctrl_cancel: u32,
    ctrl_start: u32,
    ctrl_int_enable: u32,
    ctrl_int_sts: u32,
    data_buffer: Box<[u8; TPM_CRB_DATA_BUFFER_SIZE]>,
}

impl CrbState {
    fn new() -> Self {
        Self {
            loc_assigned: false,
            active_locality: 0,
            loc_granted: false,
            been_seized: false,
            ctrl_ext: 0,
            ctrl_sts: CRB_CTRL_STS_TPM_IDLE,
            ctrl_cancel: 0,
            ctrl_start: 0,
            ctrl_int_enable: 0,
            ctrl_int_sts: 0,
            data_buffer: Box::new([0u8; TPM_CRB_DATA_BUFFER_SIZE]),
        }
    }

    fn loc_state_reg(&self) -> u32 {
        let mut val = CRB_LOC_STATE_TPM_ESTABLISHED | CRB_LOC_STATE_TPM_REG_VALID_STS;
        if self.loc_assigned {
            val |= CRB_LOC_STATE_LOC_ASSIGNED;
            val |= u32::from(self.active_locality & 0x7) << CRB_LOC_STATE_ACTIVE_LOC_SHIFT;
        }
        val
    }

    fn loc_sts_reg(&self) -> u32 {
        let mut val = 0u32;
        if self.loc_granted {
            val |= CRB_LOC_STS_GRANTED;
        }
        if self.been_seized {
            val |= CRB_LOC_STS_BEEN_SEIZED;
        }
        val
    }

    fn read_reg32(&self, aligned_offset: u64, data_buffer_ipa: u64) -> u32 {
        match aligned_offset {
            REG_LOC_STATE => self.loc_state_reg(),
            REG_LOC_CTRL => 0,
            REG_LOC_STS => self.loc_sts_reg(),
            REG_INTF_ID => CRB_INTF_ID_LOW,
            REG_INTF_ID2 => CRB_INTF_ID_HIGH,
            REG_CTRL_EXT_LO => self.ctrl_ext as u32,
            REG_CTRL_EXT_HI => (self.ctrl_ext >> 32) as u32,
            REG_CTRL_REQ => 0, // cmdReady / goIdle self-clear immediately upon handling
            REG_CTRL_STS => self.ctrl_sts,
            REG_CTRL_CANCEL => self.ctrl_cancel,
            REG_CTRL_START => self.ctrl_start,
            REG_CTRL_INT_ENABLE => self.ctrl_int_enable,
            REG_CTRL_INT_STS => self.ctrl_int_sts,
            REG_CTRL_CMD_SIZE => TPM_CRB_DATA_BUFFER_SIZE as u32,
            REG_CTRL_CMD_PA_LOW => data_buffer_ipa as u32,
            REG_CTRL_CMD_PA_HIGH => (data_buffer_ipa >> 32) as u32,
            REG_CTRL_RSP_SIZE => TPM_CRB_DATA_BUFFER_SIZE as u32,
            REG_CTRL_RSP_PA_LOW => data_buffer_ipa as u32,
            REG_CTRL_RSP_PA_HIGH => (data_buffer_ipa >> 32) as u32,
            _ => 0,
        }
    }
}

enum DeferredAction {
    None,
    SetLocality(u8),
    ExecuteCommand(Vec<u8>),
}

/// TCG PC Client Platform TPM Profile (PTP) CRB MMIO device (`MSFT0101`).
pub struct TpmCrb {
    backend: Arc<dyn TpmBackend>,
    data_buffer_ipa: u64,
    state: Mutex<CrbState>,
}

impl TpmCrb {
    /// Create a new TPM 2.0 CRB MMIO device backed by `backend` mounted at the default ARM64
    /// base GPA (`TPM_CRB_BASE` = `0x090A_0000`).
    pub fn new(backend: Arc<dyn TpmBackend>) -> Self {
        Self::new_at(backend, TPM_CRB_BASE)
    }

    /// Create a new TPM 2.0 CRB MMIO device backed by `backend` mounted at `base_gpa` (for
    /// example `0xFED4_0000` on x86_64 Q35 or `0x090A_0000` on ARM64).
    pub fn new_at(backend: Arc<dyn TpmBackend>, base_gpa: u64) -> Self {
        let data_buffer_ipa =
            base_gpa.checked_add(REG_DATA_BUFFER).expect("TPM CRB base_gpa + REG_DATA_BUFFER overflow");
        Self { backend, data_buffer_ipa, state: Mutex::new(CrbState::new()) }
    }

    /// Gracefully shut down the attached TPM backend.
    pub fn shutdown(&self) {
        self.backend.shutdown();
    }

    /// Short name of the active TPM backend (`"swtpm"` or `"builtin-tpm2"`).
    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    fn apply_reg32_write(&self, st: &mut CrbState, aligned_offset: u64, val: u32) -> DeferredAction {
        match aligned_offset {
            REG_LOC_CTRL => {
                if (val & CRB_LOC_CTRL_REQUEST_ACCESS) != 0 || (val & CRB_LOC_CTRL_SEIZE) != 0 {
                    st.loc_assigned = true;
                    st.active_locality = 0;
                    st.loc_granted = true;
                    st.been_seized = false;
                    return DeferredAction::SetLocality(0);
                } else if (val & CRB_LOC_CTRL_RELINQUISH) != 0 {
                    st.loc_assigned = false;
                    st.loc_granted = false;
                } else if (val & CRB_LOC_CTRL_RESET_ESTABLISHMENT) != 0 {
                    // Ignored for locality 0 (only localities 3 and 4 may reset establishment).
                }
            }
            REG_CTRL_EXT_LO => {
                st.ctrl_ext = (st.ctrl_ext & 0xFFFF_FFFF_0000_0000) | u64::from(val);
            }
            REG_CTRL_EXT_HI => {
                st.ctrl_ext = (st.ctrl_ext & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
            }
            REG_CTRL_REQ => match val {
                CRB_CTRL_REQ_CMD_READY => {
                    st.ctrl_sts &= !CRB_CTRL_STS_TPM_IDLE;
                }
                CRB_CTRL_REQ_GO_IDLE => {
                    st.ctrl_sts |= CRB_CTRL_STS_TPM_IDLE;
                }
                _ => {}
            },
            REG_CTRL_CANCEL => {
                st.ctrl_cancel = val & 1;
            }
            REG_CTRL_START => {
                if (val & CRB_CTRL_START_INVOKE) != 0 && (st.ctrl_start & CRB_CTRL_START_INVOKE) == 0 {
                    let raw_len = u32::from_be_bytes([
                        st.data_buffer[2],
                        st.data_buffer[3],
                        st.data_buffer[4],
                        st.data_buffer[5],
                    ]);
                    let cmd_len = (raw_len as usize).clamp(proto::TPM2_HEADER_SIZE, TPM_CRB_DATA_BUFFER_SIZE);
                    st.ctrl_start = CRB_CTRL_START_INVOKE;
                    return DeferredAction::ExecuteCommand(st.data_buffer[..cmd_len].to_vec());
                }
            }
            REG_CTRL_INT_ENABLE => {
                st.ctrl_int_enable = val;
            }
            REG_CTRL_INT_STS => {
                // Write-1-to-clear interrupt status bits.
                st.ctrl_int_sts &= !val;
            }
            _ => {}
        }
        DeferredAction::None
    }

    fn run_deferred(&self, action: DeferredAction) {
        match action {
            DeferredAction::None => {}
            DeferredAction::SetLocality(loc) => {
                self.backend.set_locality(loc);
            }
            DeferredAction::ExecuteCommand(cmd) => {
                let mut rsp = self.backend.execute(&cmd);
                if rsp.len() > TPM_CRB_DATA_BUFFER_SIZE {
                    rsp = proto::tpm2_simple_response(proto::TPM_RC_SIZE);
                }
                let mut st = self.state.lock().unwrap();
                let copy_len = rsp.len().min(TPM_CRB_DATA_BUFFER_SIZE);
                st.data_buffer[..copy_len].copy_from_slice(&rsp[..copy_len]);
                st.data_buffer[copy_len..].fill(0);
                if rsp.len() < proto::TPM2_HEADER_SIZE {
                    st.ctrl_sts |= CRB_CTRL_STS_TPM_STS;
                } else {
                    st.ctrl_sts &= !CRB_CTRL_STS_TPM_STS;
                }
                st.ctrl_start = 0;
            }
        }
    }
}

impl MmioDevice for TpmCrb {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let n = size.min(8);
        if n == 0 || offset >= REG_MMIO_END {
            return 0;
        }
        let st = self.state.lock().unwrap();

        // Fast path for data buffer (`0x080..0x1000`).
        if offset >= REG_DATA_BUFFER {
            let start = (offset - REG_DATA_BUFFER) as usize;
            let avail = TPM_CRB_DATA_BUFFER_SIZE.saturating_sub(start).min(n);
            let mut out = 0u64;
            for i in 0..avail {
                out |= u64::from(st.data_buffer[start + i]) << (i * 8);
            }
            return out;
        }

        // Control register region (`0x000..0x080`): supports 1, 2, 4, and 8-byte LE reads
        // across any offset (including 64-bit reads of `CRB_INTF_ID` and `CRB_CTRL_RSP_PA`).
        let mut out = 0u64;
        for i in 0..n {
            let addr = offset + i as u64;
            if addr >= REG_MMIO_END {
                break;
            }
            let byte = if addr < REG_DATA_BUFFER {
                let reg = st.read_reg32(addr & !3, self.data_buffer_ipa);
                ((reg >> ((addr & 3) * 8)) & 0xFF) as u8
            } else {
                st.data_buffer[(addr - REG_DATA_BUFFER) as usize]
            };
            out |= u64::from(byte) << (i * 8);
        }
        out
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        let n = size.min(8);
        if n == 0 || offset >= REG_MMIO_END {
            return;
        }

        // Fast path for data buffer (`0x080..0x1000`).
        if offset >= REG_DATA_BUFFER {
            let mut st = self.state.lock().unwrap();
            let start = (offset - REG_DATA_BUFFER) as usize;
            let avail = TPM_CRB_DATA_BUFFER_SIZE.saturating_sub(start).min(n);
            for i in 0..avail {
                st.data_buffer[start + i] = ((value >> (i * 8)) & 0xFF) as u8;
            }
            return;
        }

        // Control register writes (`0x000..0x080`): handle 1/2/4-byte and split 8-byte writes.
        let mut actions = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            if n == 8 && offset.is_multiple_of(4) {
                actions.push(self.apply_reg32_write(&mut st, offset, value as u32));
                if offset + 4 < REG_DATA_BUFFER {
                    actions.push(self.apply_reg32_write(&mut st, offset + 4, (value >> 32) as u32));
                }
            } else {
                let shift = ((offset & 3) * 8) as u32;
                let mask = if n >= 4 { u32::MAX } else { (1u32 << (n * 8)) - 1 };
                let val32 = ((value as u32) & mask).wrapping_shl(shift);
                actions.push(self.apply_reg32_write(&mut st, offset & !3, val32));
            }
        }
        for action in actions {
            self.run_deferred(action);
        }
    }

    // Commands run synchronously on the vCPU that starts them, so none is in flight here.
    fn reset(&self) {
        *self.state.lock().unwrap() = CrbState::new();
        if let Err(err) = self.backend.reset() {
            // The backend answers TPM_RC_FAILURE from now on. The guest can boot without it.
            eprintln!("guesthouse-vmm: {} reset failed: {err}", self.backend.backend_name());
        }
    }

    fn name(&self) -> &'static str {
        "tpm-crb"
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_builtin;
