// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Devices of the PC at a guest that asks them and waits, with a helper that leaves transfers open: the made-up
//! devices answer, stay silent and are unplugged as the test says.

use super::super::passthrough::tell;
use super::super::ring_exec::{Transfer, process_command};
use super::*;
use kosm_bus_host::{
    UsbControlReply, UsbDeviceSpeed, UsbEvent, UsbHelperClient, UsbHelperConfig, UsbHelperServer,
    UsbHostBackend, UsbTransferReply,
};
use std::collections::VecDeque;
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

const SOON: Duration = Duration::from_secs(5);
/// Longer than the time limit a read used to have.
const SILENT: Duration = Duration::from_millis(1200);

#[derive(Debug, PartialEq, Eq)]
enum Call {
    Reset(u32),
    Control(u32),
    Transfer(u32, u8, Vec<u8>),
    Cancel(u32, u8, bool),
    Close(u32),
}

/// Writable only while there is something to tell, as usbfs is.
struct Bell(UnixStream, UnixStream);

impl Bell {
    fn silence(&self) {
        while (&self.0).write(&[0; 4096]).is_ok() {}
    }

    fn ring(&self) {
        while (&self.1).read(&mut [0; 65536]).is_ok_and(|n| n > 0) {}
    }
}

struct Devices {
    calls: mpsc::Sender<Call>,
    opened: Mutex<u32>,
    events: Mutex<VecDeque<UsbEvent>>,
    bell: Bell,
    /// What a device says as soon as it is asked.
    said: Mutex<VecDeque<UsbTransferReply>>,
    /// Holds the next reset or answer up until the test lets it go.
    held: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Devices {
    fn call(&self, call: Call) {
        // Taken first: what a test holds up once it knows of this call is the next one.
        let held = self.held.lock().unwrap().take();
        let _ = self.calls.send(call);
        if let Some(held) = held {
            let _ = held.recv_timeout(Duration::from_secs(30));
        }
    }
}

impl UsbHostBackend for Devices {
    fn open(&self, id: &str, vid: u16, _: u16) -> Result<(u32, UsbDeviceSpeed), String> {
        if id == "busy" {
            return Err("another program or virtual machine on this PC is using it.".into());
        }
        let mut opened = self.opened.lock().unwrap();
        *opened += 1;
        Ok((*opened, if vid == 3 { UsbDeviceSpeed::Super } else { UsbDeviceSpeed::Full }))
    }

    fn close(&self, handle: u32) {
        self.events.lock().unwrap().retain(|event| *event != UsbEvent::Unplugged { handle });
        let _ = self.calls.send(Call::Close(handle));
    }

    fn reset(&self, handle: u32) -> Result<(), String> {
        self.call(Call::Reset(handle));
        Ok(())
    }

    fn control(&self, handle: u32, _: [u8; 8], _: &[u8]) -> Result<UsbControlReply, String> {
        let _ = self.calls.send(Call::Control(handle));
        Ok(UsbControlReply::Pending)
    }

    fn transfer(&self, handle: u32, ep_addr: u8, out: &[u8], _: usize) -> Result<UsbTransferReply, String> {
        self.call(Call::Transfer(handle, ep_addr, out.to_vec()));
        Ok(self.said.lock().unwrap().pop_front().unwrap_or(UsbTransferReply::Pending))
    }

    fn cancel(&self, handle: u32, ep_addr: u8, keep: bool) {
        let _ = self.calls.send(Call::Cancel(handle, ep_addr, keep));
    }

    fn next_event(&self) -> Option<UsbEvent> {
        let mut events = self.events.lock().unwrap();
        // That a device is unplugged is told until it is closed.
        if let Some(event @ UsbEvent::Unplugged { .. }) = events.front() {
            return Some(event.clone());
        }
        let event = events.pop_front();
        if events.is_empty() {
            self.bell.silence();
        }
        event
    }

