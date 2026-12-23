// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::error::VmmError;
use crate::gic::IrqEvent;
use crate::traits::{IrqSink, MsiMessage};
use kosm_bus_host::{
    UsbControlReply, UsbDeviceSpeed, UsbHelperClient, UsbHelperConfig, UsbHelperServer, UsbHostBackend,
    UsbTransferReply,
};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

#[derive(Debug, PartialEq)]
enum Call {
    Reset(u32),
    Transfer(u32, u8),
    Close(u32),
}

struct MockUsb {
    next: AtomicU32,
    calls: mpsc::Sender<Call>,
    out_payloads: mpsc::Sender<Vec<u8>>,
    replies: Mutex<mpsc::Receiver<Result<UsbTransferReply, String>>>,
}

impl UsbHostBackend for MockUsb {
    fn open(&self, _id: &str, vid: u16, pid: u16) -> Result<(u32, UsbDeviceSpeed), String> {
        assert_eq!((vid, pid), (0x0781, 0x5581));
        Ok((self.next.fetch_add(1, Ordering::Relaxed), UsbDeviceSpeed::Super))
    }
    fn close(&self, handle: u32) {
        let _ = self.calls.send(Call::Close(handle));
    }
    fn reset(&self, handle: u32) -> Result<(), String> {
        self.calls.send(Call::Reset(handle)).unwrap();
        Ok(())
    }
    fn control(&self, handle: u32, setup: [u8; 8], _data_out: &[u8]) -> Result<UsbControlReply, String> {
        assert_eq!(handle, 42);
        if setup[1] == 0x06 {
            Ok(UsbControlReply::DataIn(vec![
                18, 0x01, 0x00, 0x03, 0, 0, 0, 9, 0x81, 0x07, 0x81, 0x55, 0, 1, 0, 0, 0, 1,
            ]))
        } else {
            Ok(UsbControlReply::Ack)
        }
    }
    fn transfer(
        &self,
        handle: u32,
        ep_addr: u8,
        data_out: &[u8],
        _max_in_len: usize,
    ) -> Result<UsbTransferReply, String> {
        let _ = self.out_payloads.send(data_out.to_vec());
        self.calls.send(Call::Transfer(handle, ep_addr)).unwrap();
        self.replies.lock().unwrap().recv_timeout(Duration::from_secs(2)).map_err(|e| e.to_string())?
    }
}

struct Usb {
    client: Arc<UsbHelperClient>,
    calls: mpsc::Receiver<Call>,
    out_payloads: mpsc::Receiver<Vec<u8>>,
    replies: mpsc::Sender<Result<UsbTransferReply, String>>,
    _server: UsbHelperServer,
    _dir: tempfile::TempDir,
}

// Pause one sink call before the level is visible to the guest. The caller
// can deterministically check the lock and start a competing MMIO operation.
struct GatedIrq {
    sink: Arc<FakeIrqSink>,
    armed: AtomicBool,
    entered: mpsc::Sender<bool>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl GatedIrq {
    fn pause(&self, asserted: bool) {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.entered.send(asserted).unwrap();
            self.release.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
        }
    }
}

impl IrqSink for GatedIrq {
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        self.pause(level);
        self.sink.set_irq_line(irq, level)
    }

    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        self.pause(true);
        self.sink.send_msi_message(msg)
    }
}

impl Usb {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("usb-sup.sock");
        let (calls, rx) = mpsc::channel();
        let (out_tx, out_rx) = mpsc::channel();
        let (tx, replies) = mpsc::channel();
        let backend = Arc::new(MockUsb {
            next: AtomicU32::new(42),
            calls,
            out_payloads: out_tx,
            replies: Mutex::new(replies),
        });
        let server =
            UsbHelperServer::start(UsbHelperConfig { socket_path: socket_path.clone(), backend }).unwrap();
        let client = Arc::new(UsbHelperClient::connect(&socket_path).unwrap());
        Self { client, calls: rx, out_payloads: out_rx, replies: tx, _server: server, _dir: dir }
    }

    fn expect(&self, call: Call) {
        assert_eq!(self.calls.recv_timeout(Duration::from_secs(2)).unwrap(), call);
    }

    fn reply(&self, reply: UsbTransferReply) {
        self.replies.send(Ok(reply)).unwrap();
    }

    fn attach(&self, h: &mut Harness, name: &str) -> u8 {
        h.drain_evts();
        let port = h.xhci.attach_passthrough(&self.client, name, 0x0781, 0x5581).unwrap();
        let psc = h.next_evt().expect("attach psc");
        assert_eq!(((psc.param >> 24) & 0xff) as u8, port);
        port
    }

    fn configured(&self) -> Harness {
        let (mut h, _) = Harness::new(None);
        self.configure(&mut h);
        h
    }

    fn configure(&self, h: &mut Harness) {
        let port = self.attach(h, "first");
        let slot = h.setup_slot(port);
        self.expect(Call::Reset(42));
        h.configure_eps(slot, (1 << 3) | (1 << 4), true, true);
        write_normal(h, EP1_IN_RING, DATA_BUF);
    }

    fn gated_irq(&self, initially_high: bool) -> (Harness, mpsc::Receiver<bool>, mpsc::Sender<()>) {
        let (mut h, _) = Harness::new(None);
        let (entered, rx) = mpsc::channel();
        let (tx, release) = mpsc::channel();
        let irq = Arc::new(GatedIrq {
            sink: h.irq.clone(),
            armed: AtomicBool::new(false),
            entered,
            release: Mutex::new(release),
        });
        Arc::get_mut(&mut h.xhci.core).unwrap().irq_sink = irq.clone();
        self.configure(&mut h);
        if !initially_high {
            h.xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
        }
        h.irq.take_events();
        irq.armed.store(true, Ordering::Release);
        h.xhci.bar_write(0, DBOFF + 4, 4, 3);
        self.expect(Call::Transfer(42, 0x81));
        (h, rx, tx)
    }
}

