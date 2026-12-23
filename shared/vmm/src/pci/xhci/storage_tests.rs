// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for xHCI USB 3.0 BOT mass-storage devices (distinct CD-ROM serials,
//! BOT class request validation, and removable read-write USB stick on port 9).

use std::io::Write;
use std::sync::Arc;

use super::device::{ControlResult, SetupPacket, TransferResult, UsbDevice};
use super::regs::*;
use super::storage::UsbMassStorageCdrom;
use super::tests::{CMD_RING, DATA_BUF, DCBAA, DEV_CTX_1, EP0_RING, ERST, EVT_RING, Harness, IN_CTX_1};
use super::trb::Trb;
use super::usb_stick::{USB_STICK_SERIAL, UsbMassStorageStick};
use super::{XhciConfig, XhciPci};
use crate::gic::FakeIrqSink;
use crate::mem::GuestMemory;
use crate::pci::bus::{PciBdf, PciDevice};

fn decode_utf16_str(desc: &[u8]) -> String {
    assert_eq!(desc[1], 0x03);
    let units: Vec<u16> =
        desc[2..desc[0] as usize].as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
    String::from_utf16(&units).unwrap()
}

fn build_cbw(tag: u32, data_len: u32, flags: u8, cdb: &[u8]) -> [u8; 31] {
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4..8].copy_from_slice(&tag.to_le_bytes());
    cbw[8..12].copy_from_slice(&data_len.to_le_bytes());
    cbw[12] = flags;
    cbw[14] = cdb.len() as u8;
    cbw[15..15 + cdb.len()].copy_from_slice(cdb);
    cbw
}

fn read_in_and_csw(dev: &mut UsbMassStorageStick, expected_tag: u32) -> (Vec<u8>, u32, u8) {
    let mut data = Vec::new();
    loop {
        match dev.handle_transfer(0x81, &[], 512) {
            TransferResult::Complete(chunk) => {
                if chunk.len() == 13 && chunk[0..4] == 0x5342_5355u32.to_le_bytes() {
                    assert_eq!(u32::from_le_bytes(chunk[4..8].try_into().unwrap()), expected_tag);
                    let residue = u32::from_le_bytes(chunk[8..12].try_into().unwrap());
                    return (data, residue, chunk[12]);
                }
                data.extend_from_slice(&chunk);
            }
            other => panic!("unexpected IN transfer result: {other:?}"),
        }
    }
}