    fn watched(&self) -> Vec<RawFd> {
        vec![self.bell.0.as_raw_fd()]
    }
}

struct Pc {
    client: Arc<UsbHelperClient>,
    devices: Arc<Devices>,
    calls: mpsc::Receiver<Call>,
    server: Option<UsbHelperServer>,
    _dir: tempfile::TempDir,
}

impl Pc {
    fn new() -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket_path = dir.path().join("usb.sock");
        let (watched, other) = UnixStream::pair().unwrap();
        watched.set_nonblocking(true).unwrap();
        other.set_nonblocking(true).unwrap();
        let bell = Bell(watched, other);
        bell.silence();
        let (sender, calls) = mpsc::channel();
        let devices = Arc::new(Devices {
            calls: sender,
            opened: Mutex::default(),
            events: Mutex::default(),
            bell,
            said: Mutex::default(),
            held: Mutex::default(),
        });
        let config = UsbHelperConfig { socket_path: socket_path.clone(), backend: devices.clone() };
        let server = Some(UsbHelperServer::start(config).unwrap());
        let client = Arc::new(UsbHelperClient::connect(&socket_path).unwrap());
        Self { client, devices, calls, server, _dir: dir }
    }

    fn next_call(&self) -> Call {
        self.calls.recv_timeout(SOON).expect("the helper was not asked")
    }

    fn expect(&self, call: Call) {
        assert_eq!(self.next_call(), call);
    }

    fn tell(&self, event: UsbEvent) {
        self.devices.events.lock().unwrap().push_back(event);
        self.devices.bell.ring();
    }

    fn answer(&self, handle: u32, ep_addr: u8, bytes: &[u8]) {
        self.tell(UsbEvent::Done { handle, ep_addr, reply: UsbTransferReply::Data(bytes.to_vec()) });
    }

    fn attach(&self, h: &Harness, id: &str) -> Result<u8, String> {
        h.xhci.attach_passthrough(&self.client, id, 2, 2)
    }
}

/// A slot with memory of its own, a read endpoint (DCI 3) and one for writes (DCI 4).
#[derive(Clone, Copy)]
struct Slot {
    id: u8,
    base: u64,
}

impl Slot {
    const EP0: u64 = 0x1000;
    const IN: u64 = 0x1800;
    const OUT: u64 = 0x2000;
    const BUFFER: u64 = 0x3000;

    fn ring(self, h: &Harness, dci: u32) {
        h.xhci.bar_write(0, DBOFF + u64::from(self.id) * 4, 4, u64::from(dci));
    }

    /// The `n`th transfer of the endpoint's ring, with a buffer of its own.
    fn transfer(self, h: &Harness, dci: u32, n: u64) {
        let ring = if dci == 3 { Self::IN } else { Self::OUT };
        write_td(h, self.base + ring + n * 16, self.base + Self::BUFFER + n * 16);
        self.ring(h, dci);
    }

    fn got(self, h: &Harness, n: u64) -> [u8; 4] {
        let mut bytes = [0; 4];
        h.mem.read_bytes(self.base + Self::BUFFER + n * 16, &mut bytes).unwrap();
        bytes
    }

    fn command(self, h: &mut Harness, kind: u32, dci: u32, param: u64) -> u32 {
        let control = (kind << 10) | (dci << 16) | (u32::from(self.id) << 24);
        h.push_cmd(Trb { param, status: 0, control });
        let event = h.next_evt().expect("the command's end");
        assert_eq!(event.trb_type(), TRB_CMD_COMPLETION);
        event.status >> 24
    }
}

fn write_td(h: &Harness, at: u64, buffer: u64) {
    assert!(Trb { param: buffer, status: 4, control: (TRB_NORMAL << 10) | (1 << 5) | 1 }.write(&h.mem, at));
}

fn port_status(h: &Harness, port: u8) -> u32 {
    h.xhci.bar_read(0, PORT_REGS_BASE + u64::from(port - 1) * PORT_REGS_STRIDE, 4) as u32
}

/// What a guest does with a port that has a device.
fn enumerate(h: &mut Harness, port: u8) -> Slot {
    h.xhci.bar_write(
        0,
        PORT_REGS_BASE + u64::from(port - 1) * PORT_REGS_STRIDE,
        4,
        u64::from(PORTSC_PP | PORTSC_PR),
    );
    h.drain_evts();
    h.push_cmd(Trb { control: TRB_ENABLE_SLOT << 10, ..Default::default() });
    let id = h.next_evt().unwrap().slot_id();
    assert_ne!(id, 0, "no slot left");
    let slot = Slot { id, base: RAM_BASE + 0x40000 + u64::from(id) * 0x4000 };
    let (input, output) = (slot.base, slot.base + 0x800);
    h.mem.write_bytes(slot.base, &[0; 0x4000]).unwrap();
    h.mem.write_bytes(DCBAA + u64::from(id) * 8, &output.to_le_bytes()).unwrap();
    let word = |at: u64, value: u32| h.mem.write_bytes(input + at, &value.to_le_bytes()).unwrap();
    word(0x04, 3);
    word(0x24, u32::from(port) << 16);
    word(0x48, (slot.base + Slot::EP0) as u32 | 1);
    word(0x88, (slot.base + Slot::IN) as u32 | 1);
    word(0xa8, (slot.base + Slot::OUT) as u32 | 1);
    for at in [0x4c, 0x8c, 0xac] {
        word(at, (slot.base >> 32) as u32);
    }
    assert_eq!(slot.command(h, TRB_ADDRESS_DEVICE, 0, input), CC_SUCCESS);
    h.mem.write_bytes(input + 0x04, &(3u32 << 3).to_le_bytes()).unwrap();
    assert_eq!(slot.command(h, TRB_CONFIGURE_ENDPOINT, 0, input), CC_SUCCESS);
    slot
}