fn write_normal(h: &Harness, ring: u64, buf: u64) {
    Trb { param: buf, status: 4, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }.write(&h.mem, ring);
}

#[test]
fn reset_cannot_overtake_async_intx_or_msix_delivery() {
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};

    for (pci_reset, msix) in [(false, false), (true, false), (false, true), (true, true)] {
        let usb = Usb::new();
        let (h, entered, release) = usb.gated_irq(false);
        if msix {
            let table = u64::from(MSIX_TABLE_OFF);
            h.xhci.bar_write(0, table, 8, GICM_DOORBELL_IPA);
            h.xhci.bar_write(0, table + 8, 8, u64::from(MSI_INTID_BASE)); // Unmask vector 0.
            h.xhci.config_write(CAP_MSIX_OFF + 2, 2, 1 << 15);
        }
        usb.reply(UsbTransferReply::Data(vec![1; 4]));
        assert!(entered.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(matches!(h.xhci.core.state.try_lock(), Err(std::sync::TryLockError::WouldBlock)));
        std::thread::scope(|scope| {
            let (started, ready) = mpsc::channel();
            let xhci = &h.xhci;
            scope.spawn(move || {
                started.send(()).unwrap();
                if pci_reset {
                    xhci.reset();
                } else {
                    xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_HCRST));
                }
            });
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            release.send(()).unwrap();
        });
        usb.expect(Call::Reset(42));
        assert_eq!(h.xhci.bar_read(0, OP_USBSTS, 4), u64::from(USBSTS_HCH));
        assert_eq!(h.xhci.config_read(6, 2) & u64::from(PCI_STATUS_INTERRUPT), 0);
        if msix {
            assert_eq!(
                h.irq.take_events(),
                [IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]
            );
        } else {
            assert_eq!(h.irq.take_events(), [true, false].map(|level| IrqEvent::Spi { intid: 35, level }));
        }
    }
}

#[test]
fn acknowledgment_cannot_deassert_a_new_async_intx() {
    for (reg, bits) in [(RT_IR0_BASE + IR_IMAN, IMAN_IP | IMAN_IE), (OP_USBSTS, USBSTS_EINT)] {
        let usb = Usb::new();
        let (mut h, entered, release) = usb.gated_irq(true);
        std::thread::scope(|scope| {
            scope.spawn(|| h.xhci.bar_write(0, reg, 4, u64::from(bits)));
            assert!(!entered.recv_timeout(Duration::from_secs(2)).unwrap());
            assert!(matches!(h.xhci.core.state.try_lock(), Err(std::sync::TryLockError::WouldBlock)));
            usb.reply(UsbTransferReply::Data(vec![1; 4]));
            release.send(()).unwrap();
        });
        assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
        assert_ne!(h.xhci.bar_read(0, OP_USBSTS, 4) & u64::from(USBSTS_EINT), 0);
        assert_ne!(h.xhci.bar_read(0, RT_IR0_BASE + IR_IMAN, 4) & u64::from(IMAN_IP), 0);
        assert_ne!(h.xhci.config_read(6, 2) & u64::from(PCI_STATUS_INTERRUPT), 0);
        assert_eq!(h.irq.take_events(), [false, true].map(|level| IrqEvent::Spi { intid: 35, level }));
    }
}

#[test]
fn maximum_out_td_reaches_the_usb_helper() {
    let usb = Usb::new();
    let mut h = usb.configured();
    let end = write_max_payload(&h, EP2_OUT_RING, 4, false);
    usb.reply(UsbTransferReply::Data(Vec::new()));
    h.xhci.bar_write(0, DBOFF + 4, 4, 4);
    usb.expect(Call::Transfer(42, 0x02));
    let ev = h.wait_evt();
    assert_eq!((ev.param, ev.status >> 24), (end - 16, CC_SUCCESS));
}

