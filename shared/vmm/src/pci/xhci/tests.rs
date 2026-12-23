// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for `XhciPci`: port status, command ring, descriptors, USB 3.0 BOT CD-ROM
//! (`INQUIRY`, `READ_CAPACITY(10)`, multi-TRB `READ(10)`, live eject/swap), and USB HID
//! Keyboard + Tablet parked Interrupt IN completion.

use super::regs::*;
use super::trb::Trb;
use super::{XhciConfig, XhciPci};
use crate::gic::FakeIrqSink;
use crate::layout::RAM_BASE;
use crate::mem::GuestMemory;
use crate::pci::bus::{PciBdf, PciDevice};
use crate::traits::VmmInputEvent;
use std::io::Write;
use std::sync::Arc;

#[cfg(target_os = "linux")]
mod usb_devices;

pub(super) const CMD_RING: u64 = RAM_BASE + 0x10000;
pub(super) const DCBAA: u64 = RAM_BASE + 0x11000;
pub(super) const ERST: u64 = RAM_BASE + 0x12000;
pub(super) const EVT_RING: u64 = RAM_BASE + 0x13000;
pub(super) const DEV_CTX_1: u64 = RAM_BASE + 0x14000;
pub(super) const IN_CTX_1: u64 = RAM_BASE + 0x15000;
pub(super) const EP0_RING: u64 = RAM_BASE + 0x16000;
const EP1_IN_RING: u64 = RAM_BASE + 0x17000;
const EP2_OUT_RING: u64 = RAM_BASE + 0x18000;
pub(super) const DATA_BUF: u64 = RAM_BASE + 0x20000;
const DATA_BUF2: u64 = RAM_BASE + 0x21000;

pub(super) struct Harness {
    pub(super) xhci: XhciPci,
    pub(super) mem: Arc<GuestMemory>,
    pub(super) irq: Arc<FakeIrqSink>,
    pub(super) cmd_off: u64,
    pub(super) evt_off: u64,
}

impl Harness {
    fn new(iso_bytes: Option<&[u8]>) -> (Self, Option<tempfile::NamedTempFile>) {
        Self::made(iso_bytes, false)
    }

    fn with_mouse() -> Self {
        Self::made(None, true).0
    }