fn attached(pc: &Pc, h: &mut Harness, id: &str, handle: u32) -> (u8, Slot) {
    let port = pc.attach(h, id).unwrap();
    let slot = enumerate(h, port);
    pc.expect(Call::Reset(handle));
    (port, slot)
}

/// Lets the worker do what it has to, and says that none of it reached the guest.
fn quiet(h: &mut Harness, for_: Duration) {
    std::thread::sleep(for_);
    assert_eq!(h.next_evt(), None);
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + SOON;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn seven_usb2_devices_have_a_port_each_and_the_next_is_refused_with_the_reason() {
    let pc = Pc::new();
    let (h, _) = Harness::new(None);
    let ports: Vec<u8> = (1..=7).map(|n| pc.attach(&h, &format!("1:{n}")).unwrap()).collect();
    assert_eq!(ports, [4, 11, 12, 13, 14, 15, 16]);
    for port in ports {
        assert_eq!(port_status(&h, port) & (PORTSC_CCS | 0xf << PORTSC_SPEED_SHIFT), 1 | 1 << 10);
    }
    let full = pc.attach(&h, "1:8").unwrap_err();
    assert!(full.contains("all 7 USB 2 ports") && full.contains("in use"), "{full}");
    pc.expect(Call::Close(8));
    // Those of USB 3 are others.
    let fast = |id| h.xhci.attach_passthrough(&pc.client, id, 3, 3);
    assert_eq!([fast("2:1").unwrap(), fast("2:2").unwrap()], [7, 8]);
    assert!(fast("2:3").unwrap_err().contains("all 2 USB 3 ports"));
    pc.expect(Call::Close(11));

    h.xhci.detach_passthrough("1:3").unwrap();
    pc.expect(Call::Close(3));
    assert_eq!(pc.attach(&h, "1:8").unwrap(), 12);
    assert_eq!(h.xhci.usb_list().len(), 9);
}

#[test]
fn the_ports_a_guest_is_told_of_match_those_it_has() {
    for (mouse, more, ports, last_range) in [
        (false, false, 9, None),
        (true, false, 10, Some(1)),
        (false, true, 16, Some(7)),
        (true, true, 16, Some(7)),
    ] {
        assert_eq!(port_count(mouse, more), ports);
        let cap = |at| read_ext_caps(at, ports);
        assert_eq!([cap(0x08), cap(0x18)], [1 | 4 << 8, 5 | 5 << 8]);
        // The third range of ports, which the second one leads to.
        assert_eq!((cap(0x10) >> 8) & 0xff, if last_range.is_some() { 4 } else { 0 });
        assert_eq!(cap(0x28), last_range.map_or(0, |count| 10 | count << 8));
    }
    let used = PASSTHROUGH_PORTS.map(|(port, _)| port);
    for own in [PORT_HID_KEYBOARD, PORT_HID_TABLET, PORT_CAMERA, PORT_CDROM, PORT_ANSWER_DISC, PORT_USB_STICK]
    {
        assert!(!used.contains(&own), "port {own}");
    }
    assert!(!used.contains(&PORT_HID_MOUSE));
}

#[test]
fn a_refusal_of_the_helper_is_the_answer_word_for_word() {
    let pc = Pc::new();
    let (h, _) = Harness::new(None);
    let refused = pc.attach(&h, "busy").unwrap_err();
    assert_eq!(refused, "another program or virtual machine on this PC is using it.");
    assert!(h.xhci.usb_list().is_empty());
    assert_eq!(port_status(&h, 4) & PORTSC_CCS, 0);
}

#[test]
fn reads_of_silent_devices_stay_open_and_hold_up_nobody() {
    let pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (_, first) = attached(&pc, &mut h, "1:1", 1);
    let (_, second) = attached(&pc, &mut h, "1:2", 2);
    first.transfer(&h, 3, 0);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    second.transfer(&h, 3, 0);
    pc.expect(Call::Transfer(2, 0x81, vec![]));
    // Two in the ring are asked one after the other.
    second.transfer(&h, 3, 1);
    quiet(&mut h, SILENT);

    // Writes and control requests go past the reads.
    h.mem.write_bytes(first.base + Slot::BUFFER, b"ask!").unwrap();
    first.transfer(&h, 4, 0);
    pc.expect(Call::Transfer(1, 0x02, b"ask!".to_vec()));
    pc.answer(1, 0x02, &[]);
    assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
    let setup = u64::from_le_bytes([0x80, 6, 0, 1, 0, 0, 4, 0]);
    let ep0 = second.base + Slot::EP0;
    for (n, trb) in [
        Trb { param: setup, status: 8, control: (TRB_SETUP_STAGE << 10) | (1 << 6) | 1 },
        Trb { param: second.base + 0x3800, status: 4, control: (TRB_DATA_STAGE << 10) | (1 << 16) | 1 },
        Trb { param: 0, status: 0, control: (TRB_STATUS_STAGE << 10) | (1 << 5) | 1 },
    ]
    .into_iter()
    .enumerate()
    {
        trb.write(&h.mem, ep0 + n as u64 * 16);
    }
    second.ring(&h, 1);
    pc.expect(Call::Control(2));
    pc.answer(2, 0, &[18, 1, 0, 2]);
    assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
    assert_eq!(h.mem.read_u32_le(second.base + 0x3800), Some(0x0200_0112));

    pc.answer(2, 0x81, b"two.");
    let event = h.wait_evt();
    assert_eq!((event.param, event.slot_id()), (second.base + Slot::IN, second.id));
    assert_eq!(second.got(&h, 0), *b"two.");
    pc.expect(Call::Transfer(2, 0x81, vec![]));
    pc.answer(1, 0x81, b"one.");
    assert_eq!(h.wait_evt().slot_id(), first.id);
    assert_eq!(first.got(&h, 0), *b"one.");
}

#[test]
fn a_device_that_is_unplugged_frees_its_port_and_comes_back_at_another_address() {
    // Noticed with a read open, with nothing open, and by the answer to a new transfer.
    for way in 0..3 {
        let pc = Pc::new();
        let (mut h, _) = Harness::new(None);
        let (port, old) = attached(&pc, &mut h, "2:9", 1);
        match way {
            0 => {
                old.transfer(&h, 3, 0);
                pc.expect(Call::Transfer(1, 0x81, vec![]));
                pc.tell(UsbEvent::Unplugged { handle: 1 });
            }
            1 => pc.tell(UsbEvent::Unplugged { handle: 1 }),
            _ => {
                pc.devices.said.lock().unwrap().push_back(UsbTransferReply::Gone);
                old.transfer(&h, 4, 0);
                pc.expect(Call::Transfer(1, 0x02, vec![0; 4]));
            }
        }
        let event = h.wait_evt();
        assert_eq!((event.trb_type(), (event.param >> 24) as u8), (TRB_PORT_STATUS_CHANGE, port));
        assert_eq!(port_status(&h, port) & (PORTSC_CCS | PORTSC_PED | PORTSC_CSC), PORTSC_CSC);
        assert!(h.xhci.usb_list().is_empty());
        pc.expect(Call::Close(1));

        // Plugged in again before the guest has taken the old one down.
        let (again, new) = attached(&pc, &mut h, "2:10", 2);
        assert_eq!(again, port);
        assert_ne!(new.id, old.id);
        old.ring(&h, 3);
        old.ring(&h, 4);
        assert_eq!(old.command(&mut h, TRB_STOP_ENDPOINT, 3, 0), CC_SUCCESS);
        assert_eq!(old.command(&mut h, TRB_DISABLE_SLOT, 0, 0), CC_SUCCESS);
        new.transfer(&h, 3, 0);
        pc.expect(Call::Transfer(2, 0x81, vec![]));
        pc.answer(2, 0x81, b"back");
        assert_eq!(h.wait_evt().slot_id(), new.id);
        assert_eq!(new.got(&h, 0), *b"back");
        assert_eq!(h.xhci.usb_list(), ["2:10"]);
    }
}

#[test]
fn a_device_unplugged_while_it_is_attached_does_not_stay() {
    let pc = Pc::new();
    let (h, _) = Harness::new(None);
    pc.attach(&h, "1:1").unwrap();
    // The helper says so before the machine has a port for it.
    pc.tell(UsbEvent::Unplugged { handle: 2 });
    std::thread::sleep(Duration::from_millis(20));
    pc.attach(&h, "1:2").unwrap();
    pc.expect(Call::Close(2));
    assert_eq!(h.xhci.usb_list(), ["1:1"]);
}

#[test]
fn a_guest_that_stops_a_read_can_go_on_with_it_or_give_it_up() {
    let pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (_, slot) = attached(&pc, &mut h, "1:1", 1);
    slot.transfer(&h, 3, 0);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    assert_eq!(slot.command(&mut h, TRB_STOP_ENDPOINT, 3, 0), CC_SUCCESS);
    pc.expect(Call::Cancel(1, 0x81, true));
    slot.ring(&h, 3);
    pc.expect(Call::Transfer(1, 0x81, vec![]));

    assert_eq!(slot.command(&mut h, TRB_STOP_ENDPOINT, 3, 0), CC_SUCCESS);
    pc.expect(Call::Cancel(1, 0x81, true));
    // Too late: the guest has taken it back.
    pc.answer(1, 0x81, b"late");
    // This helper tells of it all the same, and must have done so before it is asked again.
    wait_until("the late answer was not taken", || pc.devices.events.lock().unwrap().is_empty());
    let next = slot.base + Slot::IN + 16;
    assert_eq!(slot.command(&mut h, TRB_SET_TR_DEQUEUE, 3, next | 1), CC_SUCCESS);
    pc.expect(Call::Cancel(1, 0x81, false));
    slot.transfer(&h, 3, 1);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    pc.answer(1, 0x81, b"next");
    let event = h.wait_evt();
    assert_eq!((event.param, event.status >> 24), (next, CC_SUCCESS));
    assert_eq!((slot.got(&h, 0), slot.got(&h, 1)), ([0; 4], *b"next"));
}

/// Stops an endpoint after the helper has told how its transfer ended, and before the worker takes note.
fn stop_as_it_ends(pc: &Pc, h: &mut Harness, slot: Slot, dci: u32, reply: UsbTransferReply) {
    let xhci = Arc::clone(&h.xhci.core);
    wait_until("it is not open", || xhci.state.lock().unwrap().worker.open_transfers().count() == 1);
    let mut st = xhci.state.lock().unwrap();
    let ep_addr = if dci == 3 { 0x81 } else { 0x02 };
    let control = (TRB_STOP_ENDPOINT << 10) | (dci << 16) | (u32::from(slot.id) << 24);
    process_command(&mut st, &h.mem, 0, Trb { control, ..Default::default() });
    assert!(!tell(&mut st, &xhci, &pc.client, Ok(UsbEvent::Done { handle: 1, ep_addr, reply })));
    drop(st);
    assert_eq!(h.next_evt().expect("the command's end").trb_type(), TRB_CMD_COMPLETION);
    pc.expect(Call::Cancel(1, ep_addr, true));
}

#[test]
fn what_a_read_got_just_as_the_guest_stopped_it_is_there_when_the_guest_goes_on() {
    let pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (_, slot) = attached(&pc, &mut h, "1:1", 1);
    let late = || UsbTransferReply::Data(b"late".to_vec());
    slot.transfer(&h, 3, 0);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    stop_as_it_ends(&pc, &mut h, slot, 3, late());
    // Stopped once more before it went on.
    assert_eq!(slot.command(&mut h, TRB_STOP_ENDPOINT, 3, 0), CC_SUCCESS);
    quiet(&mut h, Duration::from_millis(20));
    slot.ring(&h, 3);
    let event = h.wait_evt();
    assert_eq!((event.param, event.status >> 24), (slot.base + Slot::IN, CC_SUCCESS));
    assert_eq!(slot.got(&h, 0), *b"late");

    // The device is asked only for the next one, whose answer comes with the helper's own.
    let (release, held) = mpsc::channel();
    *pc.devices.held.lock().unwrap() = Some(held);
    pc.devices.said.lock().unwrap().push_back(UsbTransferReply::Data(b"kept".to_vec()));
    slot.transfer(&h, 3, 1);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    assert_eq!(slot.command(&mut h, TRB_STOP_ENDPOINT, 3, 0), CC_SUCCESS);
    release.send(()).unwrap();
    slot.ring(&h, 3);
    assert_eq!(h.wait_evt().param, slot.base + Slot::IN + 16);
    assert_eq!(slot.got(&h, 1), *b"kept");
    slot.transfer(&h, 3, 2);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
}

#[test]
fn what_a_stopped_read_got_goes_to_no_other_transfer() {
    // The guest moves on in the ring, puts another transfer in the place of the stopped one, sets the
    // endpoint up again, restarts, and has the device unplugged.
    for way in 0..5 {
        let pc = Pc::new();
        let (mut h, _) = Harness::new(None);
        let (_, slot) = attached(&pc, &mut h, "1:1", 1);
        slot.transfer(&h, 3, 0);
        pc.expect(Call::Transfer(1, 0x81, vec![]));
        stop_as_it_ends(&pc, &mut h, slot, 3, UsbTransferReply::Data(b"late".to_vec()));
        let kept = |h: &Harness| h.xhci.core.state.lock().unwrap().worker.kept_reads();
        assert_eq!(kept(&h), 1);
        let next = slot.base + Slot::IN + 16;
        match way {
            0 => {
                assert_eq!(slot.command(&mut h, TRB_SET_TR_DEQUEUE, 3, next | 1), CC_SUCCESS);
                assert_eq!(kept(&h), 0);
                pc.expect(Call::Cancel(1, 0x81, false));
                slot.transfer(&h, 3, 1);
            }
            1 => {
                write_td(&h, slot.base + Slot::IN, slot.base + Slot::BUFFER + 16);
                slot.ring(&h, 3);
            }
            2 => {
                assert_eq!(slot.command(&mut h, TRB_CONFIGURE_ENDPOINT, 0, slot.base), CC_SUCCESS);
                assert_eq!(kept(&h), 0);
                continue;
            }
            3 => {
                h.xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_HCRST));
                assert_eq!(kept(&h), 0);
                continue;
            }
            _ => {
                h.xhci.detach_passthrough("1:1").unwrap();
                assert_eq!(kept(&h), 0);
                continue;
            }
        }
        pc.expect(Call::Transfer(1, 0x81, vec![]));
        pc.answer(1, 0x81, b"next");
        assert_eq!(h.wait_evt().status >> 24, CC_SUCCESS);
        assert_eq!((slot.got(&h, 0), slot.got(&h, 1)), ([0; 4], *b"next"), "way {way}");
    }
}