#[test]
fn out_timeout_or_unexpected_nak_never_replays_guest_bytes() {
    for result in [Err("USB endpoint transfer timed out".into()), Ok(UsbTransferReply::Nak)] {
        let usb = Usb::new();
        let mut h = usb.configured();
        h.mem.write_bytes(DATA_BUF, b"once").unwrap();
        write_normal(&h, EP2_OUT_RING, DATA_BUF);
        h.xhci.bar_write(0, DBOFF + 4, 4, 4);
        usb.expect(Call::Transfer(42, 0x02));
        h.xhci.bar_write(0, DBOFF + 4, 4, 4);
        usb.replies.send(result).unwrap();
        let ev = h.wait_evt();
        assert_eq!((ev.param, ev.status >> 24), (EP2_OUT_RING, CC_STALL_ERROR));
        assert_eq!(h.xhci.core.state.lock().unwrap().slots[0].eps[4].state, EP_STATE_HALTED);
        h.xhci.detach_passthrough("first").unwrap();
        usb.expect(Call::Close(42)); // No second OUT call before close.
    }
}

#[test]
fn coalesced_doorbell_drains_ready_td_beyond_the_continuation_budget() {
    let usb = Usb::new();
    let mut h = usb.configured();
    // Keep DMA destinations outside the long run of transfer ring TRBs.
    let buf = RAM_BASE + 0x40000;
    write_normal(&h, EP1_IN_RING, buf);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.expect(Call::Transfer(42, 0x81)); // Hold the first RPC open while ringing again.
    let mut addr = EP1_IN_RING + 16;
    for _ in 0..MAX_RING_STEPS {
        assert!(Trb { control: (TRB_NOOP << 10) | 1, ..Default::default() }.write(&h.mem, addr));
        addr += 16;
    }
    write_normal(&h, addr, buf + 4);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.reply(UsbTransferReply::Data(vec![1; 4]));
    usb.expect(Call::Transfer(42, 0x81));
    usb.reply(UsbTransferReply::Data(vec![2; 4]));
    for gpa in [EP1_IN_RING, addr] {
        let ev = h.wait_evt();
        assert_eq!((ev.param, ev.status >> 24), (gpa, CC_SUCCESS));
    }
    assert_eq!(h.mem.read_u32_le(buf), Some(0x01010101));
    assert_eq!(h.mem.read_u32_le(buf + 4), Some(0x02020202));
}

#[test]
fn passthrough_usb_attaches_proxies_control_and_bulk_and_detaches() {
    let usb = Usb::new();
    let (mut h, _) = Harness::new(None);
    assert_eq!(Arc::strong_count(&h.xhci.core), 1, "no worker before attach");
    let port = usb.attach(&mut h, "first");
    assert_eq!(port, PORT_PASSTHROUGH_USB3_A as u8);
    assert_eq!(h.xhci.usb_list(), vec!["first"]);
    let slot_id = h.setup_slot(port);
    usb.expect(Call::Reset(42));
    let desc = h.send_ep0_in(slot_id, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00], 18);
    assert_eq!(&desc[8..12], &[0x81, 0x07, 0x81, 0x55]);

    h.configure_eps(slot_id, 1 << 3, true, false);
    write_normal(&h, EP1_IN_RING, DATA_BUF);
    usb.reply(UsbTransferReply::Data(b"USB3".to_vec()));
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.expect(Call::Transfer(42, 0x81));
    let ev = h.wait_evt();
    assert_eq!(ev.status >> 24, CC_SUCCESS);
    let mut got = [0u8; 4];
    h.mem.read_bytes(DATA_BUF, &mut got).unwrap();
    assert_eq!(&got, b"USB3");
    h.xhci.detach_passthrough("first").unwrap();
    assert!(h.xhci.usb_list().is_empty());
    let detach_psc = h.next_evt().expect("detach psc");
    assert_eq!(((detach_psc.param >> 24) & 0xff) as u8, port);
    usb.expect(Call::Close(42));
}

#[test]
fn nak_retries_and_drains_following_td_without_a_second_doorbell() {
    let usb = Usb::new();
    let mut h = usb.configured();
    write_normal(&h, EP1_IN_RING + 16, DATA_BUF2);
    h.irq.take_events();
    usb.reply(UsbTransferReply::Nak);
    usb.reply(UsbTransferReply::Data(vec![1; 4]));
    usb.reply(UsbTransferReply::Data(vec![2; 4]));
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    for _ in 0..3 {
        usb.expect(Call::Transfer(42, 0x81));
    }
    for gpa in [EP1_IN_RING, EP1_IN_RING + 16] {
        let ev = h.wait_evt();
        assert_eq!((ev.param, ev.status >> 24), (gpa, CC_SUCCESS));
    }
    assert_eq!(h.mem.read_u32_le(DATA_BUF), Some(0x01010101));
    assert_eq!(h.mem.read_u32_le(DATA_BUF2), Some(0x02020202));
    assert!(!h.irq.take_events().is_empty());
    assert!(h.next_evt().is_none());
}