#[test]
fn cdrom_and_answer_disc_report_distinct_usb_serials_and_check_bot_requests() {
    let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let mut cd = tempfile::NamedTempFile::new().unwrap();
    cd.write_all(&vec![0u8; 2048]).unwrap();
    cd.flush().unwrap();
    let mut ad = tempfile::NamedTempFile::new().unwrap();
    ad.write_all(&vec![0u8; 2048]).unwrap();
    ad.flush().unwrap();

    let cfg = XhciConfig {
        bdf: PciBdf::new(0, 6, 0),
        intx_intid: 35,
        cdrom: Some(cd.path().to_path_buf()),
        answer_disc: Some(ad.path().to_path_buf()),
        usb_stick: None,
        relative_mouse: false,
    };
    let xhci = XhciPci::new(cfg, Arc::clone(&mem), irq).unwrap();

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

    let mut h = Harness { xhci, mem, irq: Arc::new(FakeIrqSink::new()), cmd_off: 0, evt_off: 0 };
    // Connected USB 2.0 ports start in Polling state with CSC=1, PED=0.
    let p1 = h.xhci.bar_read(0, PORT_REGS_BASE, 4) as u32;
    assert_eq!(p1 & PORTSC_PLS_MASK, PORTSC_PLS_POLLING);
    assert_ne!(p1 & PORTSC_CSC, 0);
    assert_eq!(p1 & PORTSC_PED, 0);

    // Port 5 (--cdrom) and Port 6 (--answer-disc) must have distinct USB serial strings.
    let slot_cd = h.setup_slot(PORT_CDROM as u8);
    let ser_cd_desc = h.send_ep0_in(slot_cd, [0x80, 0x06, 0x03, 0x03, 0x09, 0x04, 64, 0x00], 64);
    assert_eq!(decode_utf16_str(&ser_cd_desc), "GH-USBCD-1");

    // Reset port 6 directly via Harness helpers with slot 2.
    h.drain_evts();
    let p6_off = PORT_REGS_BASE + u64::from(PORT_ANSWER_DISC as u32 - 1) * PORT_REGS_STRIDE;
    h.xhci.bar_write(0, p6_off, 4, u64::from(PORTSC_PP | PORTSC_WPR));
    let p6 = h.xhci.bar_read(0, p6_off, 4) as u32;
    // WPR preserves un-cleared CSC and asserts both WRC and PRC.
    assert_ne!(p6 & PORTSC_CSC, 0);
    assert_ne!(p6 & PORTSC_WRC, 0);
    assert_ne!(p6 & PORTSC_PRC, 0);
    h.drain_evts();

    h.push_cmd(Trb { control: TRB_ENABLE_SLOT << 10, ..Default::default() });
    let ev = h.next_evt().expect("enable slot 2 evt");
    let slot_ad = ev.slot_id();
    assert_eq!(slot_ad, 2);

    let dev_ctx_2 = DEV_CTX_1 + 0x800;
    let ep0_ring_2 = EP0_RING + 0x800;
    h.mem.write_bytes(DCBAA + u64::from(slot_ad) * 8, &dev_ctx_2.to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1, &[0u8; 0x400]).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x04, &0x03u32.to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x24, &(u32::from(PORT_ANSWER_DISC as u8) << 16).to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x44, &(512u32 << 16).to_le_bytes()).unwrap();
    h.mem.write_bytes(IN_CTX_1 + 0x48, &(ep0_ring_2 | 1).to_le_bytes()).unwrap();
    // Address Device with BSR=1 keeps USB Device Address == 0 and Slot State == Default.
    h.push_cmd(Trb {
        param: IN_CTX_1,
        control: (TRB_ADDRESS_DEVICE << 10) | (1 << 9) | (u32::from(slot_ad) << 24),
        ..Default::default()
    });
    let ev_bsr = h.next_evt().expect("bsr address device evt");
    assert_eq!((ev_bsr.status >> 24) & 0xff, CC_SUCCESS);
    let mut dw3_buf = [0u8; 4];
    h.mem.read_bytes(dev_ctx_2 + 0x0c, &mut dw3_buf).unwrap();
    let dw3_bsr = u32::from_le_bytes(dw3_buf);
    assert_eq!(dw3_bsr >> 27, SLOT_STATE_DEFAULT);
    assert_eq!(dw3_bsr & 0xff, 0);

    // Address Device with BSR=0 sets Slot State == Addressed and USB Device Address == slot_id.
    h.push_cmd(Trb {
        param: IN_CTX_1,
        control: (TRB_ADDRESS_DEVICE << 10) | (u32::from(slot_ad) << 24),
        ..Default::default()
    });
    let ev_addr = h.next_evt().expect("address device evt");
    assert_eq!((ev_addr.status >> 24) & 0xff, CC_SUCCESS);
    h.mem.read_bytes(dev_ctx_2 + 0x0c, &mut dw3_buf).unwrap();
    let dw3_addr = u32::from_le_bytes(dw3_buf);
    assert_eq!(dw3_addr >> 27, SLOT_STATE_ADDRESSED);
    assert_eq!(dw3_addr & 0xff, u32::from(slot_ad));

    // Read iSerialNumber (index 3) from Port 6 (--answer-disc).
    let setup = [0x80u8, 0x06, 0x03, 0x03, 0x09, 0x04, 64, 0x00];
    h.mem.write_bytes(DATA_BUF, &[0u8; 64]).unwrap();
    Trb { param: u64::from_le_bytes(setup), status: 8, control: (TRB_SETUP_STAGE << 10) | (1 << 6) | 1 }
        .write(&h.mem, ep0_ring_2);
    Trb { param: DATA_BUF, status: 64, control: (TRB_DATA_STAGE << 10) | (1 << 16) | 1 }
        .write(&h.mem, ep0_ring_2 + 16);
    Trb { control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1, ..Default::default() }
        .write(&h.mem, ep0_ring_2 + 32);
    h.xhci.bar_write(0, DBOFF + u64::from(slot_ad) * 4, 4, 1);
    let ser_ev = h.next_evt().expect("answer disc serial evt");
    assert_eq!((ser_ev.status >> 24) & 0xff, CC_SUCCESS);
    let mut ser_ad_desc = [0u8; 64];
    h.mem.read_bytes(DATA_BUF, &mut ser_ad_desc).unwrap();
    assert_eq!(decode_utf16_str(&ser_ad_desc), "GH-USBCD-2");

    // Reset Device updates Output Device Context Slot State to Default and clears address.
    h.push_cmd(Trb { control: (TRB_RESET_DEVICE << 10) | (u32::from(slot_ad) << 24), ..Default::default() });
    let rst_ev = h.next_evt().expect("reset device evt");
    assert_eq!((rst_ev.status >> 24) & 0xff, CC_SUCCESS);
    h.mem.read_bytes(dev_ctx_2 + 0x0c, &mut dw3_buf).unwrap();
    assert_eq!(u32::from_le_bytes(dw3_buf), SLOT_STATE_DEFAULT << 27);
    let mut dw0_buf = [0u8; 4];
    h.mem.read_bytes(dev_ctx_2, &mut dw0_buf).unwrap();
    assert_eq!(u32::from_le_bytes(dw0_buf) >> 27, 1);

    // BOT class requests validate bmRequestType and wIndex/wValue/wLength.
    let mut dev = UsbMassStorageCdrom::new(1, None, Arc::new(std::sync::atomic::AtomicU64::new(0)));
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0xa1, 0xfe, 0, 0, 0, 0, 1, 0]), &[]),
        ControlResult::DataIn(vec![0])
    );
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0x21, 0xfe, 0, 0, 0, 0, 1, 0]), &[]),
        ControlResult::Stall
    );
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0x21, 0xff, 0, 0, 0, 0, 0, 0]), &[]),
        ControlResult::Ack
    );
    assert_eq!(
        dev.handle_control(SetupPacket::from_bytes([0x21, 0xff, 0, 0, 1, 0, 0, 0]), &[]),
        ControlResult::Stall
    );
}