#[test]
fn the_helper_forgets_a_stopped_read_before_it_gets_another_as_long() {
    // The guest makes the stopped one nothing, as Linux does, or puts another in its place.
    for nothing in [true, false] {
        let pc = Pc::new();
        let (mut h, _) = Harness::new(None);
        let (_, slot) = attached(&pc, &mut h, "1:1", 1);
        slot.transfer(&h, 3, 0);
        pc.expect(Call::Transfer(1, 0x81, vec![]));
        assert_eq!(slot.command(&mut h, TRB_STOP_ENDPOINT, 3, 0), CC_SUCCESS);
        pc.expect(Call::Cancel(1, 0x81, true));
        let first = slot.base + Slot::IN;
        if nothing {
            Trb { param: 0, status: 0, control: (TRB_NOOP << 10) | 1 }.write(&h.mem, first);
        } else {
            write_td(&h, first, slot.base + Slot::BUFFER + 16);
        }
        slot.transfer(&h, 3, 1);
        pc.expect(Call::Cancel(1, 0x81, false));
        pc.expect(Call::Transfer(1, 0x81, vec![]));
        pc.answer(1, 0x81, b"next");
        assert_eq!(h.wait_evt().param, if nothing { first + 16 } else { first });
        assert_eq!((slot.got(&h, 0), slot.got(&h, 1)), ([0; 4], *b"next"));
    }
}

