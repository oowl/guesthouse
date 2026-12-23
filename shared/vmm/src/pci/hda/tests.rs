// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The controller as a guest's driver uses it: reset, the rings of commands, and a stream each way.

use super::*;
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::layout::{INTID_PCIE_INTA, RAM_BASE};

const LINE: u32 = INTID_PCIE_INTA + 1;
const COMMANDS: u64 = RAM_BASE + 0x1000;
const RESPONSES: u64 = RAM_BASE + 0x2000;
const LIST: u64 = RAM_BASE + 0x3000;
const POSITIONS: u64 = RAM_BASE + 0x4000;
const SAMPLES: u64 = RAM_BASE + 0x1_0000;
/// 10 ms at 48 kHz.
const PART: u32 = 1920;
const FIRST_OUTPUT: u64 = STREAM_REGISTERS + INPUTS as u64 * STREAM_BYTES;

#[derive(Default)]
struct Recorder {
    played: Mutex<Vec<u8>>,
    formats: Mutex<Vec<Format>>,
}

impl SoundEnd for Recorder {
    fn play(&self, format: Format, samples: &[u8]) {
        self.played.lock().unwrap().extend_from_slice(samples);
        self.formats.lock().unwrap().push(format);
    }

    fn record(&self, _: Format, samples: &mut [u8]) {
        samples.fill(0x5a);
    }
}

struct Guest {
    card: HdaPci,
    mem: Arc<GuestMemory>,
    irq: Arc<FakeIrqSink>,
    sound: Arc<Recorder>,
}

impl Guest {
    fn new(has_microphone: bool) -> Self {
        let mem = Arc::new(GuestMemory::new(4 << 20).unwrap());
        let (irq, sound) = (Arc::new(FakeIrqSink::new()), Arc::new(Recorder::default()));
        let cfg = HdaConfig { bdf: PciBdf::new(0, 5, 0), intx_intid: LINE, has_microphone };
        let card = HdaPci::new(&cfg, mem.clone(), irq.clone(), sound.clone());
        card.start_worker().unwrap();
        Self { card, mem, irq, sound }
    }

    fn read(&self, register: u64, size: usize) -> u32 {
        self.card.bar_read(0, register, size) as u32
    }

    fn write(&self, register: u64, size: usize, value: u32) {
        self.card.bar_write(0, register, size, value.into());
    }

    /// Out of reset with its rings running, by the steps Linux's driver takes.
    fn start(&self) {
        self.write(0x08, 4, 1);
        assert_eq!((self.read(0x08, 4), self.read(0x0e, 2)), (1, 1), "the codec is there");
        self.write(0x0e, 2, 1);
        assert_eq!(self.read(0x0e, 2), 0);
        self.write(0x40, 4, COMMANDS as u32);
        self.write(0x44, 4, (COMMANDS >> 32) as u32);
        self.write(0x4a, 2, 0x8000);
        assert_eq!(self.read(0x4a, 2), 0x8000);
        self.write(0x4a, 2, 0);
        assert_eq!(self.read(0x4a, 2), 0);
        self.write(0x4c, 1, 2);
        self.write(0x50, 4, RESPONSES as u32);
        self.write(0x54, 4, (RESPONSES >> 32) as u32);
        self.write(0x58, 2, 0x8000);
        self.write(0x5a, 2, 1);
        self.write(0x5c, 1, 3);
    }

    fn command(&self, command: u32) -> u32 {
        let at = (self.read(0x48, 2) + 1) & 0xff;
        self.mem.write_u32_le(COMMANDS + u64::from(at) * 4, command).unwrap();
        self.write(0x48, 2, at);
        assert_eq!(self.read(0x4a, 2), at, "it was taken");
        let place = RESPONSES + u64::from(self.read(0x58, 2)) * 8;
        self.mem.read_u32_le(place).unwrap()
    }

