// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 Hypervisor.framework VM-exit exception dispatch, `ISV=0`/`ISV=1` DataAbort handling,
//! EL1 abort injection, and trapped `MSR`/`MRS` system register emulation.

use std::thread;

use guesthouse_hvf_sys::{ACTLR_EL1_ENTSO, HvError, Vcpu, VcpuExitException, sys};

use super::run::VcpuLocalShadow;
use crate::error::VmmError;
use crate::isv0::{FaultContext, Stage1MmuState, VcpuRegAccess, emulate_isv0, translate_va_to_ipa};
use crate::mem::GuestPhysReader;
use crate::mmio::MmioRouter;
use crate::psci::{ExitReason, PsciAction, PsciCoordinator};
use crate::vcpu::{GuestPhysMap, RESET_CPSR_EL1H};

// ARM64 Exception Classes (`ESR_EL2.EC`, bits [31:26]).
const EC_WFX_TRAP: u8 = 0x01;
const EC_AA64_HVC: u8 = 0x16;
const EC_AA64_SMC: u8 = 0x17;
const EC_SYSTEM_REGISTER_TRAP: u8 = 0x18;
const EC_DATA_ABORT_LOWER_EL: u8 = 0x24;

// `ESR_EL2` sysreg trap field encoding (`SYSREG(op0, op1, crn, crm, op2)`).
const fn encode_esr_sysreg(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op0 << 20) | (op2 << 17) | (op1 << 14) | (crn << 10) | (crm << 1)
}

const ESR_SYSREG_MASK: u32 = encode_esr_sysreg(0x3, 0x7, 0xf, 0xf, 0x7);
const ESR_SYSREG_ACTLR_EL1: u32 = encode_esr_sysreg(3, 0, 1, 0, 1);
const ESR_SYSREG_OSLAR_EL1: u32 = encode_esr_sysreg(2, 0, 1, 0, 4);
const ESR_SYSREG_OSLSR_EL1: u32 = encode_esr_sysreg(2, 0, 1, 1, 4);
const ESR_SYSREG_OSDLR_EL1: u32 = encode_esr_sysreg(2, 0, 1, 3, 4);
const ESR_SYSREG_MDCCINT_EL1: u32 = encode_esr_sysreg(2, 0, 0, 2, 0);
const ESR_SYSREG_MDSCR_EL1: u32 = encode_esr_sysreg(2, 0, 0, 2, 2);
const ESR_SYSREG_MDCCSR_EL0: u32 = encode_esr_sysreg(2, 3, 0, 1, 0);
const ESR_SYSREG_CNTV_CTL_EL0: u32 = encode_esr_sysreg(3, 3, 14, 3, 1);
const ESR_SYSREG_CNTV_CVAL_EL0: u32 = encode_esr_sysreg(3, 3, 14, 3, 2);
const ESR_SYSREG_CNTP_TVAL_EL0: u32 = encode_esr_sysreg(3, 3, 14, 2, 0);
const ESR_SYSREG_CNTP_CTL_EL0: u32 = encode_esr_sysreg(3, 3, 14, 2, 1);
const ESR_SYSREG_CNTP_CVAL_EL0: u32 = encode_esr_sysreg(3, 3, 14, 2, 2);

struct HvfRegAdapter<'a> {
    vcpu: &'a mut Vcpu,
}

impl VcpuRegAccess for HvfRegAdapter<'_> {
    fn read_gpr(&self, reg: u8) -> Result<u64, VmmError> {
        if reg >= 31 { Ok(0) } else { self.vcpu.reg(sys::HV_REG_X0 + u32::from(reg)).map_err(VmmError::from) }
    }

    fn write_gpr(&mut self, reg: u8, val: u64) -> Result<(), VmmError> {
        if reg >= 31 {
            Ok(())
        } else {
            self.vcpu.set_reg(sys::HV_REG_X0 + u32::from(reg), val).map_err(VmmError::from)
        }
    }

    fn read_base(&self, rn: u8) -> Result<u64, VmmError> {
        if rn < 31 {
            self.vcpu.reg(sys::HV_REG_X0 + u32::from(rn)).map_err(VmmError::from)
        } else {
            let cpsr = self.vcpu.reg(sys::HV_REG_CPSR)?;
            let sp_reg = if (cpsr & 1) != 0 { sys::HV_SYS_REG_SP_EL1 } else { sys::HV_SYS_REG_SP_EL0 };
            self.vcpu.sys_reg(sp_reg).map_err(VmmError::from)
        }
    }

    fn write_base(&mut self, rn: u8, val: u64) -> Result<(), VmmError> {
        if rn < 31 {
            self.vcpu.set_reg(sys::HV_REG_X0 + u32::from(rn), val).map_err(VmmError::from)
        } else {
            let cpsr = self.vcpu.reg(sys::HV_REG_CPSR)?;
            let sp_reg = if (cpsr & 1) != 0 { sys::HV_SYS_REG_SP_EL1 } else { sys::HV_SYS_REG_SP_EL0 };
            self.vcpu.set_sys_reg(sp_reg, val).map_err(VmmError::from)
        }
    }

    fn read_simd(&self, reg: u8) -> Result<[u8; 16], VmmError> {
        self.vcpu.simd_fp_reg(sys::HV_SIMD_FP_REG_Q0 + u32::from(reg)).map_err(VmmError::from)
    }

    fn write_simd(&mut self, reg: u8, val: [u8; 16]) -> Result<(), VmmError> {
        self.vcpu.set_simd_fp_reg(sys::HV_SIMD_FP_REG_Q0 + u32::from(reg), val).map_err(VmmError::from)
    }
}

