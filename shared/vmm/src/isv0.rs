// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Audited AArch64 `ISV=0` DataAbort instruction decoder, Stage-1 VA->IPA page-table walker,
//! and faulting-access emulator.
//!
//! Covers single load/store (unscaled, pre/post-indexed, unprivileged, unsigned-offset,
//! register-offset) for GPR and SIMD/FP registers, pair load/store (`LDP`/`STP`/`LDNP`/
//! `STNP`/`LDPSW`/`STGP`), `PRFM`, and `DC` cache maintenance on MMIO.
//! Enforces single-page and direction matching against the hardware-reported fault address.

use crate::error::VmmError;

use crate::layout::ARCH_MIN_PAGE_SIZE;
use crate::mem::GuestPhysReader;
use crate::mmio::MmioRouter;

// ---------------------------------------------------------------------------
// Stage-1 ARMv8-A Page-Table Walker (4 KiB, 16 KiB, and 64 KiB granules)
// ---------------------------------------------------------------------------

/// Minimal EL1 Stage-1 MMU configuration needed to translate a guest VA (such as faulting `PC`)
/// into a guest physical address (IPA).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Stage1MmuState {
    pub sctlr_el1: u64,
    pub tcr_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
}

/// Output address bits `[47:12]` in ARMv8-A 64-bit translation descriptors (covers 40-bit IPA).
const DESC_OA_MASK_48: u64 = 0x0000_FFFF_FFFF_F000;
/// `TTBRx_EL1` base address bits `[47:1]` (strips ASID `[63:48]` and CnP bit 0).
const TTBR_BADDR_MASK: u64 = 0x0000_FFFF_FFFF_FFFE;

/// Translate an EL1/EL0 guest virtual address `va` to a guest physical address (IPA) using
/// the guest's Stage-1 page tables stored in `phys`.
///
/// - When `SCTLR_EL1.M == 0` (MMU disabled, e.g. early UEFI), returns `Some(va)` directly.
/// - Supports 4 KiB, 16 KiB, and 64 KiB translation granules with 2/3/4-level tables and
///   block or page descriptors under both `TTBR0_EL1` (lower half) and `TTBR1_EL1` (upper half).
pub fn translate_va_to_ipa(mmu: &Stage1MmuState, va: u64, phys: &dyn GuestPhysReader) -> Option<u64> {
    // SCTLR_EL1.M (bit 0) == 0: MMU disabled, flat VA == IPA.
    if (mmu.sctlr_el1 & 1) == 0 {
        return Some(va);
    }

    let is_upper = ((va >> 55) & 1) != 0;
    let (tsz, tg_shift, epd, ttbr) = if !is_upper {
        let t0sz = (mmu.tcr_el1 & 0x3f) as u32;
        let tg0 = (mmu.tcr_el1 >> 14) & 0x3;
        let shift = match tg0 {
            0b00 => 12u32, // 4 KiB
            0b10 => 14u32, // 16 KiB
            0b01 => 16u32, // 64 KiB
            _ => return None,
        };
        let epd0 = ((mmu.tcr_el1 >> 7) & 1) != 0;
        (t0sz, shift, epd0, mmu.ttbr0_el1)
    } else {
        let t1sz = ((mmu.tcr_el1 >> 16) & 0x3f) as u32;
        let tg1 = (mmu.tcr_el1 >> 30) & 0x3;
        let shift = match tg1 {
            0b10 => 12u32, // 4 KiB
            0b01 => 14u32, // 16 KiB
            0b11 => 16u32, // 64 KiB
            _ => return None,
        };
        let epd1 = ((mmu.tcr_el1 >> 23) & 1) != 0;
        (t1sz, shift, epd1, mmu.ttbr1_el1)
    };

    if epd {
        return None;
    }

    // Valid T*SZ range for 48-bit / 39-bit / 36-bit / etc. VAs.
    if !(16..=48).contains(&tsz) {
        return None;
    }
    let ia_bits = 64 - tsz;
    if ia_bits <= tg_shift {
        return None;
    }

    // Verify canonical address bits `[55:ia_bits]` match the selected TTBR half.
    if ia_bits < 56 {
        let upper_mask = ((1u64 << (56 - ia_bits)) - 1) << ia_bits;
        let upper_bits = va & upper_mask;
        if !is_upper && upper_bits != 0 {
            return None;
        }
        if is_upper && upper_bits != upper_mask {
            return None;
        }
    }

    let stride = tg_shift - 3; // 9 for 4 KiB, 11 for 16 KiB, 13 for 64 KiB
    let resolved_bits = ia_bits - tg_shift;
    let levels = resolved_bits.div_ceil(stride);
    if levels == 0 || levels > 4 {
        return None;
    }
    let start_level = 4 - levels;
    let page_mask = (1u64 << tg_shift) - 1;

    let mut table_base = ttbr & TTBR_BADDR_MASK;
    for level in start_level..=3 {
        let shift = tg_shift + (3 - level) * stride;
        let idx_bits = if level == start_level { ia_bits - shift } else { stride };
        let index = (va >> shift) & ((1u64 << idx_bits) - 1);
        let desc_ipa = table_base.checked_add(index * 8)?;

        let mut raw = [0u8; 8];
        if !phys.read_phys(desc_ipa, &mut raw) {
            return None;
        }
        let desc = u64::from_le_bytes(raw);

        // Bit 0: valid descriptor.
        if (desc & 1) == 0 {
            return None;
        }
        let is_table_or_page = (desc & 2) != 0;

        if level == 3 {
            // Level 3 must be a page descriptor (bits [1:0] == 0b11).
            if !is_table_or_page {
                return None;
            }
            let oa = desc & DESC_OA_MASK_48 & !page_mask;
            return Some(oa | (va & page_mask));
        }

        if !is_table_or_page {
            // Block descriptor (valid at levels 1 and 2 for 4 KiB, level 2 for 16 KiB / 64 KiB).
            let block_allowed =
                (tg_shift == 12 && (level == 1 || level == 2)) || (tg_shift != 12 && level == 2);
            if !block_allowed {
                return None;
            }
            let block_mask = (1u64 << shift) - 1;
            let oa = desc & DESC_OA_MASK_48 & !block_mask;
            return Some(oa | (va & block_mask));
        }

        // Next-level table descriptor.
        table_base = desc & DESC_OA_MASK_48 & !page_mask;
    }

    None
}