#[test]
fn blocked_in_retry_allows_bar_read_list_and_detach_and_discards_late_dma() {
    let usb = Usb::new();
    let mut h = usb.configured();
    usb.reply(UsbTransferReply::Nak);
    std::thread::scope(|scope| {
        let (done, finished) = mpsc::channel();
        let xhci = &h.xhci;
        scope.spawn(move || {
            xhci.bar_write(0, DBOFF + 4, 4, 3);
            done.send(()).unwrap();
        });
        usb.expect(Call::Transfer(42, 0x81));
        finished.recv_timeout(Duration::from_millis(500)).expect("doorbell blocked on RPC");
        usb.expect(Call::Transfer(42, 0x81)); // Retried poll is still blocked in the helper.
        let (done, finished) = mpsc::channel();
        scope.spawn(move || {
            assert_eq!(xhci.bar_read(0, OP_USBSTS, 4) as u32 & USBSTS_HCH, 0);
            assert_eq!(xhci.usb_list(), ["first"]);
            xhci.bar_write(0, DBOFF + 4, 4, 3); // No duplicate RPC.
            xhci.detach_passthrough("first").unwrap();
            assert!(xhci.usb_list().is_empty());
            done.send(()).unwrap();
        });
        finished.recv_timeout(Duration::from_millis(500)).expect("state lock or close blocked on RPC");
        usb.reply(UsbTransferReply::Data(vec![7; 4]));
    });
    usb.expect(Call::Close(42)); // Worker has finished processing the late reply.
    assert_eq!(h.next_evt().unwrap().trb_type(), TRB_PORT_STATUS_CHANGE);
    assert!(h.next_evt().is_none());
    assert_eq!(h.mem.read_u32_le(DATA_BUF), Some(0));
}

#[test]
fn controller_reset_cancels_active_in_retry_and_queued_out_before_resetting_the_device() {
    let usb = Usb::new();
    let mut h = usb.configured();
    usb.reply(UsbTransferReply::Nak);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.expect(Call::Transfer(42, 0x81));
    usb.expect(Call::Transfer(42, 0x81));
    write_normal(&h, EP2_OUT_RING, DATA_BUF2);
    h.xhci.bar_write(0, DBOFF + 4, 4, 4);
    h.xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_HCRST));
    assert_eq!(h.xhci.bar_read(0, OP_USBSTS, 4), u64::from(USBSTS_HCH));
    usb.reply(UsbTransferReply::Nak); // A cancelled poll must never be rescheduled.
    usb.expect(Call::Reset(42));
    assert!(h.next_evt().is_none());
    assert_eq!(h.mem.read_u32_le(DATA_BUF), Some(0));
    drop(h);
    usb.expect(Call::Close(42));
}

#[test]
fn detached_slot_cannot_reach_replacement_on_the_same_port() {
    let usb = Usb::new();
    let mut h = usb.configured();
    h.xhci.detach_passthrough("first").unwrap();
    usb.expect(Call::Close(42));
    let port = usb.attach(&mut h, "replacement");
    assert_eq!(port, PORT_PASSTHROUGH_USB3_A as u8);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    {
        let st = h.xhci.core.state.lock().unwrap();
        assert_eq!(st.slots[0].port_id, 0);
    }
    assert!(h.next_evt().is_none());
    h.push_cmd(Trb { control: (TRB_DISABLE_SLOT << 10) | (1 << 24), ..Default::default() });
    // A new slot binding and a different endpoint provide a positive RPC barrier.
    let slot = h.setup_slot(port);
    usb.expect(Call::Reset(43));
    h.configure_eps(slot, 1 << 4, false, true);
    write_normal(&h, EP2_OUT_RING, DATA_BUF2);
    usb.reply(UsbTransferReply::Data(Vec::new()));
    h.xhci.bar_write(0, DBOFF + 4, 4, 4);
    usb.expect(Call::Transfer(43, 0x02));
    assert_eq!(h.wait_evt().param, EP2_OUT_RING);
}

