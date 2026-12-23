// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! xHCI Command Ring execution and Control/Bulk/Interrupt Transfer TD engine.

use super::XhciState;
use super::device::{ControlResult, SetupPacket, TransferResult};
use super::regs::*;
use super::trb::{RingCursor, Trb};
use crate::mem::GuestMemory;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use kosm_bus_host::usb::proto::{MAX_USB_CONTROL_PAYLOAD_BYTES, MAX_USB_TRANSFER_PAYLOAD_BYTES};

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn td_payload_limit(dci: usize) -> usize {
    if dci == 1 { MAX_USB_CONTROL_PAYLOAD_BYTES } else { MAX_USB_TRANSFER_PAYLOAD_BYTES }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn td_payload_limit(_dci: usize) -> usize {
    4 * 1024 * 1024
}

/// Process one Command Ring TRB. Returns `true` if an interrupt should be raised.
pub(super) fn process_command(st: &mut XhciState, mem: &GuestMemory, cmd_gpa: u64, trb: Trb) -> bool {
    let (cc, slot_out) = match trb.trb_type() {
        TRB_ENABLE_SLOT => cmd_enable_slot(st),
        TRB_DISABLE_SLOT => cmd_disable_slot(st, trb.slot_id()),
        TRB_ADDRESS_DEVICE => cmd_address_device(st, mem, trb),
        TRB_CONFIGURE_ENDPOINT => cmd_configure_endpoint(st, mem, trb),
        TRB_EVALUATE_CONTEXT => cmd_evaluate_context(st, mem, trb),
        TRB_RESET_ENDPOINT | TRB_STOP_ENDPOINT => cmd_stop_endpoint(st, mem, trb),
        TRB_SET_TR_DEQUEUE => cmd_set_tr_dequeue(st, mem, trb),
        TRB_RESET_DEVICE => cmd_reset_device(st, mem, trb.slot_id()),
        TRB_NOOP_CMD => (CC_SUCCESS, trb.slot_id()),
        _ => (CC_TRB_ERROR, trb.slot_id()),
    };
    st.enqueue_event(mem, Trb::cmd_completion(cmd_gpa, cc, slot_out))
}

fn cmd_enable_slot(st: &mut XhciState) -> (u32, u8) {
    let max_slots = (st.config as usize).min(MAX_SLOTS);
    for (idx, slot) in st.slots.iter_mut().enumerate().take(max_slots) {
        if !slot.enabled {
            *slot = super::SlotState { enabled: true, ..Default::default() };
            return (CC_SUCCESS, (idx + 1) as u8);
        }
    }
    (CC_NO_SLOTS_AVAILABLE, 0)
}

fn cmd_disable_slot(st: &mut XhciState, slot_id: u8) -> (u32, u8) {
    let Some(idx) = slot_idx(slot_id) else { return (CC_SLOT_NOT_ENABLED, slot_id) };
    if !st.slots[idx].enabled {
        return (CC_SLOT_NOT_ENABLED, slot_id);
    }
    st.cancel_slot(idx);
    st.slots[idx] = super::SlotState::default();
    (CC_SUCCESS, slot_id)
}

fn read_u32(mem: &GuestMemory, gpa: u64) -> Option<u32> {
    let mut b = [0u8; 4];
    mem.read_bytes(gpa, &mut b)?;
    Some(u32::from_le_bytes(b))
}

fn read_u64(mem: &GuestMemory, gpa: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    mem.read_bytes(gpa, &mut b)?;
    Some(u64::from_le_bytes(b))
}

fn write_u32(mem: &GuestMemory, gpa: u64, val: u32) -> bool {
    mem.write_bytes(gpa, &val.to_le_bytes()).is_some()
}

fn write_u64(mem: &GuestMemory, gpa: u64, val: u64) -> bool {
    mem.write_bytes(gpa, &val.to_le_bytes()).is_some()
}

fn write_ep_state(mem: &GuestMemory, dev_ctx_gpa: u64, dci: usize, state: u32) {
    if dev_ctx_gpa == 0 {
        return;
    }
    let off = dev_ctx_gpa + (dci as u64) * 0x20;
    if let Some(dw0) = read_u32(mem, off) {
        write_u32(mem, off, (dw0 & !0x7) | (state & 0x7));
    }
}

fn copy_ctx(mem: &GuestMemory, src: u64, dst: u64) -> bool {
    let mut buf = [0u8; 32];
    mem.read_bytes(src, &mut buf).is_some() && mem.write_bytes(dst, &buf).is_some()
}

fn cmd_address_device(st: &mut XhciState, mem: &GuestMemory, trb: Trb) -> (u32, u8) {
    let slot_id = trb.slot_id();
    let Some(idx) = slot_idx(slot_id) else { return (CC_SLOT_NOT_ENABLED, slot_id) };
    if !st.slots[idx].enabled {
        return (CC_SLOT_NOT_ENABLED, slot_id);
    }
    let bsr = (trb.control & (1 << 9)) != 0;
    let input_ctx = trb.param & !0xf;
    let Some(dev_ctx_ptr) =
        st.dcbaap.checked_add(u64::from(slot_id) * 8).and_then(|addr| read_u64(mem, addr))
    else {
        return (CC_PARAMETER_ERROR, slot_id);
    };
    // Validate before doing guest-controlled offset arithmetic, including future
    // endpoint-state writes on asynchronous completion or a DMA fault.
    if input_ctx == 0
        || dev_ctx_ptr == 0
        || mem.checked_offset(input_ctx, 0x60).is_none()
        || mem.checked_offset(dev_ctx_ptr, 32 * 0x20).is_none()
    {
        return (CC_PARAMETER_ERROR, slot_id);
    }
    // Input Context (CSZ=0 -> 32B): 0x00=Input Control, 0x20=Slot, 0x40=EP0.
    let Some(slot_dw1) = read_u32(mem, input_ctx + 0x24) else {
        return (CC_PARAMETER_ERROR, slot_id);
    };
    let port_id = ((slot_dw1 >> 16) & 0xff) as u8;
    if port_id == 0
        || usize::from(port_id) > st.port_count()
        || st.ports[usize::from(port_id) - 1].connected_speed.is_none()
    {
        return (CC_PARAMETER_ERROR, slot_id);
    }
    let Some(ep0_dw1) = read_u32(mem, input_ctx + 0x44) else {
        return (CC_PARAMETER_ERROR, slot_id);
    };
    let Some(ep0_deq_raw) = read_u64(mem, input_ctx + 0x48) else {
        return (CC_PARAMETER_ERROR, slot_id);
    };

    // Copy Slot and EP0 contexts into Output Device Context (0x00=Slot, 0x20=EP0).
    if !copy_ctx(mem, input_ctx + 0x20, dev_ctx_ptr) || !copy_ctx(mem, input_ctx + 0x40, dev_ctx_ptr + 0x20) {
        return (CC_PARAMETER_ERROR, slot_id);
    }
    let new_state = if bsr { SLOT_STATE_DEFAULT } else { SLOT_STATE_ADDRESSED };
    let dev_addr = if bsr { 0 } else { u32::from(slot_id) };
    let slot_dw3 = (new_state << 27) | dev_addr;
    write_u32(mem, dev_ctx_ptr + 0x0c, slot_dw3);
    write_ep_state(mem, dev_ctx_ptr, 1, EP_STATE_RUNNING);

    st.cancel_slot(idx);
    let slot = &mut st.slots[idx];
    slot.eps.fill_with(super::EndpointState::default);
    slot.port_id = port_id;
    slot.dev_ctx_gpa = dev_ctx_ptr;
    slot.slot_state = new_state;
    slot.eps[1].state = EP_STATE_RUNNING;
    slot.eps[1].cursor.dequeue = ep0_deq_raw & !0xf;
    slot.eps[1].cursor.cycle = (ep0_deq_raw & 1) != 0;
    slot.eps[1].max_packet = ((ep0_dw1 >> 16) & 0xffff) as u16;
    slot.eps[1].ep_type = ((ep0_dw1 >> 3) & 0x7) as u8;
    (CC_SUCCESS, slot_id)
}

fn cmd_configure_endpoint(st: &mut XhciState, mem: &GuestMemory, trb: Trb) -> (u32, u8) {
    let slot_id = trb.slot_id();
    let Some(idx) = slot_idx(slot_id) else { return (CC_SLOT_NOT_ENABLED, slot_id) };
    if !st.slots[idx].enabled {
        return (CC_SLOT_NOT_ENABLED, slot_id);
    }
    let dc = (trb.control & (1 << 9)) != 0;
    let dev_ctx = st.slots[idx].dev_ctx_gpa;
    if dev_ctx == 0 {
        return (CC_CONTEXT_STATE_ERROR, slot_id);
    }
    if dc {
        st.cancel_endpoints(idx, !3);
        for (dci, ep) in st.slots[idx].eps.iter_mut().enumerate().skip(2) {
            *ep = super::EndpointState::default();
            write_u32(mem, dev_ctx + (dci as u64) * 0x20, EP_STATE_DISABLED);
        }
        st.slots[idx].slot_state = SLOT_STATE_ADDRESSED;
        let dw3 = (SLOT_STATE_ADDRESSED << 27) | u32::from(slot_id);
        write_u32(mem, dev_ctx + 0x0c, dw3);
        return (CC_SUCCESS, slot_id);
    }

    let input_ctx = trb.param & !0xf;
    let (Some(drop_flags), Some(add_flags)) = (read_u32(mem, input_ctx), read_u32(mem, input_ctx + 4)) else {
        return (CC_PARAMETER_ERROR, slot_id);
    };
    let contexts = (u32::BITS - add_flags.leading_zeros()) as usize;
    if mem.checked_offset(input_ctx, (contexts + 1) * 0x20).is_none() {
        return (CC_PARAMETER_ERROR, slot_id);
    }
    st.cancel_endpoints(idx, (drop_flags | add_flags) & !3);
    for (dci, ep) in st.slots[idx].eps.iter_mut().enumerate().skip(2) {
        if (drop_flags & (1u32 << dci)) != 0 {
            *ep = super::EndpointState::default();
            write_u32(mem, dev_ctx + (dci as u64) * 0x20, EP_STATE_DISABLED);
        }
        if (add_flags & (1u32 << dci)) != 0 {
            let in_off = input_ctx + ((dci as u64) + 1) * 0x20;
            let out_off = dev_ctx + (dci as u64) * 0x20;
            let (Some(dw1), Some(deq_raw)) = (read_u32(mem, in_off + 4), read_u64(mem, in_off + 8)) else {
                return (CC_PARAMETER_ERROR, slot_id);
            };
            if !copy_ctx(mem, in_off, out_off) {
                return (CC_PARAMETER_ERROR, slot_id);
            }
            write_ep_state(mem, dev_ctx, dci, EP_STATE_RUNNING);
            ep.state = EP_STATE_RUNNING;
            ep.cursor.dequeue = deq_raw & !0xf;
            ep.cursor.cycle = (deq_raw & 1) != 0;
            ep.max_packet = ((dw1 >> 16) & 0xffff) as u16;
            ep.ep_type = ((dw1 >> 3) & 0x7) as u8;
        }
    }
    if (add_flags & 1) != 0
        && let Some(slot_dw0) = read_u32(mem, input_ctx + 0x20)
    {
        write_u32(mem, dev_ctx, slot_dw0);
    }
    let any_data_ep = st.slots[idx].eps.iter().skip(2).any(|e| e.state != EP_STATE_DISABLED);
    let new_slot_state = if any_data_ep { SLOT_STATE_CONFIGURED } else { SLOT_STATE_ADDRESSED };
    st.slots[idx].slot_state = new_slot_state;
    let dw3 = (new_slot_state << 27) | u32::from(slot_id);
    write_u32(mem, dev_ctx + 0x0c, dw3);
    (CC_SUCCESS, slot_id)
}

fn cmd_evaluate_context(st: &mut XhciState, mem: &GuestMemory, trb: Trb) -> (u32, u8) {
    let slot_id = trb.slot_id();
    let Some(idx) = slot_idx(slot_id) else { return (CC_SLOT_NOT_ENABLED, slot_id) };
    if !st.slots[idx].enabled {
        return (CC_SLOT_NOT_ENABLED, slot_id);
    }
    let input_ctx = trb.param & !0xf;
    let dev_ctx = st.slots[idx].dev_ctx_gpa;
    let Some(add_flags) = read_u32(mem, input_ctx + 4) else {
        return (CC_PARAMETER_ERROR, slot_id);
    };
    if (add_flags & (1 << 1)) != 0 {
        let Some(dw1) = input_ctx.checked_add(0x44).and_then(|addr| read_u32(mem, addr)) else {
            return (CC_PARAMETER_ERROR, slot_id);
        };
        let max_pkt = ((dw1 >> 16) & 0xffff) as u16;
        st.slots[idx].eps[1].max_packet = max_pkt;
        if dev_ctx != 0
            && let Some(cur) = read_u32(mem, dev_ctx + 0x24)
        {
            write_u32(mem, dev_ctx + 0x24, (cur & 0xffff) | (u32::from(max_pkt) << 16));
        }
    }
    (CC_SUCCESS, slot_id)
}

fn cmd_stop_endpoint(st: &mut XhciState, mem: &GuestMemory, trb: Trb) -> (u32, u8) {
    let slot_id = trb.slot_id();
    let dci = ((trb.control >> 16) & 0x1f) as usize;
    let Some(idx) = slot_idx(slot_id) else { return (CC_SLOT_NOT_ENABLED, slot_id) };
    if !st.slots[idx].enabled || !(1..=31).contains(&dci) {
        return (CC_CONTEXT_STATE_ERROR, slot_id);
    }
    st.cancel_endpoints_retiring_out(mem, idx, 1 << dci);
    st.slots[idx].eps[dci].state = EP_STATE_STOPPED;
    let dev_ctx = st.slots[idx].dev_ctx_gpa;
    write_ep_state(mem, dev_ctx, dci, EP_STATE_STOPPED);
    // Where the endpoint stands. Linux moves it past a transfer it takes back only if this is in that transfer,
    // and otherwise trusts that the controller has not begun with it.
    let mut next = st.slots[idx].eps[dci].cursor;
    let _ = next.peek(mem);
    if dev_ctx != 0 && next.dequeue != 0 {
        write_u64(mem, dev_ctx + (dci as u64) * 0x20 + 0x08, next.dequeue | u64::from(next.cycle));
    }
    (CC_SUCCESS, slot_id)
}

fn cmd_set_tr_dequeue(st: &mut XhciState, mem: &GuestMemory, trb: Trb) -> (u32, u8) {
    let slot_id = trb.slot_id();
    let dci = ((trb.control >> 16) & 0x1f) as usize;
    let Some(idx) = slot_idx(slot_id) else { return (CC_SLOT_NOT_ENABLED, slot_id) };
    if !st.slots[idx].enabled || !(1..=31).contains(&dci) {
        return (CC_CONTEXT_STATE_ERROR, slot_id);
    }
    st.cancel_endpoints(idx, 1 << dci);
    let dev_ctx = st.slots[idx].dev_ctx_gpa;
    let ep = &mut st.slots[idx].eps[dci];
    ep.cursor.dequeue = trb.param & !0xf;
    ep.cursor.cycle = (trb.param & 1) != 0;
    let deq_raw = ep.cursor.dequeue | u64::from(ep.cursor.cycle);
    if dev_ctx != 0 {
        write_u64(mem, dev_ctx + (dci as u64) * 0x20 + 0x08, deq_raw);
    }
    if ep.state == EP_STATE_HALTED || ep.state == EP_STATE_STOPPED {
        ep.state = EP_STATE_RUNNING;
        write_ep_state(mem, dev_ctx, dci, EP_STATE_RUNNING);
    }
    (CC_SUCCESS, slot_id)
}

fn cmd_reset_device(st: &mut XhciState, mem: &GuestMemory, slot_id: u8) -> (u32, u8) {
    let Some(idx) = slot_idx(slot_id) else { return (CC_SLOT_NOT_ENABLED, slot_id) };
    if !st.slots[idx].enabled {
        return (CC_SLOT_NOT_ENABLED, slot_id);
    }
    let port_id = st.slots[idx].port_id;
    st.reset_device(port_id);
    let dev_ctx = st.slots[idx].dev_ctx_gpa;
    for (dci, ep) in st.slots[idx].eps.iter_mut().enumerate().skip(2) {
        *ep = super::EndpointState::default();
        if dev_ctx != 0 {
            write_u32(mem, dev_ctx + (dci as u64) * 0x20, EP_STATE_DISABLED);
        }
    }
    st.slots[idx].slot_state = SLOT_STATE_DEFAULT;
    if dev_ctx != 0 {
        if let Some(dw0) = read_u32(mem, dev_ctx) {
            write_u32(mem, dev_ctx, (dw0 & !(0x1f << 27)) | (1 << 27));
        }
        write_u32(mem, dev_ctx + 0x0c, SLOT_STATE_DEFAULT << 27);
    }
    (CC_SUCCESS, slot_id)
}

/// Complete parked Transfer TDs for any enabled slot bound to `port_id` and endpoint `dci`.
pub(super) fn wake_ep(st: &mut XhciState, mem: &GuestMemory, port_id: u8, dci: usize) -> bool {
    let mut irq = false;
    for slot_i in 0..MAX_SLOTS {
        if st.slots[slot_i].enabled
            && st.slots[slot_i].port_id == port_id
            && st.slots[slot_i].eps[dci].state == EP_STATE_RUNNING
        {
            irq |= complete_transfer_td(st, mem, slot_i, dci);
        }
    }
    irq
}

/// Drain ready TDs. A second doorbell can expedite a retry but cannot submit a TD twice.
pub(super) fn complete_transfer_td(st: &mut XhciState, mem: &GuestMemory, slot_i: usize, dci: usize) -> bool {
    // A slot whose device was unplugged has no port, until the guest has taken it down.
    if !st.slots[slot_i].enabled || st.slots[slot_i].port_id == 0 {
        return false;
    }
    let ep = &mut st.slots[slot_i].eps[dci];
    match ep.state {
        EP_STATE_STOPPED => {
            ep.state = EP_STATE_RUNNING;
            write_ep_state(mem, st.slots[slot_i].dev_ctx_gpa, dci, EP_STATE_RUNNING);
        }
        EP_STATE_RUNNING => {}
        _ => return false,
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if st.worker.already_pending(slot_i, dci) {
        return false;
    }
    drain(st, mem, slot_i, dci, MAX_RING_STEPS)
}

#[derive(PartialEq, Eq)]
struct ControlStages {
    setup: (u64, Trb),
    data_event: Option<Trb>,
    status: (u64, Trb),
    status_event: Option<Trb>,
}

/// Immutable guest TD snapshot while an RPC is outstanding. The endpoint cursor
/// remains at the first TRB until the TD completes (including all NAK retries).
///
/// Two are equal that are the same transfer at the same place in the ring.
#[derive(PartialEq, Eq)]
pub(super) struct Transfer {
    pub(super) slot_i: usize,
    pub(super) dci: usize,
    cursor: RingCursor,
    steps: usize,
    control: Option<ControlStages>,
    trbs: Vec<(u64, Trb)>,
    is_in: bool,
    pub(super) total_bytes: usize,
    pub(super) data_out: Vec<u8>,
}

enum ScanError {
    NotReady,
    Invalid(u64),
}

impl Transfer {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn buffered_bytes(&self) -> usize {
        self.data_out.capacity() + self.trbs.capacity() * size_of::<(u64, Trb)>()
    }

    pub(super) fn setup(&self) -> Option<[u8; 8]> {
        self.control.as_ref().map(|stages| stages.setup.1.inline_data())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn post_cursor(&self) -> RingCursor {
        self.cursor
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn is_non_replayable(&self) -> bool {
        match self.setup() {
            Some(setup) => (setup[0] & 0x80) == 0,
            None => !self.is_in,
        }
    }

    /// The most the device may answer to it.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn answer_bytes(&self) -> usize {
        match self.setup() {
            _ if self.is_non_replayable() => 0,
            Some(setup) => usize::from(u16::from_le_bytes([setup[6], setup[7]])),
            None => self.total_bytes,
        }
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(super) fn read_of(slot_i: usize, dci: usize, total_bytes: usize) -> Self {
        Self {
            slot_i,
            dci,
            cursor: RingCursor::default(),
            steps: 1,
            control: None,
            trbs: Vec::new(),
            is_in: true,
            total_bytes,
            data_out: Vec::new(),
        }
    }

    fn next(&mut self, mem: &GuestMemory) -> Result<(u64, Trb), ScanError> {
        if self.steps == MAX_RING_STEPS {
            return Err(ScanError::Invalid(self.cursor.dequeue));
        }
        self.steps += 1;
        self.cursor.next(mem).ok_or_else(|| {
            if self.cursor.dequeue != 0 && mem.checked_offset(self.cursor.dequeue, 16).is_none() {
                ScanError::Invalid(self.cursor.dequeue)
            } else {
                ScanError::NotReady
            }
        })
    }

    fn add_data(&mut self, gpa: u64, trb: Trb) -> Result<(), ScanError> {
        let len = trb.transfer_len();
        if len > td_payload_limit(self.dci) - self.total_bytes {
            return Err(ScanError::Invalid(gpa));
        }
        self.total_bytes += len;
        self.trbs.push((gpa, trb));
        Ok(())
    }

    fn drain_control_ep(&mut self, mem: &GuestMemory, setup: (u64, Trb)) -> Result<(), ScanError> {
        if setup.1.trb_type() != TRB_SETUP_STAGE {
            return Err(ScanError::Invalid(setup.0));
        }
        let mut data_event = None;
        loop {
            let (gpa, trb) = self.next(mem)?;
            match trb.trb_type() {
                TRB_DATA_STAGE | TRB_NORMAL => {
                    if trb.trb_type() == TRB_DATA_STAGE {
                        self.is_in = trb.dir_in();
                    }
                    self.add_data(gpa, trb)?;
                }
                TRB_EVENT_DATA => data_event = Some(trb),
                TRB_STATUS_STAGE => {
                    let status_event = if trb.chain() {
                        let (addr, event) = self.next(mem)?;
                        if event.trb_type() != TRB_EVENT_DATA {
                            return Err(ScanError::Invalid(addr));
                        }
                        Some(event)
                    } else {
                        None
                    };
                    self.control =
                        Some(ControlStages { setup, data_event, status: (gpa, trb), status_event });
                    return Ok(());
                }
                _ => return Err(ScanError::Invalid(gpa)),
            }
        }
    }

    fn drain_data_ep(&mut self, mem: &GuestMemory, first: (u64, Trb)) -> Result<(), ScanError> {
        let (mut gpa, mut trb) = first;
        loop {
            match trb.trb_type() {
                TRB_NORMAL => self.add_data(gpa, trb)?,
                TRB_EVENT_DATA => self.trbs.push((gpa, trb)),
                _ => return Err(ScanError::Invalid(gpa)),
            }
            if !trb.chain() {
                return Ok(());
            }
            (gpa, trb) = self.next(mem)?;
        }
    }

    // Validate IN destinations before consuming device data. Copy OUT payloads only
    // after the entire chain has passed the byte limit, with no partial submissions.
    fn prepare_dma(&mut self, mem: &GuestMemory) -> Result<(), ScanError> {
        if !self.is_in {
            self.data_out = vec![0; self.total_bytes];
        }
        let mut pos = 0;
        for &(gpa, trb) in &self.trbs {
            let len = trb.transfer_len();
            if trb.trb_type() == TRB_EVENT_DATA || len == 0 {
                continue;
            }
            if self.is_in {
                if trb.idt() || mem.checked_offset(trb.param, len).is_none() {
                    return Err(ScanError::Invalid(gpa));
                }
            } else if trb.idt() {
                let bytes = trb.inline_data();
                let src = bytes.get(..len).ok_or(ScanError::Invalid(gpa))?;
                self.data_out[pos..pos + len].copy_from_slice(src);
            } else {
                mem.read_bytes(trb.param, &mut self.data_out[pos..pos + len])
                    .ok_or(ScanError::Invalid(gpa))?;
            }
            pos += len;
        }
        Ok(())
    }

    fn event(&self, param: u64, cc: u32, len: u32, ed: bool) -> Trb {
        Trb::transfer_event(param, cc, len, (self.slot_i + 1) as u8, self.dci as u8, ed)
    }

    fn halt(&self, st: &mut XhciState, mem: &GuestMemory, event: Trb) -> bool {
        let slot = &mut st.slots[self.slot_i];
        slot.eps[self.dci].cursor = self.cursor;
        slot.eps[self.dci].state = EP_STATE_HALTED;
        write_ep_state(mem, slot.dev_ctx_gpa, self.dci, EP_STATE_HALTED);
        st.enqueue_event(mem, event)
    }

    fn dma_error(&self, st: &mut XhciState, mem: &GuestMemory, gpa: u64) -> bool {
        self.halt(st, mem, self.event(gpa, CC_TRB_ERROR, self.total_bytes as u32, false))
    }

    pub(super) fn finish(&self, st: &mut XhciState, mem: &GuestMemory, result: TransferResult) -> bool {
        let mut irq = false;
        let bytes = match result {
            TransferResult::Nak => return false,
            TransferResult::Stall if self.control.is_none() => {
                let &(gpa, last) = self.trbs.last().expect("a scanned data TD has at least one TRB");
                let event = if last.trb_type() == TRB_EVENT_DATA {
                    self.event(last.param, CC_STALL_ERROR, 0, true)
                } else {
                    self.event(gpa, CC_STALL_ERROR, self.total_bytes as u32, false)
                };
                return self.halt(st, mem, event);
            }
            TransferResult::Stall => None,
            TransferResult::Complete(bytes) => Some(bytes),
        };
        st.slots[self.slot_i].eps[self.dci].cursor = self.cursor;
        if let Some(stages) = &self.control
            && stages.setup.1.ioc()
        {
            irq |= st.enqueue_event(mem, self.event(stages.setup.0, CC_SUCCESS, 0, false));
        }

        let mut pos = 0;
        if let Some(data) = &bytes {
            for &(gpa, trb) in &self.trbs {
                if trb.trb_type() == TRB_EVENT_DATA {
                    irq |= self.data_event(st, mem, trb, pos);
                    continue;
                }
                let len = trb.transfer_len();
                let n = if self.is_in { data.len().saturating_sub(pos).min(len) } else { len };
                if self.is_in && n > 0 && mem.write_bytes(trb.param, &data[pos..pos + n]).is_none() {
                    return irq | self.dma_error(st, mem, gpa);
                }
                pos += n;
                let rem = (len - n) as u32;
                if trb.ioc() || (trb.isp() && rem > 0) {
                    let cc = if rem > 0 { CC_SHORT_PACKET } else { CC_SUCCESS };
                    irq |= st.enqueue_event(mem, self.event(gpa, cc, rem, false));
                }
            }
        }
        if let Some(stages) = &self.control {
            let cc = if bytes.is_some() { CC_SUCCESS } else { CC_STALL_ERROR };
            if let Some(event) = stages.data_event {
                if bytes.is_none() {
                    return irq | st.enqueue_event(mem, self.event(event.param, cc, 0, true));
                }
                irq |= self.data_event(st, mem, event, pos);
            }
            if stages.status.1.ioc() || (bytes.is_none() && stages.status_event.is_none()) {
                irq |= st.enqueue_event(mem, self.event(stages.status.0, cc, 0, false));
            }
            if let Some(event) = stages.status_event
                && (event.ioc() || bytes.is_none())
            {
                irq |= st.enqueue_event(mem, self.event(event.param, cc, 0, true));
            }
        }
        irq
    }

    fn data_event(&self, st: &mut XhciState, mem: &GuestMemory, event: Trb, pos: usize) -> bool {
        let short = self.is_in && pos < self.total_bytes;
        let cc = if short { CC_SHORT_PACKET } else { CC_SUCCESS };
        (event.ioc() || short) && st.enqueue_event(mem, self.event(event.param, cc, pos as u32, true))
    }
}

pub(super) fn drain(st: &mut XhciState, mem: &GuestMemory, slot_i: usize, dci: usize, budget: usize) -> bool {
    let port_id = st.slots[slot_i].port_id;
    let ep_addr = dci_to_ep_addr(dci);
    let mut irq = false;
    let mut remaining = budget;
    while remaining > 0 {
        let mut td = Transfer {
            slot_i,
            dci,
            cursor: st.slots[slot_i].eps[dci].cursor,
            steps: 0,
            control: None,
            trbs: Vec::new(),
            is_in: ep_addr & 0x80 != 0,
            total_bytes: 0,
            data_out: Vec::new(),
        };
        let (gpa, first) = match td.next(mem) {
            Ok(first) => first,
            Err(ScanError::NotReady) => break,
            Err(ScanError::Invalid(addr)) => return irq | td.dma_error(st, mem, addr),
        };
        if first.trb_type() == TRB_NOOP {
            remaining -= 1;
            // A transfer that was stopped here is given up: the guest has put this in its place.
            st.cancel_endpoints(slot_i, 1 << dci);
            st.slots[slot_i].eps[dci].cursor = td.cursor;
            if first.ioc() {
                irq |= st.enqueue_event(mem, td.event(gpa, CC_SUCCESS, 0, false));
            }
            continue;
        }
        let scan = if dci == 1 {
            td.drain_control_ep(mem, (gpa, first))
        } else {
            td.drain_data_ep(mem, (gpa, first))
        };
        match scan.and_then(|()| td.prepare_dma(mem)) {
            Ok(()) => {}
            Err(ScanError::NotReady) => break,
            Err(ScanError::Invalid(addr)) => return irq | td.dma_error(st, mem, addr),
        }
        // Charge chained TRBs against the same doorbell budget, including across
        // worker continuations. Always finish the current TD before yielding.
        remaining = remaining.saturating_sub(td.steps);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if st.passthrough_device(port_id).is_some() {
            if let Some(td) = st.worker.queue(td, remaining) {
                irq |= td.dma_error(st, mem, gpa);
            }
            // Only the completion of this TD may advance the cursor and resume draining.
            return irq;
        }
        let result = if let Some(dev) = st.device_mut(port_id) {
            if let Some(setup) = td.setup() {
                match dev.handle_control(SetupPacket::from_bytes(setup), &td.data_out) {
                    ControlResult::DataIn(bytes) => TransferResult::Complete(bytes),
                    ControlResult::Ack => TransferResult::Complete(Vec::new()),
                    ControlResult::Stall => TransferResult::Stall,
                }
            } else {
                dev.handle_transfer(ep_addr, &td.data_out, td.total_bytes)
            }
        } else {
            TransferResult::Stall
        };
        if result == TransferResult::Nak {
            break; // An emulated device wakes the endpoint when input arrives.
        }
        irq |= td.finish(st, mem, result);
        if st.slots[slot_i].eps[dci].state != EP_STATE_RUNNING {
            break;
        }
    }
    // A long run of No-Ops or a TD ending at the budget can leave ready work.
    // Peek on a copy so a deferred turn still starts at the saved cursor.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if remaining == 0 && st.passthrough_device(port_id).is_some() {
        let mut next = st.slots[slot_i].eps[dci].cursor;
        if next.peek(mem).is_some() {
            st.worker.resume_drain(slot_i, dci);
        }
    }
    irq
}

#[inline]
fn slot_idx(slot_id: u8) -> Option<usize> {
    if slot_id == 0 || usize::from(slot_id) > MAX_SLOTS { None } else { Some(usize::from(slot_id) - 1) }
}