// ---------------------------------------------------------------------------
// AArch64 Load/Store Instruction Decoder
// ---------------------------------------------------------------------------

/// Addressing mode for single-register loads and stores.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AddrMode {
    /// `base + offset` (unscaled immediate, unsigned offset, or unprivileged), no writeback.
    Offset(i64),
    /// `base + offset`, write back `base + offset` into `Rn`.
    PreIndex(i64),
    /// Access at `base`, write back `base + offset` into `Rn`.
    PostIndex(i64),
    /// `base + extend_reg(Rm, option, shift)`.
    RegOffset { rm: u8, option: u8, shift: u8 },
}

/// Decoded AArch64 instruction supported by `ISV=0` emulation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DecodedInsn {
    /// Single GPR load/store (`LDR`/`STR`/`LDUR`/`STUR`/`LDTR`/`STTR` + signed variants).
    GprSingle {
        is_write: bool,
        rt: u8,
        rn: u8,
        size: usize,
        sign_extend: bool,
        /// When `true`, target is a 32-bit `W` register (upper 32 bits zeroed).
        width_32: bool,
        addr: AddrMode,
    },
    /// Single SIMD/FP load/store (`B`/`H`/`S`/`D`/`Q`, 1/2/4/8/16 bytes).
    SimdSingle { is_write: bool, rt: u8, rn: u8, size: usize, addr: AddrMode },
    /// Pair GPR load/store (`LDP`/`STP`/`LDNP`/`STNP`/`LDPSW`/`STGP`).
    GprPair { is_write: bool, rt: u8, rt2: u8, rn: u8, elem_size: usize, sign_extend: bool, addr: AddrMode },
    /// Pair SIMD/FP load/store (`LDP`/`STP`/`LDNP`/`STNP` for `S`/`D`/`Q`).
    SimdPair { is_write: bool, rt: u8, rt2: u8, rn: u8, elem_size: usize, addr: AddrMode },
    /// Prefetch (`PRFM`) or data-cache maintenance (`DC *`) on MMIO: harmless no-op.
    Nop,
}

#[inline]
const fn sign_extend_bits(val: u64, from_bits: u32) -> u64 {
    let shift = 64 - from_bits;
    (((val << shift) as i64) >> shift) as u64
}