#[test]
fn stop_and_restart_same_endpoint_invalidates_the_in_flight_retry() {
    let usb = Usb::new();
    let mut h = usb.configured();
    usb.reply(UsbTransferReply::Nak);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.expect(Call::Transfer(42, 0x81));
    usb.expect(Call::Transfer(42, 0x81));
    h.push_cmd(Trb { control: (TRB_STOP_ENDPOINT << 10) | (3 << 16) | (1 << 24), ..Default::default() });
    assert_eq!(h.next_evt().unwrap().trb_type(), TRB_CMD_COMPLETION);
    write_normal(&h, EP1_IN_RING, DATA_BUF2);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.reply(UsbTransferReply::Data(vec![1; 4]));
    usb.expect(Call::Transfer(42, 0x81));
    usb.reply(UsbTransferReply::Data(vec![2; 4]));
    assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
    assert_eq!(h.mem.read_u32_le(DATA_BUF), Some(0));
    assert_eq!(h.mem.read_u32_le(DATA_BUF2), Some(0x02020202));
    assert!(h.next_evt().is_none());
}

#[test]
fn cancelled_in_flight_out_transfer_is_never_replayed_on_stop_or_halt() {
    for halt_controller in [false, true] {
        let usb = Usb::new();
        let mut h = usb.configured();

        // Write a 2,048-byte OUT TD at EP2_OUT_RING.
        h.mem.write_bytes(DATA_BUF, &[0xAA; 2048]).unwrap();
        let first = Trb { param: DATA_BUF, status: 2048, control: (TRB_NORMAL << 10) | (1 << 5) | 1 };
        first.write(&h.mem, EP2_OUT_RING);
        h.xhci.bar_write(0, DBOFF + 4, 4, 4);
        usb.expect(Call::Transfer(42, 0x02));
        let first_payload = usb.out_payloads.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first_payload.len(), 2048);

        // Cancel while the 2,048-byte OUT transfer is in-flight in the helper.
        if halt_controller {
            h.xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_INTE));
        } else {
            h.push_cmd(Trb {
                control: (TRB_STOP_ENDPOINT << 10) | (4 << 16) | (1 << 24),
                ..Default::default()
            });
            assert_eq!(h.next_evt().unwrap().trb_type(), TRB_CMD_COMPLETION);
        }

        // Helper finishes the cancelled OUT RPC with a timeout error.
        usb.replies.send(Err("USB endpoint transfer timed out".into())).unwrap();

        // Append a new 4-byte OUT transfer at EP2_OUT_RING + 16 and restart.
        h.mem.write_bytes(DATA_BUF2, &[0xBB; 4]).unwrap();
        let second = Trb { param: DATA_BUF2, status: 4, control: (TRB_NORMAL << 10) | (1 << 5) | 1 };
        second.write(&h.mem, EP2_OUT_RING + 16);
        if halt_controller {
            h.xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));
            h.drain_evts();
        }
        h.xhci.bar_write(0, DBOFF + 4, 4, 4);
        usb.expect(Call::Transfer(42, 0x02));
        let second_payload = usb.out_payloads.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            second_payload,
            vec![0xBB; 4],
            "cancelled OUT transfer must not be replayed (halt_controller={halt_controller})"
        );
        usb.reply(UsbTransferReply::Data(Vec::new()));
        let ev = h.wait_evt();
        assert_eq!((ev.param, ev.status >> 24), (EP2_OUT_RING + 16, CC_SUCCESS));
    }
}

#[test]
fn erdp_ehb_preserves_intx_for_concurrent_async_completion() {
    let usb = Usb::new();
    let mut h = usb.configured();

    // Trigger Event 1 (IN transfer completion) and follow Linux's xHCI ISR order:
    // ack USBSTS.EINT -> ack IMAN.IP -> consume Event 1 -> BEFORE writing ERDP.EHB,
    // Event 2 arrives asynchronously -> write ERDP pointing at Event 1's end | EHB.
    write_normal(&h, EP1_IN_RING, DATA_BUF);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.expect(Call::Transfer(42, 0x81));
    usb.reply(UsbTransferReply::Data(vec![1; 4]));
    assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
    let erdp_after_first = EVT_RING + h.evt_off;

    // Guest ISR clears EINT and IMAN.IP after scanning Event 1.
    h.xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
    h.xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
    h.irq.take_events();

    // Event 2 completes asynchronously BEFORE the guest writes ERDP.EHB for Event 1.
    write_normal(&h, EP1_IN_RING + 16, DATA_BUF2);
    h.xhci.bar_write(0, DBOFF + 4, 4, 3);
    usb.expect(Call::Transfer(42, 0x81));
    usb.reply(UsbTransferReply::Data(vec![2; 4]));
    assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
    let erdp_after_second = EVT_RING + h.evt_off;

    // Guest now writes ERDP = erdp_after_first | EHB. Because Event 2 is still unread,
    // INTx must remain asserted (no spurious deassertion).
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, erdp_after_first | ERDP_EHB);
    assert_ne!(h.xhci.bar_read(0, OP_USBSTS, 4) & u64::from(USBSTS_EINT), 0);
    assert_ne!(h.xhci.bar_read(0, RT_IR0_BASE + IR_IMAN, 4) & u64::from(IMAN_IP), 0);
    assert_ne!(
        h.xhci.config_read(6, 2) & u64::from(PCI_STATUS_INTERRUPT),
        0,
        "PCI INTx must stay asserted for unread Event 2"
    );
    assert!(
        !h.irq.take_events().contains(&IrqEvent::Spi { intid: 35, level: false }),
        "ERDP.EHB must not deassert INTx while Event 2 is pending"
    );

    // Once the guest drains Event 2 and clears EINT/IMAN/ERDP, INTx lowers cleanly.
    h.xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
    h.xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
    h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, erdp_after_second | ERDP_EHB);
    assert_eq!(h.xhci.config_read(6, 2) & u64::from(PCI_STATUS_INTERRUPT), 0);
}