#[test]
fn a_stopped_request_goes_on_only_as_itself() {
    let pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (_, slot) = attached(&pc, &mut h, "1:1", 1);
    let request = |h: &Harness, n: u64| {
        let ring = slot.base + Slot::EP0 + n * 48;
        let setup = u64::from_le_bytes([0xc1, 1, 0, 0, 0, 0, 4, 0]);
        let data = slot.base + Slot::BUFFER + n * 16;
        for (at, param, status, control) in [
            (0, setup, 8, (TRB_SETUP_STAGE << 10) | (1 << 6)),
            (16, data, 4, (TRB_DATA_STAGE << 10) | (1 << 16)),
            (32, 0, 0, (TRB_STATUS_STAGE << 10) | (1 << 5)),
        ] {
            Trb { param, status, control: control | 1 }.write(&h.mem, ring + at);
        }
        slot.ring(h, 1);
    };
    request(&h, 0);
    pc.expect(Call::Control(1));
    for _ in 0..2 {
        assert_eq!(slot.command(&mut h, TRB_STOP_ENDPOINT, 1, 0), CC_SUCCESS);
        pc.expect(Call::Cancel(1, 0, true));
        slot.ring(&h, 1);
        pc.expect(Call::Control(1));
    }
    // The same words further on in the ring are another request, as from a program that asks again.
    assert_eq!(slot.command(&mut h, TRB_STOP_ENDPOINT, 1, 0), CC_SUCCESS);
    pc.expect(Call::Cancel(1, 0, true));
    let next = slot.base + Slot::EP0 + 48;
    assert_eq!(slot.command(&mut h, TRB_SET_TR_DEQUEUE, 1, next | 1), CC_SUCCESS);
    pc.expect(Call::Cancel(1, 0, false));
    request(&h, 1);
    pc.expect(Call::Control(1));
    pc.answer(1, 0, b"next");
    assert_eq!(h.wait_evt().param, next + 32);
    assert_eq!((slot.got(&h, 0), slot.got(&h, 1)), ([0; 4], *b"next"));
}

