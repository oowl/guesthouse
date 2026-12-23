// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The sound card: Intel's HD Audio controller as in the ICH9, with one codec. Windows and Linux both have
//! a driver for it, so a guest has sound without one of ours.
//!
//! The controller's streams go by the host's clock on a thread that sleeps while none runs. What they carry
//! goes to a [`SoundEnd`], and this module knows nothing of the host's sound.

mod codec;
mod link;
mod stream;
#[cfg(test)]
mod tests;

use self::codec::Codec;
pub use self::codec::Format;
pub use self::link::SoundLink;
use self::stream::Stream;
use crate::mem::GuestMemory;
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PciBdf, PciDevice};
use crate::pci::msi::{MSI_CAP_SIZE, MsiState};
use crate::traits::IrqSink;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BAR_BYTES: u64 = 0x4000;
/// The upper half shows the lower one again, for a guest that maps the clock and the positions alone.
const REGISTERS: u64 = 0x2000;
const INPUTS: usize = 4;
const STREAMS: usize = 8;
/// Four streams each way, and addresses of 64 bits.
const CAPABILITIES: u32 = 0x4401;
const VERSION: u32 = 0x0100_0000;
const PAYLOADS: u32 = 0x001d_003c;
const OUTPUT_FIFO: u32 = 0xbf;
const INPUT_FIFO: u32 = 0x77;
const STREAM_REGISTERS: u64 = 0x80;
const STREAM_BYTES: u64 = 0x20;
const CLOCK_MHZ: u128 = 24;

const OUT_OF_RESET: u32 = 1;
const UNSOLICITED: u32 = 1 << 8;
/// The one codec is at address 0.
const CODEC_THERE: u16 = 1;
const RING_RUNS: u8 = 1 << 1;
const RING_INTERRUPTS: u8 = 1;
const RESPONSES_IN: u8 = 1;
const POINTER_RESET: u32 = 1 << 31;
/// Both rings have 256 entries and nothing else.
const RING_SIZE: u32 = 0x42 << 16;
const GLOBAL_INTERRUPT: u32 = 1 << 31;
const CONTROLLER_INTERRUPT: u32 = 1 << 30;

const MSI_AT: u16 = 0x60;
const POWER_AT: u16 = 0x50;
/// Leaving a low power state loses nothing.
const NO_SOFT_RESET: u16 = 1 << 3;

/// Where the guest's sound goes and its microphone comes from. Both are called with the controller locked,
/// so neither may wait.
pub trait SoundEnd: Send + Sync {
    fn play(&self, format: Format, samples: &[u8]);
    /// `samples` is silence. It stays that where there is nothing to give.
    fn record(&self, format: Format, samples: &mut [u8]);
}

pub struct HdaConfig {
    pub bdf: PciBdf,
    pub intx_intid: u32,
    pub has_microphone: bool,
}

struct State {
    /// The guest's first register: out of reset or not.
    control: u32,
    wake_enable: u16,
    codecs_changed: u16,
    interrupt_enable: u32,
    held: u32,
    since: Instant,
    commands: u64,
    command_write: u8,
    command_read: u8,
    is_command_pointer_reset: bool,
    command_control: u8,
    responses: u64,
    response_write: u8,
    response_count: u8,
    responses_waiting: u16,
    response_control: u8,
    response_status: u8,
    immediate: u32,
    immediate_answer: u32,
    has_immediate_answer: bool,
    /// Where the positions are written, with bit 0 for whether they are.
    positions: u64,
    streams: [Stream; STREAMS],
    codec: Codec,
    /// The interrupts the guest was last told of.
    told: u32,
    is_line_high: bool,
    is_paused: bool,
    paused_at: Option<Instant>,
    is_ending: bool,
}

impl State {
    fn new(has_microphone: bool) -> Self {
        Self {
            control: 0,
            wake_enable: 0,
            codecs_changed: 0,
            interrupt_enable: 0,
            held: 0,
            since: Instant::now(),
            commands: 0,
            command_write: 0,
            command_read: 0,
            is_command_pointer_reset: false,
            command_control: 0,
            responses: 0,
            response_write: 0,
            response_count: 0,
            responses_waiting: 0,
            response_control: 0,
            response_status: 0,
            immediate: 0,
            immediate_answer: 0,
            has_immediate_answer: false,
            positions: 0,
            streams: Default::default(),
            codec: Codec::new(has_microphone),
            told: 0,
            is_line_high: false,
            is_paused: false,
            paused_at: None,
            is_ending: false,
        }
    }

