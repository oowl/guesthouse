// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::sync::{Arc, Mutex};

use super::*;
use crate::traits::MmioDevice;

#[derive(Default)]
struct FakeRegs {
    x: [u64; 31],
    sp: u64,
    q: [[u8; 16]; 32],
}

impl VcpuRegAccess for FakeRegs {
    fn read_gpr(&self, reg: u8) -> Result<u64, VmmError> {
        if reg == 31 { Ok(0) } else { Ok(self.x[reg as usize]) }
    }
    fn write_gpr(&mut self, reg: u8, val: u64) -> Result<(), VmmError> {
        if reg < 31 {
            self.x[reg as usize] = val;
        }
        Ok(())
    }
    fn read_base(&self, rn: u8) -> Result<u64, VmmError> {
        if rn == 31 { Ok(self.sp) } else { Ok(self.x[rn as usize]) }
    }
    fn write_base(&mut self, rn: u8, val: u64) -> Result<(), VmmError> {
        if rn == 31 {
            self.sp = val;
        } else {
            self.x[rn as usize] = val;
        }
        Ok(())
    }
    fn read_simd(&self, reg: u8) -> Result<[u8; 16], VmmError> {
        Ok(self.q[reg as usize])
    }
    fn write_simd(&mut self, reg: u8, val: [u8; 16]) -> Result<(), VmmError> {
        self.q[reg as usize] = val;
        Ok(())
    }
}

struct ScratchMmio {
    mem: Mutex<Vec<u8>>,
}

impl ScratchMmio {
    fn new(size: usize) -> Arc<Self> {
        Arc::new(Self { mem: Mutex::new(vec![0u8; size]) })
    }
}

impl MmioDevice for ScratchMmio {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let mem = self.mem.lock().unwrap();
        let off = offset as usize;
        let mut b = [0u8; 8];
        b[..size].copy_from_slice(&mem[off..off + size]);
        u64::from_le_bytes(b)
    }
    fn write(&self, offset: u64, size: usize, value: u64) {
        let mut mem = self.mem.lock().unwrap();
        let off = offset as usize;
        let b = value.to_le_bytes();
        mem[off..off + size].copy_from_slice(&b[..size]);
    }
    fn name(&self) -> &'static str {
        "scratch"
    }
}

fn make_router(base: u64, dev: Arc<ScratchMmio>) -> MmioRouter {
    let mut b = MmioRouter::builder();
    b.register(base, 0x2000, dev);
    b.build().unwrap()
}

const fn enc_uimm(size: u32, v: u32, opc: u32, imm12: u32, rn: u32, rt: u32) -> u32 {
    (size << 30) | (0b111 << 27) | (v << 26) | (0b01 << 24) | (opc << 22) | (imm12 << 10) | (rn << 5) | rt
}

const fn enc_imm9(size: u32, v: u32, opc: u32, imm9: i32, idx: u32, rn: u32, rt: u32) -> u32 {
    let imm = (imm9 as u32) & 0x1ff;
    (size << 30) | (0b111 << 27) | (v << 26) | (opc << 22) | (imm << 12) | (idx << 10) | (rn << 5) | rt
}

#[allow(clippy::too_many_arguments)]
const fn enc_reg_off(size: u32, v: u32, opc: u32, rm: u32, opt: u32, s: u32, rn: u32, rt: u32) -> u32 {
    (size << 30)
        | (0b111 << 27)
        | (v << 26)
        | (opc << 22)
        | (1 << 21)
        | (rm << 16)
        | (opt << 13)
        | (s << 12)
        | (0b10 << 10)
        | (rn << 5)
        | rt
}

#[allow(clippy::too_many_arguments)]
const fn enc_pair(opc: u32, v: u32, mode: u32, is_load: u32, imm7: i32, rt2: u32, rn: u32, rt: u32) -> u32 {
    let imm = (imm7 as u32) & 0x7f;
    (opc << 30)
        | (0b101 << 27)
        | (v << 26)
        | (mode << 23)
        | (is_load << 22)
        | (imm << 15)
        | (rt2 << 10)
        | (rn << 5)
        | rt
}