/// Decode a 32-bit little-endian AArch64 instruction word for `ISV=0` MMIO emulation.
pub fn decode_insn(insn: u32) -> Option<DecodedInsn> {
    // SYS CRn=C7 (DC CIVAC, DC CVAC, DC ZVA, etc.) -> NOP on MMIO.
    if (insn & 0xFFF8_F000) == 0xD508_7000 {
        return Some(DecodedInsn::Nop);
    }

    let op_group = (insn >> 27) & 0b111;
    match op_group {
        0b111 => decode_single_ldst(insn),
        0b101 => decode_pair_ldst(insn),
        _ => None,
    }
}

fn decode_single_ldst(insn: u32) -> Option<DecodedInsn> {
    let size_field = ((insn >> 30) & 0x3) as u8;
    let is_simd = ((insn >> 26) & 1) != 0;
    let mode = (insn >> 24) & 0x3;
    let opc = ((insn >> 22) & 0x3) as u8;
    let rn = ((insn >> 5) & 0x1f) as u8;
    let rt = (insn & 0x1f) as u8;

    // Determine element scale (`0..=4`), direction, and extension semantics.
    let (is_write, scale, sign_extend, width_32, is_prfm) = if !is_simd {
        match opc {
            0b00 => (true, size_field, false, false, false),
            0b01 => (false, size_field, false, size_field < 3, false),
            0b10 => {
                if size_field == 3 {
                    (false, 3, false, false, true)
                } else {
                    (false, size_field, true, false, false)
                }
            }
            0b11 => {
                if size_field < 2 {
                    (false, size_field, true, true, false)
                } else {
                    return None;
                }
            }
            _ => unreachable!(),
        }
    } else {
        match opc {
            0b00 => (true, size_field, false, false, false),
            0b01 => (false, size_field, false, false, false),
            0b10 if size_field == 0 => (true, 4, false, false, false),
            0b11 if size_field == 0 => (false, 4, false, false, false),
            _ => return None,
        }
    };

    let elem_size = 1usize << scale;

    let addr = match mode {
        // Unsigned scaled 12-bit offset.
        0b01 => {
            if is_prfm {
                return Some(DecodedInsn::Nop);
            }
            let imm12 = ((insn >> 10) & 0xfff) as i64;
            AddrMode::Offset(imm12 << scale)
        }
        // Unscaled / post-index / unprivileged / pre-index / register-offset.
        0b00 => {
            let bit21 = (insn >> 21) & 1;
            let idx_bits = (insn >> 10) & 0x3;
            if bit21 == 0 {
                let imm9 = sign_extend_bits(((insn >> 12) & 0x1ff) as u64, 9) as i64;
                match idx_bits {
                    0b00 => {
                        if is_prfm {
                            return Some(DecodedInsn::Nop);
                        }
                        AddrMode::Offset(imm9)
                    }
                    0b01 => {
                        if is_prfm {
                            return None;
                        }
                        AddrMode::PostIndex(imm9)
                    }
                    0b10 => {
                        // Unprivileged load/store exists for GPR only (not SIMD or PRFM).
                        if is_simd || is_prfm {
                            return None;
                        }
                        AddrMode::Offset(imm9)
                    }
                    0b11 => {
                        if is_prfm {
                            return None;
                        }
                        AddrMode::PreIndex(imm9)
                    }
                    _ => unreachable!(),
                }
            } else {
                // Register offset requires bits [11:10] == 0b10.
                if idx_bits != 0b10 {
                    return None;
                }
                let rm = ((insn >> 16) & 0x1f) as u8;
                let option = ((insn >> 13) & 0x7) as u8;
                let s = ((insn >> 12) & 1) != 0;
                if is_prfm {
                    return if (option & 0b010) != 0 { Some(DecodedInsn::Nop) } else { None };
                }
                let shift = if s { scale } else { 0 };
                AddrMode::RegOffset { rm, option, shift }
            }
        }
        _ => return None,
    };

    if is_simd {
        Some(DecodedInsn::SimdSingle { is_write, rt, rn, size: elem_size, addr })
    } else {
        Some(DecodedInsn::GprSingle { is_write, rt, rn, size: elem_size, sign_extend, width_32, addr })
    }
}