#[test]
fn a_guest_reads_where_a_stopped_endpoint_stands() {
    let pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (_, slot) = attached(&pc, &mut h, "1:1", 1);
    let stands = |h: &Harness| {
        let mut at = [0; 8];
        h.mem.read_bytes(slot.base + 0x800 + 3 * 0x20 + 8, &mut at).unwrap();
        u64::from_le_bytes(at)
    };
    let stop = |h: &mut Harness| {
        assert_eq!(slot.command(h, TRB_STOP_ENDPOINT, 3, 0), CC_SUCCESS);
        pc.expect(Call::Cancel(1, 0x81, true));
    };
    let ring = slot.base + Slot::IN;
    slot.transfer(&h, 3, 0);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    pc.answer(1, 0x81, b"one.");
    h.wait_evt();
    slot.transfer(&h, 3, 1);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    stop(&mut h);
    assert_eq!(stands(&h), (ring + 16) | 1);

    // It goes on, and its ring starts again from the front with the other cycle.
    slot.ring(&h, 3);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    pc.answer(1, 0x81, b"two.");
    h.wait_evt();
    let again = Trb { param: slot.base + Slot::BUFFER, status: 4, control: (TRB_NORMAL << 10) | (1 << 5) };
    again.write(&h.mem, ring);
    Trb { param: ring, status: 0, control: (TRB_LINK << 10) | (1 << 1) | 1 }.write(&h.mem, ring + 32);
    slot.ring(&h, 3);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    stop(&mut h);
    assert_eq!(stands(&h), ring);

    // One that failed is behind the endpoint once the guest has reset it.
    slot.ring(&h, 3);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    pc.tell(UsbEvent::Done { handle: 1, ep_addr: 0x81, reply: UsbTransferReply::Stall });
    assert_eq!(h.wait_evt().status >> 24, CC_STALL_ERROR);
    assert_eq!(slot.command(&mut h, TRB_RESET_ENDPOINT, 3, 0), CC_SUCCESS);
    assert_eq!(stands(&h), ring + 16);
}