    /// Back to power-on, but for what the host has set and the line it still holds.
    fn reset(&mut self, has_microphone: bool) {
        let (is_line_high, is_paused, is_ending) = (self.is_line_high, self.is_paused, self.is_ending);
        let fresh = Self::new(has_microphone);
        let paused_at = is_paused.then_some(fresh.since);
        *self = Self { is_line_high, is_paused, paused_at, is_ending, ..fresh };
    }

    /// What has happened, and in the top bit whether the guest wants an interrupt for any of it.
    fn interrupts(&self) -> u32 {
        let mut found = 0;
        for (at, stream) in self.streams.iter().enumerate() {
            found |= u32::from(stream.interrupts()) << at;
        }
        let answered = self.response_status & self.response_control & RESPONSES_IN != 0;
        if answered || self.codecs_changed & self.wake_enable != 0 {
            found |= CONTROLLER_INTERRUPT;
        }
        if found & self.interrupt_enable != 0 { found | GLOBAL_INTERRUPT } else { found }
    }

    fn read(&self, register: u64, now: Instant) -> u32 {
        match register {
            0x00 => CAPABILITIES | VERSION,
            0x04 => PAYLOADS,
            0x08 => self.control,
            0x0c => u32::from(self.wake_enable) | u32::from(self.codecs_changed) << 16,
            0x20 => self.interrupt_enable,
            0x24 => self.interrupts(),
            0x30 => {
                (self.paused_at.unwrap_or(now).saturating_duration_since(self.since).as_nanos() * CLOCK_MHZ
                    / 1000) as u32
            }
            0x34 | 0x38 => self.held,
            0x40 => self.commands as u32,
            0x44 => (self.commands >> 32) as u32,
            0x48 => {
                let reset = if self.is_command_pointer_reset { POINTER_RESET } else { 0 };
                u32::from(self.command_write) | u32::from(self.command_read) << 16 | reset
            }
            0x4c => u32::from(self.command_control) | RING_SIZE,
            0x50 => self.responses as u32,
            0x54 => (self.responses >> 32) as u32,
            0x58 => u32::from(self.response_write) | u32::from(self.response_count) << 16,
            0x5c => u32::from(self.response_control) | u32::from(self.response_status) << 8 | RING_SIZE,
            0x60 => self.immediate,
            0x64 => self.immediate_answer,
            0x68 => u32::from(self.has_immediate_answer) << 1,
            0x70 => self.positions as u32,
            0x74 => (self.positions >> 32) as u32,
            _ => stream_at(register).map_or(0, |(at, register)| {
                self.streams[at].read(register, if at < INPUTS { INPUT_FIFO } else { OUTPUT_FIFO })
            }),
        }
    }
}

/// Which stream a register is of, and which of its registers.
fn stream_at(register: u64) -> Option<(usize, u64)> {
    let past = register.checked_sub(STREAM_REGISTERS)?;
    let at = (past / STREAM_BYTES) as usize;
    (at < STREAMS).then_some((at, past % STREAM_BYTES))
}

fn set_low(address: &mut u64, value: u32, mask: u32) {
    *address &= !u64::from(mask);
    *address |= u64::from(value);
}

fn set_high(address: &mut u64, value: u32, mask: u32) {
    *address &= !(u64::from(mask) << 32);
    *address |= u64::from(value) << 32;
}