fn decode_pair_ldst(insn: u32) -> Option<DecodedInsn> {
    let opc = ((insn >> 30) & 0x3) as u8;
    let is_simd = ((insn >> 26) & 1) != 0;
    let mode = (insn >> 23) & 0x7;
    let is_load = ((insn >> 22) & 1) != 0;
    let imm7 = sign_extend_bits(((insn >> 15) & 0x7f) as u64, 7) as i64;
    let rt2 = ((insn >> 10) & 0x1f) as u8;
    let rn = ((insn >> 5) & 0x1f) as u8;
    let rt = (insn & 0x1f) as u8;

    let (scale, imm_scale, sign_extend) = if !is_simd {
        match opc {
            0b00 => (2u8, 2u8, false),
            0b01 => {
                if mode == 0b000 {
                    // LDNP/STNP do not have opc=01 encodings.
                    return None;
                }
                if is_load {
                    (2u8, 2u8, true) // LDPSW
                } else {
                    (3u8, 4u8, false) // STGP: 16-byte granule offset, tag op is NOP on MMIO
                }
            }
            0b10 => (3u8, 3u8, false),
            _ => return None,
        }
    } else {
        match opc {
            0b00 => (2u8, 2u8, false), // S (4 bytes)
            0b01 => (3u8, 3u8, false), // D (8 bytes)
            0b10 => (4u8, 4u8, false), // Q (16 bytes)
            _ => return None,
        }
    };

    let offset = imm7 << imm_scale;
    let addr = match mode {
        0b000 | 0b010 => AddrMode::Offset(offset),
        0b001 => AddrMode::PostIndex(offset),
        0b011 => AddrMode::PreIndex(offset),
        _ => return None,
    };

    let elem_size = 1usize << scale;
    let is_write = !is_load;

    if is_simd {
        Some(DecodedInsn::SimdPair { is_write, rt, rt2, rn, elem_size, addr })
    } else {
        Some(DecodedInsn::GprPair { is_write, rt, rt2, rn, elem_size, sign_extend, addr })
    }
}

// ---------------------------------------------------------------------------
// Register File Abstraction & Instruction Emulator
// ---------------------------------------------------------------------------

/// Abstract vCPU register access used by [`emulate_isv0`].
pub trait VcpuRegAccess {
    /// Read GPR `X0..=X30`; `reg == 31` returns `0` (`XZR`).
    fn read_gpr(&self, reg: u8) -> Result<u64, VmmError>;
    /// Write GPR `X0..=X30`; `reg == 31` is discarded (`XZR`).
    fn write_gpr(&mut self, reg: u8, val: u64) -> Result<(), VmmError>;
    /// Read base register `X0..=X30` or active `SP` when `rn == 31`.
    fn read_base(&self, rn: u8) -> Result<u64, VmmError>;
    /// Write base register `X0..=X30` or active `SP` when `rn == 31`.
    fn write_base(&mut self, rn: u8, val: u64) -> Result<(), VmmError>;
    /// Read 128-bit SIMD/FP register `Q0..=Q31`.
    fn read_simd(&self, reg: u8) -> Result<[u8; 16], VmmError>;
    /// Write 128-bit SIMD/FP register `Q0..=Q31` (upper unused bytes already zeroed by caller).
    fn write_simd(&mut self, reg: u8, val: [u8; 16]) -> Result<(), VmmError>;
}

/// Fault context reported by the hypervisor on an `ISV=0` Data Abort exit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FaultContext {
    pub fault_va: u64,
    pub fault_ipa: u64,
    pub is_write: bool,
}

/// Outcome error when an `ISV=0` instruction cannot be safely emulated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmulError {
    /// Opcode is not a recognized emulatable load/store or NOP.
    UnhandledInsn(u32),
    /// Computed access crossed a page boundary, targeted a different page than `fault_va`,
    /// or disagreed with the faulting read/write direction.
    FaultMismatch,
    /// Hypervisor register access failed.
    Hv(VmmError),
}

impl From<VmmError> for EmulError {
    fn from(err: VmmError) -> Self {
        Self::Hv(err)
    }
}