    fn made(iso_bytes: Option<&[u8]>, relative_mouse: bool) -> (Self, Option<tempfile::NamedTempFile>) {
        let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let tmp = iso_bytes.map(|bytes| {
            let mut f = tempfile::NamedTempFile::new().unwrap();
            f.write_all(bytes).unwrap();
            f.flush().unwrap();
            f
        });
        let cfg = XhciConfig {
            bdf: PciBdf::new(0, 6, 0),
            intx_intid: 35,
            cdrom: tmp.as_ref().map(|f| f.path().to_path_buf()),
            answer_disc: None,
            usb_stick: None,
            relative_mouse,
        };
        let xhci = XhciPci::new(cfg, Arc::clone(&mem), irq.clone()).unwrap();

        // Program ERST (1 segment, 64 TRBs).
        let mut erst_ent = [0u8; 16];
        erst_ent[0..8].copy_from_slice(&EVT_RING.to_le_bytes());
        erst_ent[8..12].copy_from_slice(&64u32.to_le_bytes());
        mem.write_bytes(ERST, &erst_ent).unwrap();

        xhci.bar_write(0, OP_DCBAAP_LO, 8, DCBAA);
        xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING | CRCR_RCS);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 1);
        xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, ERST);
        xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IE));
        xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));

        (Self { xhci, mem, irq, cmd_off: 0, evt_off: 0 }, tmp)
    }

    pub(super) fn push_cmd(&mut self, trb: Trb) {
        let mut t = trb;
        t.control |= 1; // cycle=1
        assert!(t.write(&self.mem, CMD_RING + self.cmd_off));
        self.cmd_off += 16;
        self.xhci.bar_write(0, DBOFF, 4, 0);
    }

    pub(super) fn next_evt(&mut self) -> Option<Trb> {
        // Synchronize guest RAM reads with the asynchronous event producer.
        let _st = self.xhci.core.state.lock().unwrap();
        let t = Trb::read(&self.mem, EVT_RING + self.evt_off)?;
        if !t.cycle() {
            return None;
        }
        self.evt_off += 16;
        Some(t)
    }

    fn wait_evt(&mut self) -> Trb {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(evt) = self.next_evt() {
                return evt;
            }
            assert!(Instant::now() < deadline, "timed out waiting for an xHCI completion");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub(super) fn drain_evts(&mut self) -> Vec<Trb> {
        let mut out = Vec::new();
        while let Some(e) = self.next_evt() {
            out.push(e);
        }
        out
    }

    pub(super) fn setup_slot(&mut self, port_id: u8) -> u8 {
        self.drain_evts();
        // Reset port.
        let port_off = PORT_REGS_BASE + u64::from(port_id - 1) * PORT_REGS_STRIDE;
        self.xhci.bar_write(0, port_off, 4, u64::from(PORTSC_PP | PORTSC_PR));
        let psc = self.xhci.bar_read(0, port_off, 4) as u32;
        assert_ne!(psc & PORTSC_PED, 0);
        assert_ne!(psc & PORTSC_PRC, 0);
        self.drain_evts();

        // EnableSlot.
        self.push_cmd(Trb { control: TRB_ENABLE_SLOT << 10, ..Default::default() });
        let ev = self.next_evt().expect("enable slot evt");
        assert_eq!(ev.trb_type(), TRB_CMD_COMPLETION);
        assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
        let slot_id = ev.slot_id();
        assert_eq!(slot_id, 1);

        // Point DCBAA[1] to DEV_CTX_1.
        self.mem.write_bytes(DCBAA + u64::from(slot_id) * 8, &DEV_CTX_1.to_le_bytes()).unwrap();
        // Fill Input Context: slot dw1 = port_id << 16, ep0 = EP0_RING | cycle=1.
        self.mem.write_bytes(IN_CTX_1, &[0u8; 0x400]).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x04, &0x03u32.to_le_bytes()).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x24, &(u32::from(port_id) << 16).to_le_bytes()).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x44, &(512u32 << 16).to_le_bytes()).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x48, &(EP0_RING | 1).to_le_bytes()).unwrap();

        self.push_cmd(Trb {
            param: IN_CTX_1,
            control: (TRB_ADDRESS_DEVICE << 10) | (u32::from(slot_id) << 24),
            ..Default::default()
        });
        let ev2 = self.next_evt().expect("address device evt");
        assert_eq!((ev2.status >> 24) & 0xff, CC_SUCCESS);
        slot_id
    }

    fn configure_eps(&mut self, slot_id: u8, add_flags: u32, ep1_in: bool, ep2_out: bool) {
        self.mem.write_bytes(IN_CTX_1, &[0u8; 0x400]).unwrap();
        self.mem.write_bytes(IN_CTX_1 + 0x04, &add_flags.to_le_bytes()).unwrap();
        if ep1_in {
            // DCI 3 -> Input Context index 4 -> offset 0x80.
            self.mem.write_bytes(IN_CTX_1 + 0x84, &(1024u32 << 16).to_le_bytes()).unwrap();
            self.mem.write_bytes(IN_CTX_1 + 0x88, &(EP1_IN_RING | 1).to_le_bytes()).unwrap();
        }
        if ep2_out {
            // DCI 4 -> Input Context index 5 -> offset 0xA0.
            self.mem.write_bytes(IN_CTX_1 + 0xa4, &(1024u32 << 16).to_le_bytes()).unwrap();
            self.mem.write_bytes(IN_CTX_1 + 0xa8, &(EP2_OUT_RING | 1).to_le_bytes()).unwrap();
        }
        self.push_cmd(Trb {
            param: IN_CTX_1,
            control: (TRB_CONFIGURE_ENDPOINT << 10) | (u32::from(slot_id) << 24),
            ..Default::default()
        });
        let ev = self.next_evt().expect("configure ep evt");
        assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
    }

    pub(super) fn send_ep0_in(&mut self, slot_id: u8, setup: [u8; 8], len: u32) -> Vec<u8> {
        let setup_trb = Trb {
            param: u64::from_le_bytes(setup),
            status: 8,
            control: (TRB_SETUP_STAGE << 10) | (1 << 6) | 1,
        };
        let data_trb = Trb { param: DATA_BUF, status: len, control: (TRB_DATA_STAGE << 10) | (1 << 16) | 1 };
        let status_trb = Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1, ..Default::default() };
        setup_trb.write(&self.mem, EP0_RING);
        if len > 0 {
            self.mem.write_bytes(DATA_BUF, &vec![0u8; len as usize]).unwrap();
            data_trb.write(&self.mem, EP0_RING + 16);
            status_trb.write(&self.mem, EP0_RING + 32);
        } else {
            let status_in =
                Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 16) | (1 << 5) | 1, ..Default::default() };
            status_in.write(&self.mem, EP0_RING + 16);
        }
        // Reset EP0 dequeue for simplicity.
        self.push_cmd(Trb {
            param: EP0_RING | 1,
            control: (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (u32::from(slot_id) << 24),
            ..Default::default()
        });
        self.drain_evts();
        self.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 1);
        let ev = self.wait_evt();
        assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
        let mut out = vec![0u8; len as usize];
        self.mem.read_bytes(DATA_BUF, &mut out).unwrap();
        out
    }
}