#[test]
fn masked_msix_pending_bit_is_cleared_by_hcrst_and_full_ack() {
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};

    let expected_msi = IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE };

    // Positive delivery control: unmasking WITHOUT HCRST or ack MUST deliver the latched MSI-X.
    {
        let usb = Usb::new();
        let mut h = usb.configured();
        let table = u64::from(MSIX_TABLE_OFF);
        h.xhci.bar_write(0, table, 8, GICM_DOORBELL_IPA);
        h.xhci.bar_write(0, table + 8, 4, u64::from(MSI_INTID_BASE));
        h.xhci.bar_write(0, table + 12, 4, 1); // vector masked
        h.xhci.config_write(CAP_MSIX_OFF + 2, 2, 0x8000);
        h.irq.take_events();

        write_normal(&h, EP1_IN_RING, DATA_BUF);
        h.xhci.bar_write(0, DBOFF + 4, 4, 3);
        usb.expect(Call::Transfer(42, 0x81));
        usb.reply(UsbTransferReply::Data(vec![9; 4]));
        assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
        assert_eq!(h.xhci.bar_read(0, u64::from(MSIX_PBA_OFF), 8) & 1, 1);
        assert!(h.irq.take_events().is_empty());

        // Unmasking without clearing must deliver exactly one valid MSI-X message.
        h.xhci.bar_write(0, table + 12, 4, 0);
        assert_eq!(h.irq.take_events(), [expected_msi]);
    }

    // Negative cases: HCRST, full ack, and Linux's MSI-X ack (no IMAN.IP write!) must clear PBA.
    for mode in ["hcrst", "full_ack", "linux_msix_ack"] {
        let usb = Usb::new();
        let mut h = usb.configured();
        let table = u64::from(MSIX_TABLE_OFF);
        h.xhci.bar_write(0, table, 8, GICM_DOORBELL_IPA);
        h.xhci.bar_write(0, table + 8, 4, u64::from(MSI_INTID_BASE));
        h.xhci.bar_write(0, table + 12, 4, 1); // vector masked
        h.xhci.config_write(CAP_MSIX_OFF + 2, 2, 0x8000); // MSIX_CTRL_ENABLE
        h.irq.take_events();

        // Complete an async transfer while vector 0 is masked -> PBA bit 0 latches and IMAN.IP auto-clears.
        write_normal(&h, EP1_IN_RING, DATA_BUF);
        h.xhci.bar_write(0, DBOFF + 4, 4, 3);
        usb.expect(Call::Transfer(42, 0x81));
        usb.reply(UsbTransferReply::Data(vec![9; 4]));
        assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
        assert_eq!(h.xhci.bar_read(0, RT_IR0_BASE + IR_IMAN, 4) & u64::from(IMAN_IP), 0);
        assert_eq!(h.xhci.bar_read(0, u64::from(MSIX_PBA_OFF), 8) & 1, 1);
        assert!(h.irq.take_events().is_empty());

        match mode {
            "hcrst" => h.xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_HCRST)),
            "full_ack" => {
                h.xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
                h.xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
                h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, (EVT_RING + h.evt_off) | ERDP_EHB);
            }
            "linux_msix_ack" => {
                // Linux MSI-X handler clears USBSTS.EINT + ERDP.EHB without writing IMAN.IP.
                h.xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
                h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, (EVT_RING + h.evt_off) | ERDP_EHB);
            }
            _ => unreachable!(),
        }
        assert_eq!(
            h.xhci.bar_read(0, u64::from(MSIX_PBA_OFF), 8) & 1,
            0,
            "stale MSI-X PBA bit must be cleared (mode={mode})"
        );

        // Unmasking vector 0 must NOT deliver the obsolete interrupt.
        h.xhci.bar_write(0, table + 12, 4, 0);
        assert!(
            h.irq.take_events().is_empty(),
            "unmasking after clear/reset must not deliver stale MSI-X (mode={mode})"
        );
    }

    // Unmasked Linux MSI-X flow: draining ring + USBSTS.EINT + ERDP.EHB (no IMAN write)
    // must produce exactly ONE MSI-X for the completion and ZERO redundant MSI-X on EHB.
    {
        let usb = Usb::new();
        let mut h = usb.configured();
        let table = u64::from(MSIX_TABLE_OFF);
        h.xhci.bar_write(0, table, 8, GICM_DOORBELL_IPA);
        h.xhci.bar_write(0, table + 8, 8, u64::from(MSI_INTID_BASE)); // unmasked
        h.xhci.config_write(CAP_MSIX_OFF + 2, 2, 0x8000);
        h.irq.take_events();

        write_normal(&h, EP1_IN_RING, DATA_BUF);
        h.xhci.bar_write(0, DBOFF + 4, 4, 3);
        usb.expect(Call::Transfer(42, 0x81));
        usb.reply(UsbTransferReply::Data(vec![7; 4]));
        assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
        assert_eq!(h.xhci.bar_read(0, RT_IR0_BASE + IR_IMAN, 4) & u64::from(IMAN_IP), 0);
        assert_eq!(h.irq.take_events(), [expected_msi]);

        h.xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
        h.xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, (EVT_RING + h.evt_off) | ERDP_EHB);
        assert!(h.irq.take_events().is_empty(), "empty ring ERDP.EHB must not re-raise MSI-X");
    }
}