/// Extend an index register `Rm` for register-offset addressing (DDI 0487 C6.2.131).
#[inline]
fn extend_reg(val: u64, option: u8, shift: u8) -> u64 {
    let extended = match option {
        0 => (val as u8) as u64,           // UXTB
        1 => (val as u16) as u64,          // UXTH
        2 => (val as u32) as u64,          // UXTW
        3 => val,                          // UXTX / LSL
        4 => ((val as i8) as i64) as u64,  // SXTB
        5 => ((val as i16) as i64) as u64, // SXTH
        6 => ((val as i32) as i64) as u64, // SXTW
        7 => val,                          // SXTX
        _ => val,
    };
    extended.wrapping_shl(u32::from(shift))
}

#[inline]
fn load_extend(raw: u64, size_bytes: usize, sign_extend: bool, width_32: bool) -> u64 {
    let bits = (size_bytes * 8) as u32;
    let masked = if bits == 64 { raw } else { raw & ((1u64 << bits) - 1) };
    let val = if sign_extend { sign_extend_bits(masked, bits) } else { masked };
    if width_32 { val & 0xFFFF_FFFF } else { val }
}

/// Compute `(access_va, writeback_base)` from base register value and addressing mode.
fn eval_addr(regs: &dyn VcpuRegAccess, rn: u8, addr: AddrMode) -> Result<(u64, Option<u64>), VmmError> {
    let base = regs.read_base(rn)?;
    match addr {
        AddrMode::Offset(off) => Ok((base.wrapping_add_signed(off), None)),
        AddrMode::PreIndex(off) => {
            let eff = base.wrapping_add_signed(off);
            Ok((eff, Some(eff)))
        }
        AddrMode::PostIndex(off) => Ok((base, Some(base.wrapping_add_signed(off)))),
        AddrMode::RegOffset { rm, option, shift } => {
            let rm_val = regs.read_gpr(rm)?;
            let off = extend_reg(rm_val, option, shift);
            Ok((base.wrapping_add(off), None))
        }
    }
}

/// Enforce the single-page and faulting-direction invariant before touching MMIO:
/// - Access direction must match `fault.is_write`.
/// - `[va, va + total_size)` must lie completely inside the 4 KiB page of `fault.fault_va`.
///
/// Returns the corresponding guest physical address inside `fault.fault_ipa`'s 4 KiB page.
fn validate_and_map_access(
    va: u64,
    total_size: usize,
    is_write: bool,
    fault: FaultContext,
) -> Result<u64, EmulError> {
    if is_write != fault.is_write {
        return Err(EmulError::FaultMismatch);
    }
    let page = ARCH_MIN_PAGE_SIZE as u64;
    let page_mask = !(page - 1);
    let page_off = va & !page_mask;
    if (va & page_mask) != (fault.fault_va & page_mask) {
        return Err(EmulError::FaultMismatch);
    }
    let end_off = page_off.checked_add(total_size as u64).ok_or(EmulError::FaultMismatch)?;
    if end_off > page {
        return Err(EmulError::FaultMismatch);
    }
    Ok((fault.fault_ipa & page_mask) | page_off)
}

/// Read `len` bytes (`1, 2, 4, 8, 16, or 32`) from `mmio` in chunks of up to 8 bytes.
fn mmio_read_bytes(mmio: &MmioRouter, base_ipa: u64, buf: &mut [u8]) {
    let mut off = 0usize;
    while off < buf.len() {
        let rem = buf.len() - off;
        let chunk = if rem >= 8 {
            8
        } else if rem >= 4 {
            4
        } else if rem >= 2 {
            2
        } else {
            1
        };
        let val = mmio.read(base_ipa + off as u64, chunk).unwrap_or(0);
        let bytes = val.to_le_bytes();
        buf[off..off + chunk].copy_from_slice(&bytes[..chunk]);
        off += chunk;
    }
}

/// Write `buf` bytes (`1, 2, 4, 8, 16, or 32`) to `mmio` in chunks of up to 8 bytes.
fn mmio_write_bytes(mmio: &MmioRouter, base_ipa: u64, buf: &[u8]) {
    let mut off = 0usize;
    while off < buf.len() {
        let rem = buf.len() - off;
        let chunk = if rem >= 8 {
            8
        } else if rem >= 4 {
            4
        } else if rem >= 2 {
            2
        } else {
            1
        };
        let mut bytes = [0u8; 8];
        bytes[..chunk].copy_from_slice(&buf[off..off + chunk]);
        let val = u64::from_le_bytes(bytes);
        let _ = mmio.write(base_ipa + off as u64, chunk, val);
        off += chunk;
    }
}