    /// Four parts of 10 ms each, with an interrupt after each.
    fn set_ring(&self, stream: u64, tag: u32) {
        for at in 0..4u32 {
            let entry = LIST + u64::from(at) * 16;
            self.mem.write_u64_le(entry, SAMPLES + u64::from(at * PART)).unwrap();
            self.mem.write_u64_le(entry + 8, u64::from(PART) | 1 << 32).unwrap();
        }
        self.write(stream + 0x18, 4, LIST as u32);
        self.write(stream + 0x1c, 4, (LIST >> 32) as u32);
        self.write(stream + 0x08, 4, 4 * PART);
        self.write(stream + 0x0c, 2, 3);
        self.write(stream + 0x12, 2, 0x0011);
        self.write(stream + 0x02, 1, tag << 4);
        self.write(0x20, 4, 0xc000_00ff);
    }

    fn wait_for(&self, what: &str, is_so: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !is_so() {
            assert!(Instant::now() < until, "waited for {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn pattern() -> Vec<u8> {
    (0..4 * PART).map(|at| (at / 7 % 251) as u8).collect()
}

#[test]
fn it_is_the_card_that_systems_have_a_driver_for() {
    let guest = Guest::new(false);
    assert_eq!(guest.card.config_read(0, 4), 0x293e_8086);
    assert_eq!(guest.card.config_read(8, 4), 0x0403_0003);
    let power = guest.card.config_read(0x34, 1) as u16;
    assert_eq!(guest.card.config_read(power, 1), 1);
    let msi = guest.card.config_read(power + 1, 1) as u16;
    assert_eq!(guest.card.config_read(msi, 2), 5, "MSI, and the last");
    assert_eq!((guest.read(0x00, 2), guest.read(0x02, 1), guest.read(0x03, 1)), (0x4401, 0, 1));
}

#[test]
fn commands_are_answered_in_the_ring_and_at_once() {
    let guest = Guest::new(false);
    guest.start();
    assert_eq!(guest.command(0x000f_0000), 0x1af4_0022);
    assert_eq!(guest.read(0x5d, 1), 1);
    guest.write(0x5d, 1, 1);
    assert_eq!(guest.read(0x5d, 1), 0);
    // Another codec, which there isn't.
    let before = guest.read(0x58, 2);
    guest.command(0x100f_0000);
    assert_eq!(guest.read(0x58, 2), before);
    guest.write(0x60, 4, 0x001f_0005);
    guest.write(0x68, 2, 1);
    assert_eq!((guest.read(0x68, 2), guest.read(0x64, 4)), (2, 1));
}

#[test]
fn a_stream_is_played_in_order_and_at_its_pace_with_an_interrupt_for_each_part() {
    let guest = Guest::new(false);
    guest.start();
    guest.mem.write_bytes(SAMPLES, &pattern()).unwrap();
    guest.set_ring(FIRST_OUTPUT, 1);
    guest.write(0x70, 4, POSITIONS as u32 | 1);
    guest.write(0x74, 4, (POSITIONS >> 32) as u32);
    guest.command(0x0022_0011);
    guest.command(0x0027_0610);
    guest.write(0x5d, 1, 1);
    guest.irq.take_events();

    let started = Instant::now();
    guest.write(FIRST_OUTPUT, 1, 0x06);
    let mut parts = 0;
    while parts < 10 {
        guest.wait_for("a part", || guest.read(0x24, 4) == 0x8000_0010);
        guest.write(FIRST_OUTPUT + 3, 1, 0x04);
        parts += 1;
    }
    let took = started.elapsed();
    guest.write(FIRST_OUTPUT, 1, 0);
    assert!(took >= Duration::from_millis(95), "ten parts of 10 ms in {took:?}");

    let played = guest.sound.played.lock().unwrap().clone();
    assert!(played.len() >= 10 * PART as usize, "{}", played.len());
    assert!(played.iter().eq(pattern().iter().cycle().take(played.len())), "not the ring's samples");
    let formats = guest.sound.formats.lock().unwrap();
    assert!(formats.iter().all(|format| *format == Format { channels: 2 }));
    let position = guest.read(FIRST_OUTPUT + 4, 4);
    assert_eq!(position as usize, played.len() % (4 * PART as usize));
    assert_eq!(guest.read(FIRST_OUTPUT + 0x2004, 4), position, "the second place it is read at");
    assert!(guest.mem.read_u32_le(POSITIONS + 8 * INPUTS as u64).unwrap() < 4 * PART);
    let events = guest.irq.take_events();
    let raised = events.iter().filter(|event| **event == IrqEvent::Spi { intid: LINE, level: true }).count();
    assert_eq!((raised, events.len()), (10, 20), "up and down for each");
}

#[test]
fn nothing_is_heard_of_a_stream_the_codec_does_not_have_or_while_paused() {
    let guest = Guest::new(false);
    guest.start();
    guest.set_ring(FIRST_OUTPUT, 2);
    guest.command(0x0027_0610);
    guest.write(FIRST_OUTPUT, 1, 0x02);
    let position = || guest.read(FIRST_OUTPUT + 4, 4);
    guest.wait_for("it to move", || position() != 0);
    assert!(guest.sound.played.lock().unwrap().is_empty());

    guest.card.set_paused(true);
    let stands = position();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(position(), stands);
    guest.card.set_paused(false);
    guest.wait_for("it to go on", || position() != stands);
}

#[test]
fn a_microphone_is_written_to_the_guest_only_where_there_is_one() {
    for has_microphone in [true, false] {
        let guest = Guest::new(has_microphone);
        guest.start();
        guest.mem.write_bytes(SAMPLES, &pattern()).unwrap();
        guest.set_ring(STREAM_REGISTERS, 3);
        guest.command(0x0047_0630);
        guest.write(STREAM_REGISTERS, 1, 0x06);
        guest.wait_for("a part", || guest.read(0x24, 4) & 1 != 0);
        let mut heard = vec![0; PART as usize];
        guest.mem.read_bytes(SAMPLES, &mut heard).unwrap();
        let expected = if has_microphone { 0x5a } else { 0 };
        assert!(heard.iter().all(|byte| *byte == expected), "{has_microphone}");
    }
}

#[test]
fn a_ring_that_is_not_there_stops_its_stream_and_a_reset_stops_them_all() {
    let guest = Guest::new(false);
    guest.start();
    guest.set_ring(FIRST_OUTPUT, 1);
    guest.write(FIRST_OUTPUT + 0x1c, 4, 0xffff_ffff);
    guest.write(FIRST_OUTPUT, 1, 0x02);
    guest.wait_for("the error", || guest.read(FIRST_OUTPUT + 3, 1) & 0x10 != 0);
    assert_eq!(guest.read(FIRST_OUTPUT, 1) & 2, 0);

    guest.set_ring(FIRST_OUTPUT, 1);
    guest.write(FIRST_OUTPUT, 1, 0x06);
    guest.wait_for("an interrupt", || guest.read(0x24, 4) & GLOBAL_INTERRUPT != 0);
    guest.card.reset();
    let last = guest.irq.take_events().pop();
    assert_eq!(last, Some(IrqEvent::Spi { intid: LINE, level: false }), "the line is low");
    assert_eq!((guest.read(0x08, 4), guest.read(FIRST_OUTPUT, 4)), (0, 0));
    thread::sleep(Duration::from_millis(15));
    assert!(guest.irq.take_events().is_empty());
}

#[test]
fn wall_clock_stops_while_paused_and_continues_without_jumping() {
    let guest = Guest::new(false);
    guest.start();
    guest.card.set_paused(true);
    let frozen = guest.read(0x30, 4);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(guest.read(0x30, 4), frozen, "WALCLK must not advance while paused");

    guest.card.set_paused(false);
    let resumed = guest.read(0x30, 4);
    assert!(
        resumed.wrapping_sub(frozen) < 15_000 * CLOCK_MHZ as u32,
        "WALCLK jumped across pause: frozen={frozen} resumed={resumed}"
    );
    thread::sleep(Duration::from_millis(10));
    assert_ne!(guest.read(0x30, 4), resumed, "WALCLK must advance after unpause");
}