struct Shared {
    intx_intid: u32,
    has_microphone: bool,
    mem: Arc<GuestMemory>,
    irq_sink: Arc<dyn IrqSink>,
    msi: MsiState,
    is_line_disabled: AtomicBool,
    sound: Arc<dyn SoundEnd>,
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Moves every stream that runs up to now, and says when to look again.
    fn step(&self, st: &mut State, now: Instant) -> Option<Duration> {
        let (playing, recording) = (st.codec.playing(), st.codec.recording());
        let mut next: Option<Duration> = None;
        let _dma = self.mem.begin_dma();
        for (at, stream) in st.streams.iter_mut().enumerate() {
            if !stream.runs() || st.is_paused || st.held & (1 << at) != 0 {
                stream.hold();
                continue;
            }
            let is_output = at >= INPUTS;
            let connected = if is_output { playing } else { recording };
            let sound = (connected == Some(stream.tag())).then_some(self.sound.as_ref());
            if let Some(wait) = stream.step(now, &self.mem, is_output, sound) {
                next = Some(next.map_or(wait, |next| next.min(wait)));
            }
            if st.positions & 1 != 0 {
                let place = (st.positions & !0x7f).saturating_add(8 * at as u64);
                let _ = self.mem.write_u32_le(place, stream.position());
            }
        }
        self.tell(st, false);
        next
    }

    /// Brings the interrupt to what has happened. `again` is for a guest that has just taken note of some of
    /// it: an MSI is sent once, so what is left needs another.
    fn tell(&self, st: &mut State, again: bool) {
        let now = st.interrupts();
        let wanted = now & GLOBAL_INTERRUPT != 0;
        let is_new = now & !st.told != 0;
        st.told = now;
        let by_message = self.msi.is_enabled();
        if by_message && wanted && (is_new || again) {
            self.msi.raise(0, self.irq_sink.as_ref());
        }
        let line = wanted && !by_message && !self.is_line_disabled.load(Ordering::Acquire);
        if line != st.is_line_high {
            st.is_line_high = line;
            let _ = self.irq_sink.set_spi(self.intx_intid, line);
        }
    }

    /// Answers the commands the guest has put in its ring.
    fn run_commands(&self, st: &mut State) {
        if st.command_control & RING_RUNS == 0 || st.response_control & RING_RUNS == 0 {
            return;
        }
        let _dma = self.mem.begin_dma();
        while st.command_read != st.command_write {
            st.command_read = st.command_read.wrapping_add(1);
            let place = st.commands.saturating_add(4 * u64::from(st.command_read));
            let Some(command) = self.mem.read_u32_le(place) else { continue };
            // Nobody is at another address, so nobody answers.
            if command >> 28 != 0 {
                continue;
            }
            let answer = st.codec.command(command);
            st.response_write = st.response_write.wrapping_add(1);
            let place = st.responses.saturating_add(8 * u64::from(st.response_write));
            let _ = self.mem.write_u64_le(place, answer.into());
            st.responses_waiting += 1;
            let enough = if st.response_count == 0 { 256 } else { u16::from(st.response_count) };
            if st.responses_waiting >= enough || st.command_read == st.command_write {
                st.responses_waiting = 0;
                st.response_status |= RESPONSES_IN;
            }
        }
    }

