// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! xHCI TRB encoding/decoding, bounded ring cursor traversal, and Event Ring producer.

use super::regs::*;
use crate::mem::GuestMemory;

/// Decoded 16-byte xHCI Transfer Request Block.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Trb {
    pub(super) param: u64,
    pub(super) status: u32,
    pub(super) control: u32,
}

impl Trb {
    #[inline]
    pub(super) fn read(mem: &GuestMemory, gpa: u64) -> Option<Self> {
        let mut raw = [0u8; 16];
        mem.read_bytes(gpa, &mut raw)?;
        Some(Self {
            param: u64::from_le_bytes(raw[0..8].try_into().ok()?),
            status: u32::from_le_bytes(raw[8..12].try_into().ok()?),
            control: u32::from_le_bytes(raw[12..16].try_into().ok()?),
        })
    }

    #[inline]
    pub(super) fn write(self, mem: &GuestMemory, gpa: u64) -> bool {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&self.param.to_le_bytes());
        raw[8..12].copy_from_slice(&self.status.to_le_bytes());
        raw[12..16].copy_from_slice(&self.control.to_le_bytes());
        mem.write_bytes(gpa, &raw).is_some()
    }

    #[inline]
    pub(super) const fn cycle(&self) -> bool {
        (self.control & 1) != 0
    }

    #[inline]
    pub(super) const fn trb_type(&self) -> u32 {
        (self.control >> 10) & 0x3f
    }

    #[inline]
    pub(super) const fn toggle_cycle(&self) -> bool {
        (self.control & (1 << 1)) != 0
    }

    #[inline]
    pub(super) const fn isp(&self) -> bool {
        (self.control & (1 << 2)) != 0
    }

    #[inline]
    pub(super) const fn chain(&self) -> bool {
        (self.control & (1 << 4)) != 0
    }

    #[inline]
    pub(super) const fn ioc(&self) -> bool {
        (self.control & (1 << 5)) != 0
    }

    #[inline]
    pub(super) const fn idt(&self) -> bool {
        (self.control & (1 << 6)) != 0
    }

    #[inline]
    pub(super) const fn slot_id(&self) -> u8 {
        ((self.control >> 24) & 0xff) as u8
    }

    #[inline]
    pub(super) const fn transfer_len(&self) -> usize {
        (self.status & 0x0001_ffff) as usize
    }

    /// Direction bit used by Data Stage and Status Stage TRBs (`1` = IN, `0` = OUT).
    #[inline]
    pub(super) const fn dir_in(&self) -> bool {
        (self.control & (1 << 16)) != 0
    }

    #[inline]
    pub(super) const fn inline_data(&self) -> [u8; 8] {
        self.param.to_le_bytes()
    }

    pub(super) fn cmd_completion(cmd_trb_gpa: u64, cc: u32, slot_id: u8) -> Self {
        Self {
            param: cmd_trb_gpa & !0xf,
            status: (cc & 0xff) << 24,
            control: (TRB_CMD_COMPLETION << 10) | (u32::from(slot_id) << 24),
        }
    }

    pub(super) fn transfer_event(
        trb_gpa: u64,
        cc: u32,
        residual: u32,
        slot_id: u8,
        dci: u8,
        ed: bool,
    ) -> Self {
        Self {
            param: trb_gpa,
            status: ((cc & 0xff) << 24) | (residual & 0x00ff_ffff),
            control: (TRB_TRANSFER_EVENT << 10)
                | (if ed { 1 << 2 } else { 0 })
                | (u32::from(dci & 0x1f) << 16)
                | (u32::from(slot_id) << 24),
        }
    }

    pub(super) fn port_status_change(port_id: u8) -> Self {
        Self {
            param: u64::from(port_id) << 24,
            status: CC_SUCCESS << 24,
            control: TRB_PORT_STATUS_CHANGE << 10,
        }
    }
}

/// Bounded consumer cursor for Command or Transfer Rings.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RingCursor {
    pub(super) dequeue: u64,
    pub(super) cycle: bool,
}

impl RingCursor {
    /// Peek the next non-Link TRB if its cycle bit matches `self.cycle`, returning
    /// `(trb_gpa, trb)` without advancing past it (Link TRBs are followed automatically).
    pub(super) fn peek(&mut self, mem: &GuestMemory) -> Option<(u64, Trb)> {
        if self.dequeue == 0 {
            return None;
        }
        for _ in 0..MAX_LINK_HOPS {
            let gpa = self.dequeue & !0xf;
            let trb = Trb::read(mem, gpa)?;
            if trb.cycle() != self.cycle {
                return None;
            }
            if trb.trb_type() == TRB_LINK {
                let target = trb.param & !0xf;
                if target == 0 {
                    return None;
                }
                if trb.toggle_cycle() {
                    self.cycle = !self.cycle;
                }
                self.dequeue = target;
                continue;
            }
            return Some((gpa, trb));
        }
        None
    }