#[test]
fn a_write_that_ends_just_as_the_guest_stops_it_is_not_sent_again() {
    let pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (_, slot) = attached(&pc, &mut h, "1:1", 1);
    h.mem.write_bytes(slot.base + Slot::BUFFER, b"once").unwrap();
    h.mem.write_bytes(slot.base + Slot::BUFFER + 16, b"next").unwrap();
    slot.transfer(&h, 4, 0);
    pc.expect(Call::Transfer(1, 0x02, b"once".to_vec()));
    stop_as_it_ends(&pc, &mut h, slot, 4, UsbTransferReply::Data(Vec::new()));
    slot.ring(&h, 4);
    slot.transfer(&h, 4, 1);
    pc.expect(Call::Transfer(1, 0x02, b"next".to_vec()));
}

#[test]
fn a_restart_of_the_guest_takes_open_transfers_back_and_waits_for_nothing() {
    for pci in [false, true] {
        let pc = Pc::new();
        let (mut h, _) = Harness::new(None);
        let (port, slot) = attached(&pc, &mut h, "1:1", 1);
        slot.transfer(&h, 3, 0);
        slot.transfer(&h, 4, 0);
        pc.expect(Call::Transfer(1, 0x81, vec![]));
        pc.expect(Call::Transfer(1, 0x02, vec![0; 4]));
        let start = Instant::now();
        if pci {
            h.xhci.reset();
        } else {
            h.xhci.bar_write(0, OP_USBCMD, 4, u64::from(USBCMD_HCRST));
        }
        assert!(start.elapsed() < SILENT);
        // In either order, and both before the device is reset.
        let taken = [pc.next_call(), pc.next_call()];
        for ep_addr in [0x81, 0x02] {
            assert!(taken.contains(&Call::Cancel(1, ep_addr, false)), "{taken:?}");
        }
        pc.expect(Call::Reset(1));
        pc.answer(1, 0x81, b"late");
        // The device is still there for the firmware that comes next.
        assert_ne!(port_status(&h, port) & PORTSC_CCS, 0);
        assert_eq!(h.xhci.usb_list(), ["1:1"]);
        wait_until("the late answer was not taken", || pc.devices.events.lock().unwrap().is_empty());
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(slot.got(&h, 0), [0; 4]);
        assert!(h.xhci.core.state.lock().unwrap().slots.iter().all(|slot| !slot.enabled));
    }
}