    /// `value` has only the bytes that `mask` says are written.
    fn write(&self, st: &mut State, register: u64, value: u32, mask: u32) {
        let merged = |old: u32| old & !mask | value;
        if register == 0x08 {
            let control = merged(st.control) & (OUT_OF_RESET | UNSOLICITED);
            if control & OUT_OF_RESET == 0 {
                st.reset(self.has_microphone);
            } else if st.control & OUT_OF_RESET == 0 {
                st.since = Instant::now();
                st.codecs_changed |= CODEC_THERE;
            }
            st.control = control;
            return;
        }
        // The rest is held still by a controller in reset.
        if st.control & OUT_OF_RESET == 0 {
            return;
        }
        match register {
            0x0c => {
                st.wake_enable = merged(st.wake_enable.into()) as u16 & CODEC_THERE;
                st.codecs_changed &= !((value >> 16) as u16);
            }
            0x20 => st.interrupt_enable = merged(st.interrupt_enable),
            0x34 | 0x38 => st.held = merged(st.held) & ((1 << STREAMS) - 1),
            0x40 => set_low(&mut st.commands, value & !0x7f, mask),
            0x44 => set_high(&mut st.commands, value, mask),
            0x48 => {
                if mask & 0xff != 0 {
                    st.command_write = value as u8;
                }
                // The guest sets this bit, sees it set, clears it, and sees it cleared.
                if mask & POINTER_RESET != 0 {
                    st.is_command_pointer_reset = value & POINTER_RESET != 0;
                    if st.is_command_pointer_reset {
                        st.command_read = 0;
                    }
                }
                self.run_commands(st);
            }
            0x4c => {
                st.command_control = merged(st.command_control.into()) as u8 & 0x3;
                self.run_commands(st);
            }
            0x50 => set_low(&mut st.responses, value & !0x7f, mask),
            0x54 => set_high(&mut st.responses, value, mask),
            0x58 => {
                if value & 0x8000 != 0 {
                    (st.response_write, st.responses_waiting) = (0, 0);
                }
                if mask & 0xff_0000 != 0 {
                    st.response_count = (value >> 16) as u8;
                }
            }
            0x5c => {
                st.response_control =
                    merged(st.response_control.into()) as u8 & (RING_RUNS | RING_INTERRUPTS | 4);
                st.response_status &= !((value >> 8) as u8);
                self.run_commands(st);
            }
            0x60 => st.immediate = merged(st.immediate),
            0x68 => {
                if value & 2 != 0 {
                    st.has_immediate_answer = false;
                }
                if value & 1 != 0 && st.immediate >> 28 == 0 {
                    st.immediate_answer = st.codec.command(st.immediate);
                    st.has_immediate_answer = true;
                }
            }
            0x70 => set_low(&mut st.positions, value & !0x7e, mask),
            0x74 => set_high(&mut st.positions, value, mask),
            _ => {
                if let Some((at, register)) = stream_at(register) {
                    st.streams[at].write(register, value, mask);
                }
            }
        }
    }

    fn run(&self) {
        let mut st = self.lock();
        while !st.is_ending {
            st = match self.step(&mut st, Instant::now()) {
                None => self.changed.wait(st).unwrap_or_else(|e| e.into_inner()),
                Some(wait) => self.changed.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0,
            };
        }
    }
}

#[derive(Default)]
struct ConfigBytes {
    interrupt_line: u8,
    traffic_class: u8,
    power: u8,
}