    /// Advance past the TRB just peeked.
    #[inline]
    pub(super) fn advance(&mut self) {
        self.dequeue = (self.dequeue & !0xf).wrapping_add(16);
    }

    /// Consume the next non-Link TRB if ready.
    pub(super) fn next(&mut self, mem: &GuestMemory) -> Option<(u64, Trb)> {
        let item = self.peek(mem)?;
        self.advance();
        Some(item)
    }
}

/// Tracks 32-bit split writes to the 64-bit `ERDP` register so both Linux
/// (`ERDP_LO` then `ERDP_HI`) and `ERDP_HI`-then-`ERDP_LO` guests evaluate `EHB`
/// against the completed 64-bit dequeue pointer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ErdpSplit {
    #[default]
    Idle,
    HiFirst,
    LoFirstDone,
    LoFirstWaitHiForEhb,
}

/// xHCI Interrupter 0 Event Ring producer.
#[derive(Clone, Debug, Default)]
pub(super) struct EventRing {
    pub(super) iman: u32,
    pub(super) imod: u32,
    pub(super) erstsz: u32,
    pub(super) erstba: u64,
    pub(super) erdp: u64,
    pub(super) erdp_split: ErdpSplit,
    pub(super) has_high_segments: bool,
    seg_idx: u32,
    seg_trb_idx: u32,
    enqueue: u64,
    cycle: bool,
    configured: bool,
}

impl EventRing {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Return `true` when the event ring still holds events that the guest has not
    /// yet acknowledged via `ERDP`.
    #[inline]
    pub(super) fn has_pending_events(&self) -> bool {
        self.configured && self.erdp != self.enqueue
    }

    pub(super) fn set_erstba(&mut self, mem: &GuestMemory, addr: u64) {
        self.erstba = addr & !0x3f;
        self.seg_idx = 0;
        self.seg_trb_idx = 0;
        self.cycle = true;
        self.configured = false;
        self.erdp_split = ErdpSplit::Idle;
        self.has_high_segments = false;
        if self.erstba != 0
            && self.erstsz > 0
            && let Some((base, size)) = read_erst_entry(mem, self.erstba, 0)
            && size > 0
        {
            self.enqueue = base;
            self.erdp = base;
            self.configured = true;
            for idx in 0..self.erstsz.min(1024) {
                if let Some((seg_base, seg_size)) = read_erst_entry(mem, self.erstba, idx)
                    && seg_size > 0
                {
                    let seg_end = seg_base.saturating_add(u64::from(seg_size).saturating_mul(16) - 1);
                    if (seg_base >> 32) != 0 || (seg_end >> 32) != 0 {
                        self.has_high_segments = true;
                        break;
                    }
                }
            }
        }
    }

    /// Enqueue one Event TRB into guest RAM. Returns `true` when an interrupt should be raised.
    pub(super) fn push(&mut self, mem: &GuestMemory, mut trb: Trb) -> bool {
        if !self.configured || self.erstba == 0 || self.erstsz == 0 {
            return false;
        }
        let Some((seg_base, seg_size)) = read_erst_entry(mem, self.erstba, self.seg_idx) else {
            return false;
        };
        if seg_size == 0 {
            return false;
        }
        let gpa = self.enqueue;
        trb.control = (trb.control & !1) | u32::from(self.cycle);
        if !trb.write(mem, gpa) {
            return false;
        }
        let _ = seg_base;
        self.seg_trb_idx += 1;
        if self.seg_trb_idx >= seg_size {
            self.seg_trb_idx = 0;
            self.seg_idx += 1;
            if self.seg_idx >= self.erstsz {
                self.seg_idx = 0;
                self.cycle = !self.cycle;
            }
            if let Some((next_base, _)) = read_erst_entry(mem, self.erstba, self.seg_idx) {
                self.enqueue = next_base;
            }
        } else {
            self.enqueue = self.enqueue.wrapping_add(16);
        }
        if (self.enqueue >> 32) != 0 {
            self.has_high_segments = true;
        }
        self.iman |= IMAN_IP;
        (self.iman & IMAN_IE) != 0
    }
}

fn read_erst_entry(mem: &GuestMemory, erstba: u64, idx: u32) -> Option<(u64, u32)> {
    let entry_gpa = erstba.checked_add(u64::from(idx).checked_mul(16)?)?;
    let mut raw = [0u8; 16];
    mem.read_bytes(entry_gpa, &mut raw)?;
    let base = u64::from_le_bytes(raw[0..8].try_into().ok()?) & !0x3f;
    let size = u32::from_le_bytes(raw[8..12].try_into().ok()?) & 0xffff;
    Some((base, size))
}
