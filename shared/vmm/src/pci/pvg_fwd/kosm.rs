// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! BAR 4 Page 1 Kosmodrom register bank, early UEFI GOP framebuffer, and BAR 2 hostmem discard.

use std::sync::atomic::Ordering;

use super::*;
use crate::layout::host_page_size;

impl PvgFwdPci {
    fn hostmem_discard(&self, off: u64, len: u64) {
        let Some(ref hm) = self.hostmem else {
            return;
        };
        let align = host_page_size() as u64;
        if len == 0 || len > PVG_FWD_HOSTMEM_DISCARD_MAX {
            return;
        }
        if (off & (align - 1)) != 0 || (len & (align - 1)) != 0 {
            return;
        }
        if off > self.hostmem_size || len > self.hostmem_size - off {
            return;
        }
        let _ = hm.discard_range(off, len as usize);
    }

    fn kosm_fb_read(&self, reg_off: u64) -> u32 {
        let regs = self.regs.lock().unwrap();
        match reg_off {
            PVG_FWD_KOSM_FB_ON => regs.fb_on,
            PVG_FWD_KOSM_FB_COUNT => u32::from(regs.fb_on != 0 && regs.fb_mode != 0),
            PVG_FWD_KOSM_FB_SELECT => regs.fb_select,
            PVG_FWD_KOSM_FB_SIZE => {
                if regs.fb_on != 0 && regs.fb_mode != 0 && regs.fb_select == 0 {
                    regs.fb_mode
                } else {
                    PVG_FWD_KOSM_FB_NONE
                }
            }
            PVG_FWD_KOSM_FB_PAGE => regs.fb_page,
            PVG_FWD_KOSM_FB_LENGTH => regs.fb_length,
            PVG_FWD_KOSM_FB_DEPTH => regs.fb_depth,
            _ => 0,
        }
    }

    fn kosm_fb_write(&self, reg_off: u64, value: u32) {
        let send_msg = {
            let mut regs = self.regs.lock().unwrap();
            let mut tell: Option<(bool, u32)> = None;
            match reg_off {
                PVG_FWD_KOSM_FB_ON => {
                    regs.fb_on = value & 1;
                    if regs.fb_on == 0 {
                        regs.fb_select = 0;
                        regs.fb_page = 0;
                        regs.fb_length = 0;
                        regs.fb_depth = 0;
                        tell = Some((false, 0));
                    }
                }
                PVG_FWD_KOSM_FB_SELECT => regs.fb_select = value,
                PVG_FWD_KOSM_FB_PAGE => regs.fb_page = value,
                PVG_FWD_KOSM_FB_LENGTH => regs.fb_length = value,
                PVG_FWD_KOSM_FB_DEPTH => regs.fb_depth = value,
                PVG_FWD_KOSM_FB_MODE => {
                    let bytes = u64::from(value & 0xffff) * u64::from(value >> 16) * 4;
                    if regs.fb_on != 0
                        && regs.fb_mode != 0
                        && value == regs.fb_mode
                        && regs.fb_page != 0
                        && regs.fb_depth == 32
                        && bytes <= u64::from(regs.fb_length)
                    {
                        tell = Some((true, value));
                    } else {
                        tell = Some((false, 0));
                    }
                }
                _ => {}
            }

            tell.and_then(|(shown, mode)| {
                if !shown && !regs.fb_shown {
                    return None;
                }
                regs.fb_shown = shown;
                if shown {
                    Some(PvgFwdMessage {
                        kind: PVG_FWD_EARLY_FB,
                        arg: 0,
                        a: u64::from(regs.fb_page) << 14,
                        b: u64::from(mode & 0xffff) | (u64::from(mode >> 16) << 32),
                        c: u64::from(regs.fb_length),
                    })
                } else {
                    Some(PvgFwdMessage { kind: PVG_FWD_EARLY_FB, ..Default::default() })
                }
            })
        };

        if let Some(msg) = send_msg {
            let _ = self.send_async(msg);
        }
    }