#[test]
fn usb_stick_enumerates_on_port_9_and_persists_multipacket_write_and_sense() {
    // Short file (< 512 B) and directory fail cleanly without panicking.
    let dir = tempfile::tempdir().unwrap();
    let short_path = dir.path().join("short.img");
    std::fs::write(&short_path, [0u8; 100]).unwrap();
    assert!(UsbMassStorageStick::open(&short_path).is_err());
    assert!(UsbMassStorageStick::open(dir.path()).is_err());

    // Direct device tests on a 16-sector (8192-byte) backing image.
    let stick_path = dir.path().join("stick.img");
    std::fs::write(&stick_path, vec![0u8; 16 * 512]).unwrap();
    let mut stick = UsbMassStorageStick::open(&stick_path).unwrap();

    // Descriptors: PID 0x0004, bMaxPacketSize0=9, serial GH-USBSTICK-1, BOT class validation.
    let ControlResult::DataIn(dev_desc) =
        stick.handle_control(SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0, 0, 18, 0]), &[])
    else {
        panic!("expected device descriptor");
    };
    assert_eq!((dev_desc[3], dev_desc[7]), (0x03, 9));
    assert_eq!(&dev_desc[8..12], &[0x27, 0x06, 0x04, 0x00]);
    let ControlResult::DataIn(ser_desc) =
        stick.handle_control(SetupPacket::from_bytes([0x80, 0x06, 0x03, 0x03, 0x09, 0x04, 64, 0]), &[])
    else {
        panic!("expected serial descriptor");
    };
    assert_eq!(decode_utf16_str(&ser_desc), USB_STICK_SERIAL);
    assert_eq!(
        stick.handle_control(SetupPacket::from_bytes([0xa1, 0xfe, 0, 0, 0, 0, 1, 0]), &[]),
        ControlResult::DataIn(vec![0])
    );
    assert_eq!(
        stick.handle_control(SetupPacket::from_bytes([0x21, 0xfe, 0, 0, 0, 0, 1, 0]), &[]),
        ControlResult::Stall
    );
    assert_eq!(
        stick.handle_control(SetupPacket::from_bytes([0x21, 0xff, 0, 0, 0, 0, 0, 0]), &[]),
        ControlResult::Ack
    );
    assert_eq!(
        stick.handle_control(SetupPacket::from_bytes([0x21, 0xff, 0, 0, 0, 0, 1, 0]), &[]),
        ControlResult::Stall
    );

    // INQUIRY standard: peripheral type 0x00 (direct-access), RMB = 1 (byte[1] = 0x80).
    let cbw = build_cbw(1, 36, 0x80, &[0x12, 0x00, 0x00, 0x00, 36, 0x00]);
    assert_eq!(stick.handle_transfer(0x02, &cbw, 0), TransferResult::Complete(Vec::new()));
    let (inq, res, st) = read_in_and_csw(&mut stick, 1);
    assert_eq!((res, st, inq.len(), inq[0], inq[1]), (0, 0, 36, 0x00, 0x80));

    // INQUIRY EVPD 0x80 returns GH-USBSTICK-1.
    let cbw = build_cbw(2, 64, 0x80, &[0x12, 0x01, 0x80, 0x00, 64, 0x00]);
    assert_eq!(stick.handle_transfer(0x02, &cbw, 0), TransferResult::Complete(Vec::new()));
    let (vpd80, _, st) = read_in_and_csw(&mut stick, 2);
    assert_eq!(st, 0);
    assert_eq!(&vpd80[0..4], &[0x00, 0x80, 0x00, USB_STICK_SERIAL.len() as u8]);
    assert_eq!(&vpd80[4..], USB_STICK_SERIAL.as_bytes());

    // MODE SENSE(6) / (10) report writable (WP = 0), REPORT LUNS reports 1 LUN.
    let cbw = build_cbw(3, 4, 0x80, &[0x1a, 0x00, 0x3f, 0x00, 4, 0x00]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (ms6, _, st) = read_in_and_csw(&mut stick, 3);
    assert_eq!((st, ms6[2] & 0x80), (0, 0));

    let cbw = build_cbw(4, 8, 0x80, &[0x5a, 0x00, 0x3f, 0x00, 0x00, 0x00, 0x00, 0x00, 8, 0x00]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (ms10, _, st) = read_in_and_csw(&mut stick, 4);
    assert_eq!((st, ms10[3] & 0x80), (0, 0));

    let cbw = build_cbw(5, 16, 0x80, &[0xa0, 0, 0, 0, 0, 0, 0, 0, 0, 16, 0, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (luns, _, st) = read_in_and_csw(&mut stick, 5);
    assert_eq!((st, u32::from_be_bytes(luns[0..4].try_into().unwrap())), (0, 8));

    // READ CAPACITY(10) and READ CAPACITY(16).
    let cbw = build_cbw(6, 8, 0x80, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (cap10, _, st) = read_in_and_csw(&mut stick, 6);
    assert_eq!(st, 0);
    assert_eq!(u32::from_be_bytes(cap10[0..4].try_into().unwrap()), 15);
    assert_eq!(u32::from_be_bytes(cap10[4..8].try_into().unwrap()), 512);

    let cbw = build_cbw(7, 32, 0x80, &[0x9e, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (cap16, _, st) = read_in_and_csw(&mut stick, 7);
    assert_eq!(st, 0);
    assert_eq!(u64::from_be_bytes(cap16[0..8].try_into().unwrap()), 15);
    assert_eq!(u32::from_be_bytes(cap16[8..12].try_into().unwrap()), 512);

    // Multi-packet WRITE(10) at LBA 2 (2 sectors = 1024 B), starting with a 31-byte "USBC" chunk
    // to verify Data-Out state does not confuse payload bytes with a CBW.
    let mut payload = vec![0xabu8; 1024];
    payload[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    payload[4..14].copy_from_slice(b"GHSTAT.TXT");
    payload[1014..1024].copy_from_slice(b"STICK_END!");

    let cbw = build_cbw(8, 1024, 0x00, &[0x2a, 0, 0, 0, 0, 2, 0, 0, 2, 0]);
    assert_eq!(stick.handle_transfer(0x02, &cbw, 0), TransferResult::Complete(Vec::new()));
    assert_eq!(stick.handle_transfer(0x02, &payload[..31], 0), TransferResult::Complete(Vec::new()));
    assert_eq!(stick.handle_transfer(0x02, &payload[31..512], 0), TransferResult::Complete(Vec::new()));
    assert_eq!(stick.handle_transfer(0x02, &payload[512..], 0), TransferResult::Complete(Vec::new()));
    let (_, res, st) = read_in_and_csw(&mut stick, 8);
    assert_eq!((res, st), (0, 0));

    // SYNCHRONIZE CACHE(10) persists bytes on disk.
    let cbw = build_cbw(9, 0, 0x00, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (_, _, st) = read_in_and_csw(&mut stick, 9);
    assert_eq!(st, 0);

    // WRITE(10) with FUA=1 (cdb[1] = 0x08) flushes directly to disk before completing CSW.
    let fua_payload = vec![0x5au8; 512];
    let cbw = build_cbw(17, 512, 0x00, &[0x2a, 0x08, 0, 0, 0, 4, 0, 0, 1, 0]);
    assert_eq!(stick.handle_transfer(0x02, &cbw, 0), TransferResult::Complete(Vec::new()));
    assert_eq!(stick.handle_transfer(0x02, &fua_payload, 0), TransferResult::Complete(Vec::new()));
    let (_, res, st) = read_in_and_csw(&mut stick, 17);
    assert_eq!((res, st), (0, 0));
    assert_eq!(&std::fs::read(&stick_path).unwrap()[4 * 512..5 * 512], fua_payload.as_slice());
    drop(stick);

    let on_disk = std::fs::read(&stick_path).unwrap();
    assert_eq!(&on_disk[1024..2048], payload.as_slice());

    // Reopen and verify READ(10) round-trip + out-of-range LBA + REQUEST SENSE clearing.
    let mut stick = UsbMassStorageStick::open(&stick_path).unwrap();
    let cbw = build_cbw(10, 1024, 0x80, &[0x28, 0, 0, 0, 0, 2, 0, 0, 2, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (readback, res, st) = read_in_and_csw(&mut stick, 10);
    assert_eq!((res, st), (0, 0));
    assert_eq!(readback, payload);

    // Out-of-range LBA 16 -> CHECK CONDITION (0x01) + ZLP before CSW + ILLEGAL REQUEST / 0x21.
    let cbw = build_cbw(11, 512, 0x80, &[0x28, 0, 0, 0, 0, 16, 0, 0, 1, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    assert_eq!(stick.handle_transfer(0x81, &[], 512), TransferResult::Complete(Vec::new()));
    let (_, res, st) = read_in_and_csw(&mut stick, 11);
    assert_eq!((res, st), (512, 0x01));

    let cbw = build_cbw(12, 18, 0x80, &[0x03, 0, 0, 0, 18, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (sense, _, st) = read_in_and_csw(&mut stick, 12);
    assert_eq!((st, sense[0], sense[2], sense[12], sense[13]), (0, 0x70, 0x05, 0x21, 0x00));

    // Subsequent REQUEST SENSE is cleared back to NO SENSE.
    let cbw = build_cbw(13, 18, 0x80, &[0x03, 0, 0, 0, 18, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (sense2, _, st) = read_in_and_csw(&mut stick, 13);
    assert_eq!((st, sense2[2], sense2[12]), (0, 0x00, 0x00));

    // Unknown opcode returns CHECK CONDITION with ILLEGAL REQUEST / INVALID COMMAND (0x05/0x20/0x00).
    let cbw = build_cbw(14, 0, 0x00, &[0xff, 0, 0, 0, 0, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (_, _, st) = read_in_and_csw(&mut stick, 14);
    assert_eq!(st, 0x01);
    let cbw = build_cbw(15, 18, 0x80, &[0x03, 0, 0, 0, 18, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    let (sense3, _, st) = read_in_and_csw(&mut stick, 15);
    assert_eq!((st, sense3[2], sense3[12], sense3[13]), (0, 0x05, 0x20, 0x00));

    // Overflowing Data-Out chunk aborts WRITE(10) with BOT phase error without modifying backing file.
    let cbw = build_cbw(16, 512, 0x00, &[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
    stick.handle_transfer(0x02, &cbw, 0);
    stick.handle_transfer(0x02, &[0xeeu8; 513], 0);
    let (_, res, st) = read_in_and_csw(&mut stick, 16);
    assert_eq!((res, st), (512, 0x02));
    assert_eq!(&std::fs::read(&stick_path).unwrap()[0..512], &[0u8; 512][..]);

    // Full XhciPci enumeration: cdrom (5), answer_disc (6), and usb_stick (9) with 9 ports total.
    let mut cd = tempfile::NamedTempFile::new().unwrap();
    cd.write_all(&vec![0u8; 2048]).unwrap();
    cd.flush().unwrap();
    let mut ad = tempfile::NamedTempFile::new().unwrap();
    ad.write_all(&vec![0u8; 2048]).unwrap();
    ad.flush().unwrap();

    let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let xhci = XhciPci::new(
        XhciConfig {
            bdf: PciBdf::new(0, 6, 0),
            intx_intid: 35,
            cdrom: Some(cd.path().to_path_buf()),
            answer_disc: Some(ad.path().to_path_buf()),
            usb_stick: Some(stick_path),
            relative_mouse: false,
        },
        Arc::clone(&mem),
        irq,
    )
    .unwrap();
    assert_eq!((xhci.bar_read(0, CAP_HCSPARAMS1, 4) >> 24) & 0xff, port_count(false, MORE_USB2_PORTS) as u64);
    assert_eq!(xhci.bar_read(0, XECP_OFFSET + 0x18, 4) as u32, 5 | (5 << 8));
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

    let mut h = Harness { xhci, mem, irq: Arc::new(FakeIrqSink::new()), cmd_off: 0, evt_off: 0 };
    let boot_evts = h.drain_evts();
    let ports: Vec<u8> = boot_evts.iter().map(|e| ((e.param >> 24) & 0xff) as u8).collect();
    assert_eq!(ports, vec![1, 2, 5, 6, 9]);

    let slot_stick = h.setup_slot(PORT_USB_STICK as u8);
    let ser_stick_desc = h.send_ep0_in(slot_stick, [0x80, 0x06, 0x03, 0x03, 0x09, 0x04, 64, 0x00], 64);
    assert_eq!(decode_utf16_str(&ser_stick_desc), USB_STICK_SERIAL);
}