pub(super) enum StepOutcome {
    Continue,
    CpuOff,
    Shutdown,
}

pub(super) fn handle_vcpu_exception(
    vcpu_idx: u32,
    vcpu: &mut Vcpu,
    exc: VcpuExitException,
    shadow: &mut VcpuLocalShadow,
    phys: &GuestPhysMap,
    mmio: &MmioRouter,
    psci: &PsciCoordinator,
) -> Result<StepOutcome, VmmError> {
    let ec = exc.exception_class();
    let iss = exc.iss();
    let mut advance_pc = false;
    let mut outcome = StepOutcome::Continue;

    match ec {
        EC_WFX_TRAP => {
            // Bit 0 of ISS: 1 = WFE, 0 = WFI.
            if (iss & 1) != 0 {
                shadow.exits.wfe += 1;
                thread::yield_now();
            } else {
                shadow.exits.wfi += 1;
            }
            advance_pc = true;
        }
        EC_AA64_HVC | EC_AA64_SMC => {
            // On ARM64, HVC already points PC to the next instruction; trapped SMC points at SMC.
            if ec == EC_AA64_SMC {
                shadow.exits.smc += 1;
                advance_pc = true;
            } else {
                shadow.exits.hvc += 1;
            }
            let x0 = vcpu.reg(sys::HV_REG_X0)?;
            let x1 = vcpu.reg(sys::HV_REG_X1)?;

            // Fast path for PSCI CPU_SUSPEND: always active even when TSO is enabled.
            if let Some(status) = psci.try_fast_cpu_suspend(vcpu_idx, x0, x1) {
                vcpu.set_reg(sys::HV_REG_X0, status)?;
            } else {
                let x2 = vcpu.reg(sys::HV_REG_X2)?;
                let x3 = vcpu.reg(sys::HV_REG_X3)?;
                match psci.handle_call(vcpu_idx, x0, x1, x2, x3) {
                    PsciAction::Return(val) => {
                        vcpu.set_reg(sys::HV_REG_X0, val)?;
                    }
                    PsciAction::CpuOff => {
                        return Ok(StepOutcome::CpuOff);
                    }
                    PsciAction::Shutdown(_) => {
                        return Ok(StepOutcome::Shutdown);
                    }
                }
            }
        }
        EC_SYSTEM_REGISTER_TRAP => {
            shadow.exits.sysreg += 1;
            handle_sysreg_trap(vcpu, iss, shadow)?;
            advance_pc = true;
        }
        EC_DATA_ABORT_LOWER_EL => {
            let cm = (iss & (1 << 8)) != 0;
            if cm {
                // Cache maintenance on MMIO is a harmless no-op.
                advance_pc = true;
            } else {
                let isv = (iss & (1 << 24)) != 0;
                let s1ptw = (iss & (1 << 7)) != 0;
                let is_write = (iss & (1 << 6)) != 0;

                if s1ptw {
                    inject_data_abort_el1(vcpu, exc.virtual_address, is_write)?;
                } else if isv {
                    shadow.exits.mmio_isv1 += 1;
                    let sas = (iss >> 22) & 0x3;
                    let size = 1usize << sas;
                    let sse = (iss & (1 << 21)) != 0;
                    let srt = ((iss >> 16) & 0x1f) as u8;
                    let sf = (iss & (1 << 15)) != 0;
                    let ipa = exc.physical_address;

                    if is_write {
                        let val = if srt >= 31 { 0 } else { vcpu.reg(sys::HV_REG_X0 + u32::from(srt))? };
                        let _ = mmio.write(ipa, size, val);
                    } else {
                        let raw = mmio.read(ipa, size).unwrap_or(0);
                        let val = apply_isv1_extend(raw, size, sse, sf);
                        if srt < 31 {
                            vcpu.set_reg(sys::HV_REG_X0 + u32::from(srt), val)?;
                        }
                    }
                    advance_pc = true;
                } else {
                    shadow.exits.mmio_isv0 += 1;
                    // ISV=0: translate PC VA -> IPA, fetch instruction, and emulate.
                    let handled = handle_isv0_data_abort(vcpu, exc, is_write, phys, mmio)?;
                    if handled {
                        advance_pc = true;
                    } else {
                        inject_data_abort_el1(vcpu, exc.virtual_address, is_write)?;
                    }
                }
            }
        }
        _ => {
            let pc = vcpu.reg(sys::HV_REG_PC).unwrap_or(0);
            eprintln!(
                "guesthouse-vmm: vCPU {vcpu_idx} unhandled exception ec=0x{ec:02x} iss=0x{iss:06x} pc=0x{pc:x}"
            );
            outcome = StepOutcome::Shutdown;
            psci.request_shutdown(ExitReason::Fatal(format!(
                "vCPU {vcpu_idx} unhandled exception ec=0x{ec:02x} at pc=0x{pc:x}"
            )));
        }
    }

    if advance_pc {
        let pc = vcpu.reg(sys::HV_REG_PC)?;
        vcpu.set_reg(sys::HV_REG_PC, pc.wrapping_add(4))?;
    }

    Ok(outcome)
}