#[test]
fn split_32bit_erdp_writes_across_4gib_segment_boundary_do_not_raise_spurious_irq() {
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};

    for use_msix in [false, true] {
        // Split RAM: 2 MiB below 4 GiB (for seg 0) + 2 MiB at 4 GiB (for seg 1).
        let mem = Arc::new(GuestMemory::new_split(0, 2 << 20, 1u64 << 32, 4 << 20).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let xhci = XhciPci::new(
            XhciConfig { bdf: PciBdf::new(0, 4, 0), intx_intid: 35, ..Default::default() },
            Arc::clone(&mem),
            irq.clone(),
        )
        .unwrap();

        let dcbaa = 0x1_0000u64;
        let cmd_ring = 0x2_0000u64;
        let erst = 0x3_0000u64;
        let seg0 = 0x4_0000u64; // < 4 GiB, 1 TRB
        let seg1 = (1u64 << 32) + 0x1_0000; // >= 4 GiB, 4 TRBs

        // Two ERST entries spanning the 4 GiB boundary.
        mem.write_bytes(erst, &seg0.to_le_bytes()).unwrap();
        mem.write_bytes(erst + 8, &1u32.to_le_bytes()).unwrap();
        mem.write_bytes(erst + 16, &seg1.to_le_bytes()).unwrap();
        mem.write_bytes(erst + 24, &4u32.to_le_bytes()).unwrap();

        xhci.bar_write(0, OP_CONFIG, 4, 8);
        xhci.bar_write(0, OP_DCBAAP_LO, 8, dcbaa);
        xhci.bar_write(0, OP_CRCR_LO, 8, cmd_ring | CRCR_RCS);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 2);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, erst);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, seg0);
        xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IE));
        if use_msix {
            let table = u64::from(MSIX_TABLE_OFF);
            xhci.bar_write(0, table, 8, GICM_DOORBELL_IPA);
            xhci.bar_write(0, table + 8, 8, u64::from(MSI_INTID_BASE));
            xhci.config_write(CAP_MSIX_OFF + 2, 2, 0x8000);
        }
        xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));

        // Drain initial port status change events? Only one event fits in seg0 so the very
        // first PSC advances `enqueue` from seg0 (0x0_0004_0000) to seg1 (0x1_0001_0000)!
        // Reset ring to a clean 1-event boundary by issuing a single No-Op command.
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, erst);
        xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
        xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
        irq.take_events();

        Trb { param: 0, status: 0, control: (TRB_NOOP_CMD << 10) | 1 }.write(&mem, cmd_ring);
        xhci.bar_write(0, DBOFF, 4, 0);
        assert!(!irq.take_events().is_empty(), "No-Op completion must raise an interrupt");

        // Event landed at seg0, advancing enqueue to seg1 (>= 4 GiB).
        // Guest acks EINT (and IMAN.IP for INTx), then writes ERDP = seg1 | EHB using
        // Linux's 32-bit low-then-high sequence (`lo_hi_writeq`).
        xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
        if !use_msix {
            xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
        }
        irq.take_events();

        xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 4, (seg1 & 0xffff_ffff) | ERDP_EHB);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_HI, 4, seg1 >> 32);

        assert_eq!(xhci.bar_read(0, OP_USBSTS, 4) & u64::from(USBSTS_EINT), 0);
        assert_eq!(xhci.bar_read(0, RT_IR0_BASE + IR_IMAN, 4) & u64::from(IMAN_IP), 0);
        assert_eq!(xhci.config_read(6, 2) & u64::from(PCI_STATUS_INTERRUPT), 0);
        assert!(
            irq.take_events().is_empty(),
            "split LO->HI ERDP across 4 GiB on empty ring must not raise spurious IRQ (msix={use_msix})"
        );
    }
}