pub struct HdaPci {
    bdf: PciBdf,
    bars: [BarDef; 1],
    config: Mutex<ConfigBytes>,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl HdaPci {
    pub fn new(
        cfg: &HdaConfig,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
        sound: Arc<dyn SoundEnd>,
    ) -> Self {
        let shared = Arc::new(Shared {
            intx_intid: cfg.intx_intid,
            has_microphone: cfg.has_microphone,
            mem,
            irq_sink,
            msi: MsiState::new(1).with_devid(cfg.bdf.requester_id()),
            is_line_disabled: AtomicBool::new(false),
            sound,
            state: Mutex::new(State::new(cfg.has_microphone)),
            changed: Condvar::new(),
        });
        Self {
            bdf: cfg.bdf,
            bars: [BarDef { index: 0, size: BAR_BYTES, kind: BarKind::Mem32 }],
            config: Mutex::default(),
            shared,
            thread: Mutex::default(),
        }
    }

    /// Starts the thread that the streams go by. Not in [`Self::new`], as the process enters its jail with
    /// one thread only.
    pub fn start_worker(&self) -> io::Result<()> {
        let mut thread = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if thread.is_none() {
            let shared = Arc::clone(&self.shared);
            *thread = Some(thread::Builder::new().name("hda".into()).spawn(move || shared.run())?);
        }
        Ok(())
    }

    /// While the machine is paused its rings stand still, or the last of its sound would go round and round.
    pub fn set_paused(&self, is_paused: bool) {
        let mut st = self.shared.lock();
        let now = Instant::now();
        if is_paused && !st.is_paused {
            st.is_paused = true;
            st.paused_at = Some(now);
        } else if !is_paused && st.is_paused {
            if let Some(paused_at) = st.paused_at.take() {
                st.since += now.saturating_duration_since(paused_at);
            }
            st.is_paused = false;
        }
        drop(st);
        self.shared.changed.notify_all();
    }

    fn config_page(&self) -> [u8; 256] {
        let mut page = [0; 256];
        let config = self.config.lock().unwrap_or_else(|e| e.into_inner());
        let mut put = |at: usize, bytes: &[u8]| page[at..at + bytes.len()].copy_from_slice(bytes);
        put(0x00, &[0x86, 0x80, 0x3e, 0x29]);
        let has_happened = self.shared.lock().interrupts() & GLOBAL_INTERRUPT != 0;
        put(0x06, &[0x10 | u8::from(has_happened && !self.shared.msi.is_enabled()) << 3, 0]);
        // Revision 3 of a multimedia device's HD Audio.
        put(0x08, &[3, 0, 3, 4]);
        put(0x2c, &[0xf4, 0x1a, 0x00, 0x11]);
        put(0x34, &[POWER_AT as u8]);
        put(0x3c, &[config.interrupt_line, 1]);
        // HD Audio and not the older AC'97.
        put(0x40, &[1]);
        put(0x44, &[config.traffic_class]);
        put(POWER_AT.into(), &[1, MSI_AT as u8, 2, 0, config.power | NO_SOFT_RESET as u8, 0]);
        for at in (0..MSI_CAP_SIZE).step_by(4) {
            let word = self.shared.msi.cap_read(at, 4, 0) as u32;
            put((MSI_AT + at).into(), &word.to_le_bytes());
        }
        page
    }

    fn read_word(&self, register: u64) -> u32 {
        let mut st = self.shared.lock();
        let now = Instant::now();
        // A guest that asks for a position wants it as of now.
        if stream_at(register).is_some_and(|(_, register)| register == 0x04) {
            self.shared.step(&mut st, now);
        }
        st.read(register, now)
    }

    fn write_word(&self, register: u64, value: u32, mask: u32) {
        let mut st = self.shared.lock();
        self.shared.write(&mut st, register, value & mask, mask);
        self.shared.tell(&mut st, true);
        drop(st);
        self.shared.changed.notify_all();
    }
}

impl Drop for HdaPci {
    fn drop(&mut self) {
        self.shared.lock().is_ending = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

impl PciDevice for HdaPci {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        if offset >= 256 { 0 } else { crate::pci::read_le_bytes(&self.config_page(), offset.into(), size) }
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if (MSI_AT..MSI_AT + MSI_CAP_SIZE).contains(&offset) {
            self.shared.msi.cap_write(offset - MSI_AT, size, val, self.shared.irq_sink.as_ref());
            self.shared.tell(&mut self.shared.lock(), false);
            return;
        }
        let mut config = self.config.lock().unwrap_or_else(|e| e.into_inner());
        for (at, byte) in (offset..).zip(val.to_le_bytes()).take(size.min(4)) {
            match at {
                0x3c => config.interrupt_line = byte,
                0x44 => config.traffic_class = byte,
                0x54 => config.power = byte & 3,
                _ => {}
            }
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if bar != 0 || offset >= BAR_BYTES {
            return 0;
        }
        let register = offset % REGISTERS;
        let mut word = u64::from(self.read_word(register & !3));
        if size == 8 {
            word |= u64::from(self.read_word((register & !3) + 4)) << 32;
        }
        let kept = if size >= 8 { u64::MAX } else { (1 << (8 * size)) - 1 };
        (word >> (8 * (register & 3))) & kept
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        if bar != 0 || offset >= BAR_BYTES {
            return;
        }
        let register = offset % REGISTERS;
        if size == 8 {
            self.write_word(register & !3, val as u32, u32::MAX);
            self.write_word((register & !3) + 4, (val >> 32) as u32, u32::MAX);
            return;
        }
        let shift = 8 * (register & 3) as u32;
        let mask = if size >= 4 { u32::MAX } else { (1 << (8 * size as u32)) - 1 };
        self.write_word(register & !3, (val as u32) << shift, mask << shift);
    }

    fn on_command_changed(&self, command: u16) {
        self.shared.is_line_disabled.store(command & PCI_COMMAND_INTX_DISABLE != 0, Ordering::Release);
        self.shared.tell(&mut self.shared.lock(), false);
    }

    /// Nothing reaches guest memory after this: the streams move only with the state locked.
    fn reset(&self) {
        self.shared.msi.reset();
        self.shared.is_line_disabled.store(false, Ordering::Release);
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = ConfigBytes::default();
        let mut st = self.shared.lock();
        st.reset(self.shared.has_microphone);
        self.shared.tell(&mut st, false);
    }
}