#[inline]
pub(crate) fn apply_isv1_extend(raw: u64, size: usize, sse: bool, sf: bool) -> u64 {
    let bits = (size * 8) as u32;
    let masked = if bits == 64 { raw } else { raw & ((1u64 << bits) - 1) };
    if !sse {
        return masked;
    }
    let shift = 64 - bits;
    let signed = (((masked << shift) as i64) >> shift) as u64;
    if sf { signed } else { signed & 0xFFFF_FFFF }
}

fn handle_isv0_data_abort(
    vcpu: &mut Vcpu,
    exc: VcpuExitException,
    is_write: bool,
    phys: &GuestPhysMap,
    mmio: &MmioRouter,
) -> Result<bool, VmmError> {
    let pc_va = vcpu.reg(sys::HV_REG_PC)?;
    let mmu = Stage1MmuState {
        sctlr_el1: vcpu.sys_reg(sys::HV_SYS_REG_SCTLR_EL1)?,
        tcr_el1: vcpu.sys_reg(sys::HV_SYS_REG_TCR_EL1)?,
        ttbr0_el1: vcpu.sys_reg(sys::HV_SYS_REG_TTBR0_EL1)?,
        ttbr1_el1: vcpu.sys_reg(sys::HV_SYS_REG_TTBR1_EL1)?,
    };

    let Some(pc_ipa) = translate_va_to_ipa(&mmu, pc_va, phys) else {
        return Ok(false);
    };
    let mut insn_bytes = [0u8; 4];
    if !phys.read_phys(pc_ipa, &mut insn_bytes) {
        return Ok(false);
    }
    let insn = u32::from_le_bytes(insn_bytes);

    let fault = FaultContext { fault_va: exc.virtual_address, fault_ipa: exc.physical_address, is_write };
    let mut adapter = HvfRegAdapter { vcpu };
    match emulate_isv0(insn, fault, &mut adapter, mmio) {
        Ok(()) => Ok(true),
        Err(crate::isv0::EmulError::Hv(e)) => Err(e),
        Err(_) => Ok(false),
    }
}

/// Inject a Synchronous External Abort (`DFSC = 0x10`, `FnV = 1`) into guest EL1.
fn inject_data_abort_el1(vcpu: &mut Vcpu, fault_va: u64, is_write: bool) -> Result<(), HvError> {
    let pc = vcpu.reg(sys::HV_REG_PC)?;
    let cpsr = vcpu.reg(sys::HV_REG_CPSR)?;
    let vbar = vcpu.sys_reg(sys::HV_SYS_REG_VBAR_EL1)?;

    let current_el = (cpsr >> 2) & 0x3;
    let same_el = current_el == 1;
    let sp_sel = (cpsr & 1) != 0;
    let vec_offset = if !same_el {
        0x400u64
    } else if sp_sel {
        0x200u64
    } else {
        0x000u64
    };

    let ec = if same_el { 0x25u64 } else { 0x24u64 };
    let esr = (ec << 26) | (1u64 << 25) | (1u64 << 10) | (u64::from(is_write) << 6) | 0x10;

    vcpu.set_sys_reg(sys::HV_SYS_REG_ELR_EL1, pc)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_SPSR_EL1, cpsr)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_ESR_EL1, esr)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_FAR_EL1, fault_va)?;
    vcpu.set_reg(sys::HV_REG_CPSR, RESET_CPSR_EL1H)?;
    vcpu.set_reg(sys::HV_REG_PC, vbar.wrapping_add(vec_offset))?;
    Ok(())
}