/// Decode and emulate one faulting `ISV=0` AArch64 instruction against `regs` and `mmio`.
///
/// Caller advances `PC` by 4 when this returns `Ok(())`, and injects a Data Abort into EL1
/// when this returns `Err(_)`.
pub fn emulate_isv0(
    insn: u32,
    fault: FaultContext,
    regs: &mut dyn VcpuRegAccess,
    mmio: &MmioRouter,
) -> Result<(), EmulError> {
    let decoded = decode_insn(insn).ok_or(EmulError::UnhandledInsn(insn))?;

    match decoded {
        DecodedInsn::Nop => Ok(()),
        DecodedInsn::GprSingle { is_write, rt, rn, size, sign_extend, width_32, addr } => {
            let (va, wb) = eval_addr(regs, rn, addr)?;
            let ipa = validate_and_map_access(va, size, is_write, fault)?;

            if is_write {
                let val = regs.read_gpr(rt)?;
                let _ = mmio.write(ipa, size, val);
            } else {
                let raw = mmio.read(ipa, size).unwrap_or(0);
                let val = load_extend(raw, size, sign_extend, width_32);
                regs.write_gpr(rt, val)?;
            }

            if let Some(new_base) = wb {
                regs.write_base(rn, new_base)?;
            }
            Ok(())
        }
        DecodedInsn::SimdSingle { is_write, rt, rn, size, addr } => {
            let (va, wb) = eval_addr(regs, rn, addr)?;
            let ipa = validate_and_map_access(va, size, is_write, fault)?;

            if is_write {
                let q = regs.read_simd(rt)?;
                mmio_write_bytes(mmio, ipa, &q[..size]);
            } else {
                let mut q = [0u8; 16];
                mmio_read_bytes(mmio, ipa, &mut q[..size]);
                regs.write_simd(rt, q)?;
            }

            if let Some(new_base) = wb {
                regs.write_base(rn, new_base)?;
            }
            Ok(())
        }
        DecodedInsn::GprPair { is_write, rt, rt2, rn, elem_size, sign_extend, addr } => {
            let (va, wb) = eval_addr(regs, rn, addr)?;
            let total = elem_size * 2;
            let ipa = validate_and_map_access(va, total, is_write, fault)?;

            if is_write {
                let v1 = regs.read_gpr(rt)?;
                let v2 = regs.read_gpr(rt2)?;
                let _ = mmio.write(ipa, elem_size, v1);
                let _ = mmio.write(ipa + elem_size as u64, elem_size, v2);
            } else {
                let r1 = mmio.read(ipa, elem_size).unwrap_or(0);
                let r2 = mmio.read(ipa + elem_size as u64, elem_size).unwrap_or(0);
                let width_32 = elem_size == 4 && !sign_extend;
                let v1 = load_extend(r1, elem_size, sign_extend, width_32);
                let v2 = load_extend(r2, elem_size, sign_extend, width_32);
                regs.write_gpr(rt, v1)?;
                regs.write_gpr(rt2, v2)?;
            }

            if let Some(new_base) = wb {
                regs.write_base(rn, new_base)?;
            }
            Ok(())
        }
        DecodedInsn::SimdPair { is_write, rt, rt2, rn, elem_size, addr } => {
            let (va, wb) = eval_addr(regs, rn, addr)?;
            let total = elem_size * 2;
            let ipa = validate_and_map_access(va, total, is_write, fault)?;

            if is_write {
                let q1 = regs.read_simd(rt)?;
                let q2 = regs.read_simd(rt2)?;
                mmio_write_bytes(mmio, ipa, &q1[..elem_size]);
                mmio_write_bytes(mmio, ipa + elem_size as u64, &q2[..elem_size]);
            } else {
                let mut q1 = [0u8; 16];
                let mut q2 = [0u8; 16];
                mmio_read_bytes(mmio, ipa, &mut q1[..elem_size]);
                mmio_read_bytes(mmio, ipa + elem_size as u64, &mut q2[..elem_size]);
                regs.write_simd(rt, q1)?;
                regs.write_simd(rt2, q2)?;
            }

            if let Some(new_base) = wb {
                regs.write_base(rn, new_base)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