#[test]
fn the_end_of_the_machine_waits_for_no_device() {
    // With a read open, and with a device whose reset doesn't end.
    for stuck in [false, true] {
        let pc = Pc::new();
        let (mut h, _) = Harness::new(None);
        let (_, slot) = attached(&pc, &mut h, "1:1", 1);
        slot.transfer(&h, 3, 0);
        pc.expect(Call::Transfer(1, 0x81, vec![]));
        let (release, held) = mpsc::channel();
        if stuck {
            *pc.devices.held.lock().unwrap() = Some(held);
            h.xhci.reset();
            pc.expect(Call::Cancel(1, 0x81, false));
            pc.expect(Call::Reset(1));
        }
        let start = Instant::now();
        drop(h);
        assert!(start.elapsed() < SOON, "stuck: {stuck}");
        drop(release);
        wait_until("the device is not closed", || matches!(pc.calls.try_recv(), Ok(Call::Close(1))));
    }
}

#[test]
fn devices_go_with_their_helper() {
    let mut pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (first, slot) = attached(&pc, &mut h, "1:1", 1);
    let (second, _) = attached(&pc, &mut h, "1:2", 2);
    slot.transfer(&h, 3, 0);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    drop(pc.server.take());
    let gone = [h.wait_evt(), h.wait_evt()].map(|event| (event.param >> 24) as u8);
    assert_eq!(gone, [first, second]);
    assert!(h.xhci.usb_list().is_empty());
    assert!(pc.attach(&h, "1:3").unwrap_err().contains("usb-helper"));
}

#[test]
fn an_open_write_is_held_once_and_counted() {
    // Its data is the helper's by then. The list of its parts still counts against what a guest may hold.
    let pc = Pc::new();
    let (mut h, _) = Harness::new(None);
    let (_, slot) = attached(&pc, &mut h, "1:1", 1);
    // Far more than the rest of what is kept of it.
    let td = Trb { param: DATA_BUF, status: 65536, control: (TRB_NORMAL << 10) | (1 << 5) | 1 };
    td.write(&h.mem, slot.base + Slot::OUT);
    slot.ring(&h, 4);
    pc.expect(Call::Transfer(1, 0x02, vec![0; 65536]));
    slot.transfer(&h, 3, 0);
    pc.expect(Call::Transfer(1, 0x81, vec![]));
    let held = || -> Vec<usize> {
        let st = h.xhci.core.state.lock().unwrap();
        st.worker.open_transfers().map(Transfer::buffered_bytes).collect()
    };
    wait_until("they are not open", || held().len() == 2);
    assert!(held().iter().all(|bytes| (1..1024).contains(bytes)), "{:?}", held());
}