/// Handle trapped `MSR`/`MRS` system register accesses (`EC = 0x18`).
fn handle_sysreg_trap(vcpu: &mut Vcpu, iss: u32, shadow: &mut VcpuLocalShadow) -> Result<(), HvError> {
    let is_read = (iss & 1) != 0;
    let rt = ((iss >> 5) & 0x1f) as u8;
    let sysreg = iss & ESR_SYSREG_MASK;

    if is_read {
        let val = match sysreg {
            ESR_SYSREG_ACTLR_EL1 => {
                if shadow.tso_enabled {
                    ACTLR_EL1_ENTSO
                } else {
                    0
                }
            }
            ESR_SYSREG_OSLSR_EL1 => shadow.oslsr_el1,
            ESR_SYSREG_OSDLR_EL1 | ESR_SYSREG_MDCCSR_EL0 => 0,
            ESR_SYSREG_MDCCINT_EL1 => vcpu.sys_reg(sys::HV_SYS_REG_MDCCINT_EL1).unwrap_or(0),
            ESR_SYSREG_MDSCR_EL1 => vcpu.sys_reg(sys::HV_SYS_REG_MDSCR_EL1).unwrap_or(0),
            ESR_SYSREG_CNTV_CTL_EL0 => vcpu.sys_reg(sys::HV_SYS_REG_CNTV_CTL_EL0).unwrap_or(0),
            ESR_SYSREG_CNTV_CVAL_EL0 => vcpu.sys_reg(sys::HV_SYS_REG_CNTV_CVAL_EL0).unwrap_or(0),
            ESR_SYSREG_CNTP_TVAL_EL0 => vcpu.sys_reg(sys::HV_SYS_REG_CNTP_TVAL_EL0).unwrap_or(0),
            ESR_SYSREG_CNTP_CTL_EL0 => vcpu.sys_reg(sys::HV_SYS_REG_CNTP_CTL_EL0).unwrap_or(0),
            ESR_SYSREG_CNTP_CVAL_EL0 => vcpu.sys_reg(sys::HV_SYS_REG_CNTP_CVAL_EL0).unwrap_or(0),
            // PMU, debug, LOR, ID_*, and unknown trapped sysregs: RAZ.
            _ => {
                shadow.exits.sysreg_unknown += 1;
                shadow.exits.last_unknown_sysreg = sysreg;
                0
            }
        };
        if rt < 31 {
            vcpu.set_reg(sys::HV_REG_X0 + u32::from(rt), val)?;
        }
    } else {
        let val = if rt >= 31 { 0 } else { vcpu.reg(sys::HV_REG_X0 + u32::from(rt))? };
        match sysreg {
            ESR_SYSREG_ACTLR_EL1 => {
                // When TSO is enabled, ignore guest writes so EnTSO stays set.
            }
            ESR_SYSREG_OSLAR_EL1 => {
                shadow.oslsr_el1 = (val & 1) << 1;
            }
            ESR_SYSREG_MDCCINT_EL1 => {
                let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_MDCCINT_EL1, val);
            }
            ESR_SYSREG_MDSCR_EL1 => {
                let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_MDSCR_EL1, val);
            }
            ESR_SYSREG_CNTV_CTL_EL0 => {
                let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTV_CTL_EL0, val);
            }
            ESR_SYSREG_CNTV_CVAL_EL0 => {
                let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTV_CVAL_EL0, val);
            }
            ESR_SYSREG_CNTP_TVAL_EL0 => {
                let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTP_TVAL_EL0, val);
            }
            ESR_SYSREG_CNTP_CTL_EL0 => {
                let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTP_CTL_EL0, val);
            }
            ESR_SYSREG_CNTP_CVAL_EL0 => {
                let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTP_CVAL_EL0, val);
            }
            // PMU, OSDLR, LOR, debug, and unknown trapped sysregs: WI.
            _ => {
                shadow.exits.sysreg_unknown += 1;
                shadow.exits.last_unknown_sysreg = sysreg;
            }
        }
    }
    Ok(())
}