#[test]
fn split_32bit_erdp_writes_preserve_pending_events_when_low_matches_enqueue() {
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};

    let expected_msi = IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE };

    for mode in ["intx", "msix_unmasked", "msix_masked"] {
        // Three 16-TRB segments at 0x40000, 0x1_0005_0000, and 0x50000:
        // after 32 events, enqueue == 0x50000 while ERDP for 16 acked events is 0x1_0005_0000
        // (identical low 32 bits as enqueue!).
        let mem = Arc::new(GuestMemory::new_split(0, 2 << 20, 1u64 << 32, 4 << 20).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let xhci = XhciPci::new(
            XhciConfig { bdf: PciBdf::new(0, 4, 0), intx_intid: 35, ..Default::default() },
            Arc::clone(&mem),
            irq.clone(),
        )
        .unwrap();

        let dcbaa = 0x1_0000u64;
        let cmd_ring = 0x2_0000u64;
        let erst = 0x3_0000u64;
        let seg0 = 0x4_0000u64;
        let seg1 = (1u64 << 32) + 0x5_0000;
        let seg2 = 0x5_0000u64;

        for (i, base) in [seg0, seg1, seg2].into_iter().enumerate() {
            let off = erst + (i as u64) * 16;
            mem.write_bytes(off, &base.to_le_bytes()).unwrap();
            mem.write_bytes(off + 8, &16u32.to_le_bytes()).unwrap();
        }

        xhci.bar_write(0, OP_CONFIG, 4, 8);
        xhci.bar_write(0, OP_DCBAAP_LO, 8, dcbaa);
        xhci.bar_write(0, OP_CRCR_LO, 8, cmd_ring | CRCR_RCS);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 3);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, erst);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 8, seg0);
        xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IE));
        if mode != "intx" {
            let table = u64::from(MSIX_TABLE_OFF);
            xhci.bar_write(0, table, 8, GICM_DOORBELL_IPA);
            xhci.bar_write(0, table + 8, 4, u64::from(MSI_INTID_BASE));
            xhci.bar_write(0, table + 12, 4, u64::from(mode == "msix_masked"));
            xhci.config_write(CAP_MSIX_OFF + 2, 2, 0x8000);
        }
        xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));

        // Reset ERST after initial PSC events so we have a clean 0-event baseline.
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, erst);
        xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
        xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
        irq.take_events();

        // Produce exactly 32 No-Op command completion events (16 in seg0, 16 in seg1),
        // advancing `enqueue` to `seg2` (0x0_0005_0000).
        for i in 0..32u64 {
            Trb { param: 0, status: 0, control: (TRB_NOOP_CMD << 10) | 1 }.write(&mem, cmd_ring + i * 16);
        }
        xhci.bar_write(0, DBOFF, 4, 0);

        // Guest acks EINT (and IMAN.IP for INTx), then acknowledges ONLY the first 16 events
        // (`ERDP = seg1 = 0x1_0005_0000 | EHB`) via Linux's 32-bit LO->HI write sequence.
        xhci.bar_write(0, OP_USBSTS, 4, u64::from(USBSTS_EINT));
        if mode == "intx" {
            xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IP | IMAN_IE));
        }
        irq.take_events();

        xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_LO, 4, (seg1 & 0xffff_ffff) | ERDP_EHB);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERDP_HI, 4, seg1 >> 32);

        // 16 events remain unread in seg1 -> notification MUST be preserved/re-raised in all 3 modes!
        assert_ne!(xhci.bar_read(0, OP_USBSTS, 4) & u64::from(USBSTS_EINT), 0, "mode={mode}");
        match mode {
            "intx" => {
                assert_ne!(xhci.bar_read(0, RT_IR0_BASE + IR_IMAN, 4) & u64::from(IMAN_IP), 0);
                assert_ne!(xhci.config_read(6, 2) & u64::from(PCI_STATUS_INTERRUPT), 0);
                assert_eq!(irq.take_events(), [IrqEvent::Spi { intid: 35, level: true }]);
            }
            "msix_unmasked" => {
                assert_eq!(irq.take_events(), [expected_msi]);
            }
            "msix_masked" => {
                assert_eq!(xhci.bar_read(0, u64::from(MSIX_PBA_OFF), 8) & 1, 1);
                assert!(irq.take_events().is_empty());
                // Unmasking must deliver the pending notification for the 16 unread events.
                xhci.bar_write(0, u64::from(MSIX_TABLE_OFF) + 12, 4, 0);
                assert_eq!(irq.take_events(), [expected_msi]);
            }
            _ => unreachable!(),
        }
    }
}