    pub(super) fn kosm_reg_read(&self, reg_off: u64, size: usize) -> u64 {
        if self.kosm_only && (PVG_FWD_KOSM_FB..PVG_FWD_KOSM_FB_END).contains(&reg_off) {
            return u64::from(self.kosm_fb_read(reg_off & !3));
        }
        let regs = self.regs.lock().unwrap();
        let mut value = match reg_off & !7 {
            PVG_FWD_KOSM_ID => u64::from(PVG_FWD_KOSM_ID_VALUE),
            PVG_FWD_KOSM_STATUS => {
                let gone_bit =
                    if self.shared.gone.load(Ordering::Acquire) { PVG_FWD_KOSM_STATUS_GONE } else { 0 };
                u64::from(regs.kosm_status | gone_bit)
            }
            PVG_FWD_KOSM_KBLOCK
            | PVG_FWD_KOSM_KBLOCK_SIZE
            | PVG_FWD_KOSM_DEVPAGE
            | PVG_FWD_KOSM_DISCARD_OFF => regs.kosm_reg[(reg_off / 8) as usize],
            PVG_FWD_KOSM_HOSTMEM_SIZE => self.hostmem_size,
            _ => 0,
        };
        if size == 4 {
            value = (value >> ((reg_off & 4) * 8)) & 0xffff_ffff;
        }
        value
    }

    pub(super) fn kosm_reg_write(&self, reg_off: u64, size: usize, value: u64) {
        if self.kosm_only && (PVG_FWD_KOSM_FB..PVG_FWD_KOSM_FB_END).contains(&reg_off) {
            self.kosm_fb_write(reg_off & !3, value as u32);
            return;
        }
        let reg = reg_off & !7;
        match reg {
            PVG_FWD_KOSM_KBLOCK
            | PVG_FWD_KOSM_KBLOCK_SIZE
            | PVG_FWD_KOSM_DEVPAGE
            | PVG_FWD_KOSM_DISCARD_OFF => {
                let mut regs = self.regs.lock().unwrap();
                let slot = &mut regs.kosm_reg[(reg / 8) as usize];
                update_reg64(slot, reg_off, size, value);
            }
            PVG_FWD_KOSM_DISCARD_LEN => {
                let discard_args = {
                    let mut regs = self.regs.lock().unwrap();
                    let slot = &mut regs.kosm_reg[(reg / 8) as usize];
                    update_reg64(slot, reg_off, size, value);
                    let trigger = size == 8 || (reg_off & 4) != 0;
                    if trigger {
                        let off = regs.kosm_reg[(PVG_FWD_KOSM_DISCARD_OFF / 8) as usize];
                        let len = regs.kosm_reg[(PVG_FWD_KOSM_DISCARD_LEN / 8) as usize];
                        Some((off, len))
                    } else {
                        None
                    }
                };
                if let Some((off, len)) = discard_args {
                    self.hostmem_discard(off, len);
                }
            }
            PVG_FWD_KOSM_SETUP => {
                if self.shared.gone.load(Ordering::Acquire) {
                    return;
                }
                let (kblock, devpage, kblock_size, hm_gpa) = {
                    let regs = self.regs.lock().unwrap();
                    (
                        regs.kosm_reg[(PVG_FWD_KOSM_KBLOCK / 8) as usize],
                        regs.kosm_reg[(PVG_FWD_KOSM_DEVPAGE / 8) as usize],
                        regs.kosm_reg[(PVG_FWD_KOSM_KBLOCK_SIZE / 8) as usize],
                        regs.hostmem_gpa,
                    )
                };
                if !self.send_clock() {
                    return;
                }
                if !self.send_hostmem_gpa(hm_gpa) {
                    return;
                }
                let setup_msg =
                    PvgFwdMessage { kind: PVG_FWD_SETUP_KOSM, arg: 0, a: kblock, b: devpage, c: kblock_size };
                if !self.send_async(setup_msg) {
                    return;
                }
                {
                    let mut regs = self.regs.lock().unwrap();
                    regs.kosm_status |= PVG_FWD_KOSM_STATUS_SET;
                }
                self.shared.devpage_gpa.store(devpage, Ordering::Release);
                self.shared.kosm_set.store(true, Ordering::Release);
            }
            _ => {}
        }
    }
}

#[inline]
fn update_reg64(slot: &mut u64, reg_off: u64, size: usize, value: u64) {
    if size == 8 {
        *slot = value;
    } else if (reg_off & 4) != 0 {
        *slot = (*slot & 0x0000_0000_ffff_ffff) | ((value & 0xffff_ffff) << 32);
    } else {
        *slot = (*slot & 0xffff_ffff_0000_0000) | (value & 0xffff_ffff);
    }
}