#[test]
fn enumerates_ports_and_reads_usb_cdrom_via_bot() {
    let mut iso = vec![0u8; 4096];
    iso[0..16].copy_from_slice(b"HELLO_UEFI_BOOT!");
    iso[2048..2064].copy_from_slice(b"SECTOR_ONE_MAGIC");
    let (mut h, _tmp) = Harness::new(Some(&iso));

    // Port connect events fired on RS 0->1 for Keyboard (1), Tablet (2), CD-ROM (5).
    let boot_evts = h.drain_evts();
    let ports: Vec<u8> = boot_evts.iter().map(|e| ((e.param >> 24) & 0xff) as u8).collect();
    assert_eq!(ports, vec![1, 2, 5]);
    assert!(!h.irq.take_events().is_empty());

    let slot_id = h.setup_slot(5);
    let dev_desc = h.send_ep0_in(slot_id, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00], 18);
    assert_eq!(dev_desc[0], 18);
    assert_eq!(dev_desc[1], 0x01);
    assert_eq!(dev_desc[3], 0x03); // USB 3.00

    h.configure_eps(slot_id, (1 << 3) | (1 << 4), true, true);

    // Send CBW for READ(10) LBA 0, 2 blocks (4096 bytes) on EP2 OUT.
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4..8].copy_from_slice(&0xdead_beefu32.to_le_bytes());
    cbw[8..12].copy_from_slice(&4096u32.to_le_bytes());
    cbw[12] = 0x80; // IN
    cbw[14] = 10;
    cbw[15] = 0x28; // READ(10)
    cbw[23] = 2; // 2 blocks
    h.mem.write_bytes(DATA_BUF, &cbw).unwrap();
    Trb { param: DATA_BUF, status: 31, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP2_OUT_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 4);
    let out_ev = h.next_evt().expect("cbw out evt");
    assert_eq!((out_ev.status >> 24) & 0xff, CC_SUCCESS);

    // Chain two 2048-byte Normal TRBs for the IN data phase.
    h.mem.write_bytes(DATA_BUF, &[0u8; 2048]).unwrap();
    h.mem.write_bytes(DATA_BUF2, &[0u8; 2048]).unwrap();
    Trb {
        param: DATA_BUF,
        status: 2048,
        control: (TRB_NORMAL << 10) | (1 << 4) | 1, // chain=1
    }
    .write(&h.mem, EP1_IN_RING);
    Trb {
        param: DATA_BUF2,
        status: 2048,
        control: (TRB_NORMAL << 10) | (1 << 5) | 1, // ioc=1
    }
    .write(&h.mem, EP1_IN_RING + 16);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let in_ev = h.next_evt().expect("data in evt");
    assert_eq!((in_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut s0 = [0u8; 16];
    let mut s1 = [0u8; 16];
    h.mem.read_bytes(DATA_BUF, &mut s0).unwrap();
    h.mem.read_bytes(DATA_BUF2, &mut s1).unwrap();
    assert_eq!(&s0, b"HELLO_UEFI_BOOT!");
    assert_eq!(&s1, b"SECTOR_ONE_MAGIC");
    assert_eq!(h.xhci.cd_rd_bytes(), 4096);

    // Read 13-byte CSW.
    Trb { param: DATA_BUF, status: 13, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP1_IN_RING + 32);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let csw_ev = h.next_evt().expect("csw evt");
    assert_eq!((csw_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut csw = [0u8; 13];
    h.mem.read_bytes(DATA_BUF, &mut csw).unwrap();
    assert_eq!(&csw[0..4], &0x5342_5355u32.to_le_bytes());
    assert_eq!(&csw[4..8], &0xdead_beefu32.to_le_bytes());
    assert_eq!(csw[12], 0); // GOOD

    // Live eject works when tray is unlocked.
    assert!(h.xhci.eject_disc(false).is_ok());
}

#[test]
fn hid_keyboard_and_tablet_park_and_complete_on_input() {
    let (mut h, _tmp) = Harness::new(None);
    let slot_id = h.setup_slot(2); // Tablet
    h.configure_eps(slot_id, 1 << 3, true, false);
    // SET_CONFIGURATION = 1.
    let setup = [0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
    let _ = h.send_ep0_in(slot_id, setup, 0);
    assert!(h.xhci.has_tablet_ready());

    // Post Interrupt IN TD before any input exists -> stays parked.
    h.mem.write_bytes(DATA_BUF, &[0u8; 6]).unwrap();
    Trb { param: DATA_BUF, status: 6, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }.write(&h.mem, EP1_IN_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    assert!(h.next_evt().is_none());

    // Inject pointer move + left button click -> wakes parked TD and writes 6-byte report.
    assert!(h.xhci.inject_input(&[
        VmmInputEvent::Abs { axis: 0, value: 1234 },
        VmmInputEvent::Abs { axis: 1, value: 5678 },
        VmmInputEvent::Button { code: 0x110, down: true },
        VmmInputEvent::Sync,
    ]));
    let ev = h.next_evt().expect("tablet report evt");
    assert_eq!((ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut rep = [0u8; 6];
    h.mem.read_bytes(DATA_BUF, &mut rep).unwrap();
    assert_eq!(rep[0], 1); // left button
    assert_eq!(u16::from_le_bytes([rep[1], rep[2]]), 1234);
    assert_eq!(u16::from_le_bytes([rep[3], rep[4]]), 5678);
    assert_eq!(rep[5], 0);
}

#[test]
fn a_relative_mouse_is_a_port_of_its_own_and_has_the_buttons_once_it_moves_or_is_chosen() {
    use VmmInputEvent::{Abs, Button, Rel, Wheel};
    let ports = |h: &Harness| (h.xhci.bar_read(0, CAP_HCSPARAMS1, 4) >> 24) as usize;
    let plain = Harness::new(None).0;
    assert_eq!(ports(&plain), port_count(false, MORE_USB2_PORTS));
    assert!(!plain.xhci.has_relative_mouse());
    let mut h = Harness::with_mouse();
    assert_eq!(ports(&h), port_count(true, MORE_USB2_PORTS));
    assert_eq!(h.xhci.bar_read(0, XECP_OFFSET + 0x20, 4), 0x0200_0002);
    // Before the guest has set it up, what is meant for it goes to nobody.
    assert!(!h.xhci.inject_input(&[Rel { axis: 0, value: 3 }]));

    let slot_id = h.setup_slot(PORT_HID_MOUSE as u8);
    h.configure_eps(slot_id, 1 << 3, true, false);
    let _ = h.send_ep0_in(slot_id, [0x00, 0x09, 0x01, 0, 0, 0, 0, 0], 0);
    let mut next = 0;
    let mut report = |h: &mut Harness| {
        let td = Trb { param: DATA_BUF, status: 4, control: (TRB_NORMAL << 10) | (1 << 5) | 1 };
        td.write(&h.mem, EP1_IN_RING + next * 16);
        next += 1;
        h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
        let event = h.next_evt()?;
        assert_eq!((event.status >> 24) & 0xff, CC_SUCCESS);
        let mut bytes = [0u8; 4];
        h.mem.read_bytes(DATA_BUF, &mut bytes).unwrap();
        Some(bytes)
    };
    assert!(h.xhci.inject_input(&[Rel { axis: 0, value: 200 }, Rel { axis: 1, value: -2 }]));
    assert_eq!(report(&mut h), Some([0, 127, 254, 0]));
    assert_eq!(report(&mut h), Some([0, 73, 0, 0]));
    assert!(h.xhci.inject_input(&[Button { code: 2, down: true }, Wheel { axis: 0, value: 1 }]));
    assert_eq!(report(&mut h), Some([2, 0, 0, 1]));
    // Back to the tablet with the button held: it is let go here, and the tablet has the next one.
    h.xhci.select_pointer(false);
    assert_eq!(report(&mut h), Some([0; 4]));
    assert!(!h.xhci.inject_input(&[Button { code: 0, down: true }, Abs { axis: 0, value: 1 }]));
    h.xhci.select_pointer(true);
    assert!(h.xhci.inject_input(&[Button { code: 0, down: true }]));
    assert_eq!(report(&mut h), Some([1, 0, 0, 0]));
    h.xhci.release_all_input();
    assert_eq!(report(&mut h), Some([0; 4]));
    assert_eq!(report(&mut h), None);
}

#[test]
fn control_in_with_ioc_on_setup_data_status_emits_three_events_in_order() {
    let (mut h, _tmp) = Harness::new(None);
    let slot_id = h.setup_slot(1); // Keyboard

    // EDK2 XhcCreateTransferTrb sets IOC=1 on Setup, Data, and Status TRBs.
    let setup = [0x80u8, 0x06, 0x00, 0x01, 0x00, 0x00, 8, 0x00];
    let setup_trb = Trb {
        param: u64::from_le_bytes(setup),
        status: 8,
        control: (TRB_SETUP_STAGE << 10) | (3 << 16) | (1 << 6) | (1 << 5) | 1,
    };
    let data_trb = Trb {
        param: DATA_BUF,
        status: 8,
        control: (TRB_DATA_STAGE << 10) | (1 << 16) | (1 << 5) | (1 << 2) | 1,
    };
    let status_trb = Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1, ..Default::default() };
    h.mem.write_bytes(DATA_BUF, &[0u8; 8]).unwrap();
    setup_trb.write(&h.mem, EP0_RING);
    data_trb.write(&h.mem, EP0_RING + 16);
    status_trb.write(&h.mem, EP0_RING + 32);

    h.push_cmd(Trb {
        param: EP0_RING | 1,
        control: (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (u32::from(slot_id) << 24),
        ..Default::default()
    });
    h.drain_evts();

    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 1);

    let ev0 = h.next_evt().expect("setup stage evt");
    let ev1 = h.next_evt().expect("data stage evt");
    let ev2 = h.next_evt().expect("status stage evt");
    assert!(h.next_evt().is_none());

    assert_eq!((ev0.param, (ev0.status >> 24) & 0xff), (EP0_RING, CC_SUCCESS));
    assert_eq!((ev1.param, (ev1.status >> 24) & 0xff), (EP0_RING + 16, CC_SUCCESS));
    assert_eq!((ev2.param, (ev2.status >> 24) & 0xff), (EP0_RING + 32, CC_SUCCESS));
    let mut desc = [0u8; 8];
    h.mem.read_bytes(DATA_BUF, &mut desc).unwrap();
    assert_eq!(desc[0], 18);
    assert_eq!(desc[1], 0x01);
}

#[test]
fn control_in_with_winpe_data_and_status_event_data_trbs() {
    let (mut h, _tmp) = Harness::new(None);
    let slot_id = h.setup_slot(1); // Keyboard

    let data_ed_param: u64 = 0xffff_a68e_d424_d790;
    let status_ed_param: u64 = 0xffff_a68e_d424_d800;
    let setup = [0x80u8, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00];

    let setup_trb = Trb {
        param: u64::from_le_bytes(setup),
        status: 8,
        control: (TRB_SETUP_STAGE << 10) | (3 << 16) | (1 << 6) | 1,
    };
    let data_trb = Trb {
        param: DATA_BUF,
        status: 18,
        control: (TRB_DATA_STAGE << 10) | (1 << 16) | (1 << 4) | 1, // CH=1, IOC=0
    };
    let data_ed = Trb {
        param: data_ed_param,
        status: 0,
        control: (TRB_EVENT_DATA << 10) | (1 << 5) | 1, // CH=0, IOC=1
    };
    let status_trb = Trb {
        control: (TRB_STATUS_STAGE << 10) | (1 << 4) | 1, // CH=1, IOC=0
        ..Default::default()
    };
    let status_ed = Trb {
        param: status_ed_param,
        status: 0,
        control: (TRB_EVENT_DATA << 10) | (1 << 5) | 1, // CH=0, IOC=1
    };

    h.mem.write_bytes(DATA_BUF, &[0u8; 18]).unwrap();
    setup_trb.write(&h.mem, EP0_RING);
    data_trb.write(&h.mem, EP0_RING + 16);
    data_ed.write(&h.mem, EP0_RING + 32);
    status_trb.write(&h.mem, EP0_RING + 48);
    status_ed.write(&h.mem, EP0_RING + 64);

    h.push_cmd(Trb {
        param: EP0_RING | 1,
        control: (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (u32::from(slot_id) << 24),
        ..Default::default()
    });
    h.drain_evts();

    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 1);

    let ev0 = h.next_evt().expect("data event data evt");
    let ev1 = h.next_evt().expect("status event data evt");
    assert!(h.next_evt().is_none());

    assert_eq!(ev0.param, data_ed_param);
    assert_eq!((ev0.status >> 24) & 0xff, CC_SUCCESS);
    assert_eq!(ev0.status & 0x00ff_ffff, 18); // ED=1 -> bytes transferred
    assert_ne!(ev0.control & (1 << 2), 0); // ED=1

    assert_eq!(ev1.param, status_ed_param);
    assert_eq!((ev1.status >> 24) & 0xff, CC_SUCCESS);
    assert_eq!(ev1.status & 0x00ff_ffff, 0);
    assert_ne!(ev1.control & (1 << 2), 0); // ED=1
}

#[test]
fn bot_failed_data_in_emits_zlp_before_csw() {
    let iso = vec![0u8; 4096];
    let (mut h, _tmp) = Harness::new(Some(&iso));
    let slot_id = h.setup_slot(5);
    h.configure_eps(slot_id, (1 << 3) | (1 << 4), true, true);

    // Unsupported DVD CSS REPORT KEY (0xA4) with data_len=8, DIR=IN.
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4..8].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    cbw[8..12].copy_from_slice(&8u32.to_le_bytes());
    cbw[12] = 0x80; // IN
    cbw[14] = 12;
    cbw[15] = 0xa4; // REPORT KEY
    cbw[24] = 8;
    h.mem.write_bytes(DATA_BUF, &cbw).unwrap();
    Trb { param: DATA_BUF, status: 31, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP2_OUT_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 4);
    let _ = h.next_evt().expect("cbw evt");

    // Bulk IN Data Phase (8B) -> must complete as 0-byte short packet (NOT consume CSW).
    Trb { param: DATA_BUF, status: 8, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }.write(&h.mem, EP1_IN_RING);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let data_ev = h.next_evt().expect("zlp data evt");
    assert_eq!((data_ev.status >> 24) & 0xff, CC_SHORT_PACKET);
    assert_eq!(data_ev.status & 0x00ff_ffff, 8); // residual = 8 bytes (0 transferred)

    // Next Bulk IN (13B) -> returns intact CSW with status=1 (FAILED), residue=8.
    h.mem.write_bytes(DATA_BUF, &[0u8; 13]).unwrap();
    Trb { param: DATA_BUF, status: 13, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
        .write(&h.mem, EP1_IN_RING + 16);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_id) * 4, 4, 3);
    let csw_ev = h.next_evt().expect("csw evt");
    assert_eq!((csw_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut csw = [0u8; 13];
    h.mem.read_bytes(DATA_BUF, &mut csw).unwrap();
    assert_eq!(&csw[0..4], &0x5342_5355u32.to_le_bytes());
    assert_eq!(&csw[4..8], &0x1234_5678u32.to_le_bytes());
    assert_eq!(u32::from_le_bytes([csw[8], csw[9], csw[10], csw[11]]), 8);
    assert_eq!(csw[12], 1); // Command Failed
}

#[test]
fn uvc_camera_hotplugs_negotiates_probe_and_streams_yuy2_bulk_frame() {
    use super::camera::{CAMERA_FRAME_BYTES, CameraSocketServer};
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    let mem = Arc::new(GuestMemory::new(0x400000).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let xhci = Arc::new(
        XhciPci::new(
            XhciConfig {
                bdf: PciBdf::new(0, 6, 0),
                intx_intid: 35,
                cdrom: None,
                answer_disc: None,
                usb_stick: None,
                relative_mouse: false,
            },
            Arc::clone(&mem),
            irq.clone(),
        )
        .unwrap(),
    );

    // Program ERST (1 segment, 64 TRBs).
    let mut erst_ent = [0u8; 16];
    erst_ent[0..8].copy_from_slice(&EVT_RING.to_le_bytes());
    erst_ent[8..12].copy_from_slice(&64u32.to_le_bytes());
    mem.write_bytes(ERST, &erst_ent).unwrap();
    xhci.bar_write(0, OP_DCBAAP_LO, 8, DCBAA);
    xhci.bar_write(0, OP_CRCR_LO, 8, CMD_RING | CRCR_RCS);
    xhci.bar_write(0, RT_IR0_BASE + IR_ERSTSZ, 4, 1);
    xhci.bar_write(0, RT_IR0_BASE + IR_ERSTBA_LO, 8, ERST);
    xhci.bar_write(0, RT_IR0_BASE + IR_IMAN, 4, u64::from(IMAN_IE));
    xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_RS | USBCMD_INTE));

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("camera.sock");
    let mut srv = CameraSocketServer::start(sock.clone(), Arc::clone(&xhci)).unwrap();

    // Initially Port 3 (camera) is disconnected.
    let p3_off = PORT_REGS_BASE + u64::from(PORT_CAMERA as u32 - 1) * PORT_REGS_STRIDE;
    assert_eq!(xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS, 0);

    // Connecting a viewer hot-plugs Port 3.
    let mut client = UnixStream::connect(&sock).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while (xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_ne!(xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS, 0);

    // Direct unit check on UVC control descriptors, probe/commit, and bulk frame framing.
    {
        use super::device::{ControlResult, SetupPacket, TransferResult, UsbDevice};
        let mut cam = super::camera::UsbUvcCamera::new();
        let dev_res = cam.handle_control(SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0, 0, 18, 0]), &[]);
        assert!(
            matches!(dev_res, ControlResult::DataIn(ref b) if b.len() == 18 && b[8] == 0xf4 && b[9] == 0x46)
        );
        let cfg_res =
            cam.handle_control(SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x02, 0, 0, 0xff, 0]), &[]);
        assert!(matches!(cfg_res, ControlResult::DataIn(ref b) if b.len() == 159));
        let probe =
            cam.handle_control(SetupPacket::from_bytes([0xa1, 0x81, 0x00, 0x01, 0x01, 0x00, 26, 0]), &[]);
        let probe_bytes = match probe {
            ControlResult::DataIn(b) => b,
            other => panic!("unexpected probe reply: {other:?}"),
        };
        assert_eq!(probe_bytes.len(), 26);
        assert_eq!(u32::from_le_bytes(probe_bytes[18..22].try_into().unwrap()), CAMERA_FRAME_BYTES as u32);
        assert_eq!(
            cam.handle_control(
                SetupPacket::from_bytes([0x21, 0x01, 0x00, 0x02, 0x01, 0x00, 26, 0]),
                &probe_bytes
            ),
            ControlResult::Ack
        );
        assert_eq!(cam.handle_transfer(0x81, &[], 512), TransferResult::Nak);

        let mut frame = vec![0x5au8; CAMERA_FRAME_BYTES];
        frame[0] = 0x11;
        frame[CAMERA_FRAME_BYTES - 1] = 0x99;
        cam.push_frame(frame);
        let mut collected = Vec::with_capacity(CAMERA_FRAME_BYTES);
        let mut saw_eof = false;
        while !saw_eof {
            match cam.handle_transfer(0x81, &[], 4096) {
                TransferResult::Complete(chunk) => {
                    assert_eq!(chunk[0], 2);
                    saw_eof = (chunk[1] & 0x02) != 0;
                    collected.extend_from_slice(&chunk[2..]);
                }
                other => panic!("expected frame chunk, got {other:?}"),
            }
        }
        assert_eq!(collected.len(), CAMERA_FRAME_BYTES);
        assert_eq!(collected[0], 0x11);
        assert_eq!(collected[CAMERA_FRAME_BYTES - 1], 0x99);
    }

    // Stream one full frame over camera.sock, verify disconnect detaches Port 3 cleanly.
    let frame = vec![0x33u8; CAMERA_FRAME_BYTES];
    client.write_all(&frame).unwrap();
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(2);
    while (xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS) != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(xhci.bar_read(0, p3_off, 4) as u32 & PORTSC_CCS, 0);
    srv.shutdown();
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn passthrough_is_unavailable_without_the_usb_helper() {
    let (h, _) = Harness::new(None);
    assert!(h.xhci.usb_list().is_empty());
    assert!(h.xhci.detach_passthrough("usb-test").is_err());
}

// Reuse a valid DMA buffer so that only the aggregate request length is tested.
fn write_max_payload(h: &Harness, mut addr: u64, dci: usize, chain_last: bool) -> u64 {
    let mut remaining = super::ring_exec::td_payload_limit(dci);
    let mut kind = if dci == 1 { TRB_DATA_STAGE } else { TRB_NORMAL };
    while remaining > 0 {
        let len = remaining.min(65536);
        remaining -= len;
        let flags = if remaining > 0 || chain_last { 1 << 4 } else { 1 << 5 };
        assert!(
            Trb { param: DATA_BUF, status: len as u32, control: (kind << 10) | flags | 1 }
                .write(&h.mem, addr)
        );
        addr += 16;
        kind = TRB_NORMAL;
    }
    addr
}

#[test]
fn chained_control_and_data_tds_reject_one_byte_over_the_wire_limit() {
    for (dci, ring) in [(1, EP0_RING), (3, EP1_IN_RING), (4, EP2_OUT_RING)] {
        let (mut h, _) = Harness::new(None);
        let slot = h.setup_slot(1);
        h.configure_eps(slot, (1 << 3) | (1 << 4), true, true);
        let mut addr = ring;
        if dci == 1 {
            Trb {
                param: u64::from_le_bytes([0, 9, 1, 0, 0, 0, 0, 0]),
                status: 8,
                control: (TRB_SETUP_STAGE << 10) | (1 << 6) | 1,
            }
            .write(&h.mem, addr);
            addr += 16;
        }
        addr = write_max_payload(&h, addr, dci as usize, true);
        Trb { param: DATA_BUF, status: 1, control: (TRB_NORMAL << 10) | (1 << 4) | 1 }.write(&h.mem, addr);
        // This trailing TRB must never be treated as a fresh transfer.
        Trb { param: DATA_BUF, status: 1, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
            .write(&h.mem, addr + 16);
        h.xhci.bar_write(0, DBOFF + 4, 4, dci);
        let ev = h.next_evt().unwrap();
        assert_eq!((ev.param, ev.status >> 24), (addr, CC_TRB_ERROR));
        h.xhci.bar_write(0, DBOFF + 4, 4, dci);
        assert!(h.next_evt().is_none());
        assert!(!h.xhci.has_keyboard_ready());
    }
}

#[test]
fn unreadable_transfer_ring_reports_a_trb_error() {
    let (mut h, _) = Harness::new(None);
    let slot = h.setup_slot(1);
    let invalid = !0xf_u64;
    h.push_cmd(Trb {
        param: invalid | 1,
        control: (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (u32::from(slot) << 24),
        ..Default::default()
    });
    assert_eq!(h.next_evt().unwrap().status >> 24, CC_SUCCESS);
    h.xhci.bar_write(0, DBOFF + 4, 4, 1);
    let ev = h.next_evt().unwrap();
    assert_eq!((ev.param, ev.status >> 24), (invalid, CC_TRB_ERROR));
}

#[test]
fn invalid_guest_buffers_fail_in_and_out_without_partial_success() {
    for (dci, ring, input) in
        [(1, EP0_RING, false), (1, EP0_RING, true), (3, EP1_IN_RING, true), (4, EP2_OUT_RING, false)]
    {
        let (mut h, _) = Harness::new(None);
        let slot = h.setup_slot(1);
        h.configure_eps(slot, (1 << 3) | (1 << 4), true, true);
        let mut addr = ring;
        if dci == 1 {
            let setup = if input { [0x80, 6, 0, 1, 0, 0, 8, 0] } else { [0, 9, 1, 0, 0, 0, 8, 0] };
            Trb {
                param: u64::from_le_bytes(setup),
                status: 8,
                control: (TRB_SETUP_STAGE << 10) | (1 << 6) | 1,
            }
            .write(&h.mem, addr);
            addr += 16;
        }
        let kind = if dci == 1 { TRB_DATA_STAGE } else { TRB_NORMAL };
        Trb { param: DATA_BUF, status: 4, control: (kind << 10) | (u32::from(input) << 16) | (1 << 4) | 1 }
            .write(&h.mem, addr);
        Trb { param: u64::MAX - 1, status: 4, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }
            .write(&h.mem, addr + 16);
        if dci == 1 {
            Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1, ..Default::default() }
                .write(&h.mem, addr + 32);
        }
        h.xhci.bar_write(0, DBOFF + 4, 4, dci);
        let ev = h.next_evt().unwrap();
        assert_eq!((ev.param, ev.status >> 24), (addr + 16, CC_TRB_ERROR));
        assert!(h.next_evt().is_none());
        assert_eq!(h.mem.read_u32_le(DATA_BUF), Some(0));
        assert!(!h.xhci.has_keyboard_ready());
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod passthrough;