#[test]
fn decode_and_emulate_single_widths_and_sign_extensions() {
    let base_ipa = 0x1000_0000u64;
    let base_va = 0xffff_0000_1000_0000u64;
    let dev = ScratchMmio::new(0x2000);
    let router = make_router(base_ipa, dev.clone());
    let mut regs = FakeRegs::default();
    regs.x[1] = base_va;

    // STR X0, [X1, #0x10] (64-bit unsigned offset: imm12=2 -> 2*8=0x10)
    regs.x[0] = 0x1122_3344_8090_a0f0;
    let str_x0 = enc_uimm(0b11, 0, 0b00, 2, 1, 0);
    emulate_isv0(
        str_x0,
        FaultContext { fault_va: base_va + 0x10, fault_ipa: base_ipa + 0x10, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(dev.read(0x10, 8), 0x1122_3344_8090_a0f0);

    // LDRB W2, [X1, #0x10] -> 0xf0
    let ldrb_w2 = enc_uimm(0b00, 0, 0b01, 0x10, 1, 2);
    emulate_isv0(
        ldrb_w2,
        FaultContext { fault_va: base_va + 0x10, fault_ipa: base_ipa + 0x10, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[2], 0xf0);

    // LDRSB X3, [X1, #0x10] -> sign-extended 64-bit -16
    let ldrsb_x3 = enc_uimm(0b00, 0, 0b10, 0x10, 1, 3);
    emulate_isv0(
        ldrsb_x3,
        FaultContext { fault_va: base_va + 0x10, fault_ipa: base_ipa + 0x10, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[3], (-16i64) as u64);

    // LDRSB W4, [X1, #0x10] -> sign-extended 32-bit 0xffff_fff0
    let ldrsb_w4 = enc_uimm(0b00, 0, 0b11, 0x10, 1, 4);
    emulate_isv0(
        ldrsb_w4,
        FaultContext { fault_va: base_va + 0x10, fault_ipa: base_ipa + 0x10, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[4], 0xffff_fff0);

    // LDRSH X5, [X1, #0x10] -> low 16 bits 0xa0f0 -> sign-extended 64-bit
    let ldrsh_x5 = enc_uimm(0b01, 0, 0b10, 0x08, 1, 5);
    emulate_isv0(
        ldrsh_x5,
        FaultContext { fault_va: base_va + 0x10, fault_ipa: base_ipa + 0x10, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[5], 0xffff_ffff_ffff_a0f0);

    // LDRSW X6, [X1, #0x10] -> low 32 bits 0x8090_a0f0 -> sign-extended 64-bit
    let ldrsw_x6 = enc_uimm(0b10, 0, 0b10, 0x04, 1, 6);
    emulate_isv0(
        ldrsw_x6,
        FaultContext { fault_va: base_va + 0x10, fault_ipa: base_ipa + 0x10, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[6], 0xffff_ffff_8090_a0f0);
}

#[test]
fn decode_and_emulate_pre_post_writeback_reg_offset_and_pair() {
    let base_ipa = 0x2000_0000u64;
    let base_va = 0xffff_8000_2000_0000u64;
    let dev = ScratchMmio::new(0x2000);
    let router = make_router(base_ipa, dev.clone());
    let mut regs = FakeRegs::default();
    regs.x[1] = base_va + 0x20;
    regs.x[0] = 0xaaaa_bbbb_cccc_dddd;

    // STR X0, [X1, #8]! (pre-indexed)
    let str_pre = enc_imm9(0b11, 0, 0b00, 8, 0b11, 1, 0);
    emulate_isv0(
        str_pre,
        FaultContext { fault_va: base_va + 0x28, fault_ipa: base_ipa + 0x28, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(dev.read(0x28, 8), 0xaaaa_bbbb_cccc_dddd);
    assert_eq!(regs.x[1], base_va + 0x28);

    // LDR X2, [X1], #-8 (post-indexed)
    let ldr_post = enc_imm9(0b11, 0, 0b01, -8, 0b01, 1, 2);
    emulate_isv0(
        ldr_post,
        FaultContext { fault_va: base_va + 0x28, fault_ipa: base_ipa + 0x28, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[2], 0xaaaa_bbbb_cccc_dddd);
    assert_eq!(regs.x[1], base_va + 0x20);

    // STUR / LDUR (unscaled negative offset) with SP (rn = 31)
    regs.sp = base_va + 0x40;
    regs.x[9] = 0x5566_7788;
    let stur_w9 = enc_imm9(0b10, 0, 0b00, -4, 0b00, 31, 9);
    emulate_isv0(
        stur_w9,
        FaultContext { fault_va: base_va + 0x3c, fault_ipa: base_ipa + 0x3c, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(dev.read(0x3c, 4), 0x5566_7788);

    // STR W3, [X1, W4, UXTW #2] (register offset)
    regs.x[3] = 0x1234_5678;
    regs.x[4] = 0xffff_ffff_0000_0003; // UXTW masks upper 32 bits -> 3 << 2 = 12 -> 0x2c
    let str_reg = enc_reg_off(0b10, 0, 0b00, 4, 0b010, 1, 1, 3);
    emulate_isv0(
        str_reg,
        FaultContext { fault_va: base_va + 0x2c, fault_ipa: base_ipa + 0x2c, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(dev.read(0x2c, 4), 0x1234_5678);

    // STP X5, X6, [X1, #0x40]! (64-bit pair pre-index: imm7=8 -> 8*8=0x40)
    regs.x[5] = 0x0102_0304_0506_0708;
    regs.x[6] = 0x090a_0b0c_0d0e_0f10;
    let stp_pre = enc_pair(0b10, 0, 0b011, 0, 8, 6, 1, 5);
    emulate_isv0(
        stp_pre,
        FaultContext { fault_va: base_va + 0x60, fault_ipa: base_ipa + 0x60, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(dev.read(0x60, 8), 0x0102_0304_0506_0708);
    assert_eq!(dev.read(0x68, 8), 0x090a_0b0c_0d0e_0f10);
    assert_eq!(regs.x[1], base_va + 0x60);

    // LDP X7, X8, [X1] (64-bit pair signed offset 0)
    let ldp_off = enc_pair(0b10, 0, 0b010, 1, 0, 8, 1, 7);
    emulate_isv0(
        ldp_off,
        FaultContext { fault_va: base_va + 0x60, fault_ipa: base_ipa + 0x60, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[7], 0x0102_0304_0506_0708);
    assert_eq!(regs.x[8], 0x090a_0b0c_0d0e_0f10);

    // LDPSW X10, X11, [X1] (sign-extending 32-bit pair load)
    dev.write(0x80, 4, 0x8000_0001);
    dev.write(0x84, 4, 0x7fff_ffff);
    regs.x[1] = base_va + 0x80;
    let ldpsw = enc_pair(0b01, 0, 0b010, 1, 0, 11, 1, 10);
    emulate_isv0(
        ldpsw,
        FaultContext { fault_va: base_va + 0x80, fault_ipa: base_ipa + 0x80, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.x[10], 0xffff_ffff_8000_0001);
    assert_eq!(regs.x[11], 0x0000_0000_7fff_ffff);

    // SIMD 128-bit STR Q2, [X1, #0x10] & LDR Q3, [X1, #0x10]
    regs.q[2] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let str_q2 = enc_uimm(0b00, 1, 0b10, 1, 1, 2); // imm12=1 << 4 = 0x10
    emulate_isv0(
        str_q2,
        FaultContext { fault_va: base_va + 0x90, fault_ipa: base_ipa + 0x90, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap();
    let ldr_q3 = enc_uimm(0b00, 1, 0b11, 1, 1, 3);
    emulate_isv0(
        ldr_q3,
        FaultContext { fault_va: base_va + 0x90, fault_ipa: base_ipa + 0x90, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap();
    assert_eq!(regs.q[3], regs.q[2]);

    // PRFM and DC CIVAC are harmless NOPs on MMIO.
    let prfm = enc_uimm(0b11, 0, 0b10, 0, 1, 0);
    let dc_civac = 0xd50b_7e20u32;
    assert_eq!(decode_insn(prfm), Some(DecodedInsn::Nop));
    assert_eq!(decode_insn(dc_civac), Some(DecodedInsn::Nop));
    emulate_isv0(
        dc_civac,
        FaultContext { fault_va: base_va + 0x90, fault_ipa: base_ipa + 0x90, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap();
}

#[test]
fn rejects_cross_page_and_direction_mismatch_without_side_effects() {
    let base_ipa = 0x3000_0000u64;
    let base_va = 0xffff_8000_3000_0000u64;
    let dev = ScratchMmio::new(0x2000);
    let router = make_router(base_ipa, dev.clone());
    let mut regs = FakeRegs::default();
    regs.x[0] = 0xdead_beef_cafe_babe;
    // 4 bytes from 4 KiB page boundary: an 8-byte store crosses the page!
    regs.x[1] = base_va + 0x0ffc;

    let str_pre = enc_imm9(0b11, 0, 0b00, 0, 0b11, 1, 0);
    let err = emulate_isv0(
        str_pre,
        FaultContext { fault_va: base_va + 0x0ffc, fault_ipa: base_ipa + 0x0ffc, is_write: true },
        &mut regs,
        &router,
    )
    .unwrap_err();
    assert_eq!(err, EmulError::FaultMismatch);
    assert_eq!(dev.read(0x0ffc, 8), 0);

    // Direction mismatch: store instruction on a read fault must be rejected.
    regs.x[1] = base_va + 0x10;
    let err = emulate_isv0(
        str_pre,
        FaultContext { fault_va: base_va + 0x10, fault_ipa: base_ipa + 0x10, is_write: false },
        &mut regs,
        &router,
    )
    .unwrap_err();
    assert_eq!(err, EmulError::FaultMismatch);
    assert_eq!(dev.read(0x10, 8), 0);
}

#[test]
fn stage1_page_table_walker_translates_4k_and_16k_tables() {
    struct FlatPhys {
        base: u64,
        data: Vec<u8>,
    }
    impl FlatPhys {
        fn write_u64(&mut self, ipa: u64, val: u64) {
            let off = (ipa - self.base) as usize;
            self.data[off..off + 8].copy_from_slice(&val.to_le_bytes());
        }
    }
    impl GuestPhysReader for FlatPhys {
        fn read_phys(&self, ipa: u64, buf: &mut [u8]) -> bool {
            let Some(off) = ipa.checked_sub(self.base).map(|v| v as usize) else {
                return false;
            };
            if off + buf.len() > self.data.len() {
                return false;
            }
            buf.copy_from_slice(&self.data[off..off + buf.len()]);
            true
        }
    }

    let base = 0x4000_0000u64;
    let mut phys = FlatPhys { base, data: vec![0u8; 256 * 1024] };

    // 1. MMU disabled -> identity translation.
    let mmu_off = Stage1MmuState { sctlr_el1: 0, tcr_el1: 0, ttbr0_el1: 0, ttbr1_el1: 0 };
    assert_eq!(translate_va_to_ipa(&mmu_off, 0x0000_1234, &phys), Some(0x0000_1234));

    // 2. 4 KiB granule, 48-bit VA (T1SZ=16, TG1=0b10), 4-level walk in TTBR1.
    let l0 = base;
    let l1 = base + 0x1000;
    let l2 = base + 0x2000;
    let l3 = base + 0x3000;
    let target_page = 0x4001_0000u64;
    let va = 0xffff_8000_0020_1abc_u64;
    // Extract indices for 48-bit 4 KiB VA:
    let i0 = (va >> 39) & 0x1ff;
    let i1 = (va >> 30) & 0x1ff;
    let i2 = (va >> 21) & 0x1ff;
    let i3 = (va >> 12) & 0x1ff;
    phys.write_u64(l0 + i0 * 8, l1 | 0b11);
    phys.write_u64(l1 + i1 * 8, l2 | 0b11);
    phys.write_u64(l2 + i2 * 8, l3 | 0b11);
    phys.write_u64(l3 + i3 * 8, target_page | 0b11);

    let mmu_4k = Stage1MmuState {
        sctlr_el1: 1,
        tcr_el1: (16 << 16) | (0b10 << 30), // T1SZ=16, TG1=4KiB
        ttbr0_el1: 0,
        ttbr1_el1: l0 | (0x42u64 << 48), // non-zero ASID must be ignored
    };
    assert_eq!(translate_va_to_ipa(&mmu_4k, va, &phys), Some(target_page | 0xabc));
    assert_eq!(translate_va_to_ipa(&mmu_4k, va + 0x1000, &phys), None);

    // 3. 16 KiB granule, 47-bit VA (T0SZ=17, TG0=0b10), 3-level walk in TTBR0 (levels 1,2,3).
    let t1 = base + 0x10000;
    let t2 = base + 0x14000;
    let t3 = base + 0x18000;
    let va16 = 0x0000_0000_0400_5678_u64;
    let j1 = (va16 >> 36) & 0x7ff;
    let j2 = (va16 >> 25) & 0x7ff;
    let j3 = (va16 >> 14) & 0x7ff;
    let target16 = 0x4002_0000u64;
    phys.write_u64(t1 + j1 * 8, t2 | 0b11);
    phys.write_u64(t2 + j2 * 8, t3 | 0b11);
    phys.write_u64(t3 + j3 * 8, target16 | 0b11);

    let mmu_16k = Stage1MmuState {
        sctlr_el1: 1,
        tcr_el1: 17 | (0b10 << 14), // T0SZ=17, TG0=16KiB
        ttbr0_el1: t1,
        ttbr1_el1: 0,
    };
    assert_eq!(translate_va_to_ipa(&mmu_16k, va16, &phys), Some(target16 | (va16 & 0x3fff)));

    // 4. 4 KiB granule 2 MiB block descriptor at level 2 (bits [1:0] == 0b01).
    let block_va = 0xffff_8000_0040_1234_u64;
    let bi2 = (block_va >> 21) & 0x1ff;
    let block_oa = 0x4020_0000u64; // 2 MiB aligned
    phys.write_u64(l2 + bi2 * 8, block_oa | 0b01);
    assert_eq!(translate_va_to_ipa(&mmu_4k, block_va, &phys), Some(block_oa | (block_va & 0x1f_ffff)));
}
