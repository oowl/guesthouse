// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A stream of the HD Audio controller: a ring of buffers in guest memory that moves at the pace of the
//! samples' rate, by the host's clock.

use super::SoundEnd;
use super::codec::Format;
use crate::mem::GuestMemory;
use std::time::{Duration, Instant};

const RESET: u32 = 1;
const RUN: u32 = 1 << 1;
const INTERRUPT_ON_COMPLETION: u32 = 1 << 2;
const CONTROL_BITS: u32 = 0x00ff_ffff;

const COMPLETED: u8 = 1 << 2;
const DESCRIPTOR_ERROR: u8 = 1 << 4;
const STATUS_BITS: u8 = 0x1c;
const FIFO_READY: u8 = 1 << 5;

const ENTRY_BYTES: u64 = 16;
/// As much as goes to the [`SoundEnd`] or comes from it at once.
pub(super) const CHUNK: usize = 4096;
/// The guest sees its place in the ring move at least this often.
const LONGEST_STEP: Duration = Duration::from_millis(5);
const SHORTEST_STEP: Duration = Duration::from_millis(1);
/// More than this behind, the host was busy or asleep. What was missed is left out, not hurried through.
const MOST_BEHIND: Duration = Duration::from_millis(200);
/// How late the guest may hear of an entry's end, as a part of the entry. It fills that entry again while
/// the next one plays, so after a longer delay the next one starts only now.
const MOST_LATE: u64 = 4;

struct Entry {
    address: u64,
    length: u32,
    interrupts: bool,
}

#[derive(Default)]
pub(super) struct Stream {
    control: u32,
    status: u8,
    position: u32,
    ring_bytes: u32,
    last_entry: u8,
    format: u16,
    list: u64,
    /// The entry it is at, and how far into it.
    entry: u8,
    offset: u32,
    /// Since when it runs, and what it has moved since.
    clock: Option<(Instant, u64)>,
}

impl Stream {
    pub(super) fn runs(&self) -> bool {
        self.control & (RUN | RESET) == RUN && self.ring_bytes != 0
    }

    /// The number the codec's converters know it by.
    pub(super) fn tag(&self) -> u8 {
        (self.control >> 20) as u8 & 0xf
    }

    pub(super) fn position(&self) -> u32 {
        self.position
    }

    pub(super) fn interrupts(&self) -> bool {
        self.status & COMPLETED != 0 && self.control & INTERRUPT_ON_COMPLETION != 0
    }

    /// Held still, as by a pause: the time until it goes on doesn't count.
    pub(super) fn hold(&mut self) {
        self.clock = None;
    }

    pub(super) fn read(&self, register: u64, fifo: u32) -> u32 {
        match register {
            0x00 => {
                let ready = if self.runs() { FIFO_READY } else { 0 };
                self.control | u32::from(self.status | ready) << 24
            }
            0x04 => self.position,
            0x08 => self.ring_bytes,
            0x0c => self.last_entry.into(),
            0x10 => fifo | u32::from(self.format) << 16,
            0x18 => self.list as u32,
            0x1c => (self.list >> 32) as u32,
            _ => 0,
        }
    }

    /// `value` has only the bytes that `mask` says are written.
    pub(super) fn write(&mut self, register: u64, value: u32, mask: u32) {
        let merged = |old: u32| old & !mask | value;
        match register {
            0x00 => {
                self.status &= !((value >> 24) as u8 & STATUS_BITS);
                self.set_control(merged(self.control) & CONTROL_BITS);
            }
            0x08 => self.ring_bytes = merged(self.ring_bytes),
            0x0c => self.last_entry = merged(self.last_entry.into()) as u8,
            0x10 => self.format = (merged(u32::from(self.format) << 16) >> 16) as u16,
            0x18 => self.list = self.list & !0xffff_ffff | u64::from(merged(self.list as u32) & !0x7f),
            0x1c => {
                let high = merged((self.list >> 32) as u32);
                self.list = u64::from(high) << 32 | self.list & 0xffff_ffff;
            }
            _ => {}
        }
    }

    fn set_control(&mut self, control: u32) {
        if control & RESET != 0 {
            *self = Self { control: RESET, ..Self::default() };
            return;
        }
        if (self.control ^ control) & RUN != 0 {
            self.clock = None;
        }
        self.control = if self.control & RESET != 0 { 0 } else { control };
    }

    fn entry(&self, mem: &GuestMemory) -> Option<Entry> {
        let mut bytes = [0; ENTRY_BYTES as usize];
        mem.read_bytes(self.list.checked_add(u64::from(self.entry) * ENTRY_BYTES)?, &mut bytes)?;
        let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let entry = Entry {
            address: u64::from(word(4)) << 32 | u64::from(word(0)),
            length: word(8),
            interrupts: word(12) & 1 != 0,
        };
        (entry.length != 0).then_some(entry)
    }

    /// Moves what is due by now, to `sound` or from it if the codec has this stream connected, and says when
    /// to look again. The caller has a DMA guard.
    pub(super) fn step(
        &mut self,
        now: Instant,
        mem: &GuestMemory,
        is_output: bool,
        sound: Option<&dyn SoundEnd>,
    ) -> Option<Duration> {
        // A format the codec never offered still moves, and nothing of it is heard.
        let known = Format::of(self.format);
        let sound = sound.filter(|_| known.is_some());
        let format = known.unwrap_or(Format { channels: 2 });
        let pace = format.bytes_per_second();
        let bytes_in = |time: Duration| {
            let bytes = (time.as_nanos() * u128::from(pace) / 1_000_000_000) as u64;
            bytes - bytes % u64::from(format.frame_bytes())
        };

        let (since, moved) = *self.clock.get_or_insert((now, 0));
        let total = bytes_in(now.saturating_duration_since(since));
        let mut due = total.saturating_sub(moved);
        self.clock = Some((since, total.max(moved)));
        if due > bytes_in(MOST_BEHIND) {
            due = bytes_in(MOST_BEHIND);
            self.clock = Some((now, 0));
        }

        let mut buffer = [0; CHUNK];
        loop {
            let Some(entry) = self.entry(mem) else {
                self.status |= DESCRIPTOR_ERROR;
                self.control &= !RUN;
                return None;
            };
            let left = entry.length.saturating_sub(self.offset).min(self.ring_bytes - self.position);
            if due == 0 {
                let until = Duration::from_nanos((u64::from(left) * 1_000_000_000).div_ceil(pace));
                return Some(until.clamp(SHORTEST_STEP, LONGEST_STEP));
            }
            let size = due.min(left.into()).min(CHUNK as u64) as usize;
            let part = &mut buffer[..size];
            let address = entry.address.saturating_add(self.offset.into());
            if is_output {
                if let Some(sound) = sound
                    && mem.read_bytes(address, part).is_some()
                {
                    sound.play(format, part);
                }
            } else {
                part.fill(0);
                if let Some(sound) = sound {
                    sound.record(format, part);
                }
                let _ = mem.write_bytes(address, part);
            }
            due -= size as u64;
            let has_told = self.go_on(size as u32, &entry);
            if has_told && due > u64::from(entry.length) / MOST_LATE {
                due = 0;
                self.clock = Some((now, 0));
            }
        }
    }

    /// Returns whether that brought it to the end of an entry which the guest wants to hear of.
    fn go_on(&mut self, bytes: u32, entry: &Entry) -> bool {
        self.offset += bytes;
        self.position += bytes;
        let is_at_end = self.position >= self.ring_bytes;
        if is_at_end {
            self.position = 0;
        }
        if self.offset < entry.length && !is_at_end {
            return false;
        }
        self.offset = 0;
        self.entry = if is_at_end || self.entry >= self.last_entry { 0 } else { self.entry + 1 };
        if entry.interrupts {
            self.status |= COMPLETED;
        }
        entry.interrupts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::RAM_BASE;
    use std::sync::Mutex;

    const LIST: u64 = RAM_BASE + 0x3000;
    const SAMPLES: u64 = RAM_BASE + 0x1_0000;
    /// 10 ms at 48 kHz stereo 16-bit.
    const PART: u32 = 1920;

    #[derive(Default)]
    struct Capture(Mutex<Vec<u8>>);

    impl SoundEnd for Capture {
        fn play(&self, _: Format, samples: &[u8]) {
            self.0.lock().unwrap().extend_from_slice(samples);
        }

        fn record(&self, _: Format, _: &mut [u8]) {}
    }

    fn make_stream(lengths: &[(u32, bool)]) -> (Stream, GuestMemory, Capture) {
        let mem = GuestMemory::new(4 << 20).unwrap();
        let mut ring_bytes = 0u32;
        let mut sample_addr = SAMPLES;
        for (index, &(length, interrupts)) in lengths.iter().enumerate() {
            let entry = LIST + (index as u64) * ENTRY_BYTES;
            mem.write_u64_le(entry, sample_addr).unwrap();
            let flags = u64::from(interrupts) << 32;
            mem.write_u64_le(entry + 8, u64::from(length) | flags).unwrap();
            let fill = vec![(index + 1) as u8; length as usize];
            mem.write_bytes(sample_addr, &fill).unwrap();
            sample_addr += u64::from(length);
            ring_bytes += length;
        }
        let mut stream = Stream::default();
        stream.write(0x18, LIST as u32, u32::MAX);
        stream.write(0x1c, (LIST >> 32) as u32, u32::MAX);
        stream.write(0x08, ring_bytes, u32::MAX);
        stream.write(0x0c, (lengths.len() - 1) as u32, u32::MAX);
        stream.write(0x10, 0x0011 << 16, 0xffff_0000);
        stream.write(0x00, RUN | INTERRUPT_ON_COMPLETION, CONTROL_BITS);
        (stream, mem, Capture::default())
    }

    #[test]
    fn a_late_stream_stops_at_the_part_it_reports_and_resets_its_clock() {
        let (mut stream, mem, capture) = make_stream(&[(PART, true), (PART, true)]);
        let t0 = Instant::now();
        assert_eq!(stream.step(t0, &mem, true, Some(&capture)), Some(LONGEST_STEP));
        assert!(capture.0.lock().unwrap().is_empty());

        // 15 ms = 2880 bytes; after entry 0 (1920), 960 bytes remain (> 1920 / 4 = 480).
        assert_eq!(
            stream.step(t0 + Duration::from_millis(15), &mem, true, Some(&capture)),
            Some(LONGEST_STEP)
        );
        {
            let played = capture.0.lock().unwrap();
            assert_eq!(played.len(), PART as usize);
            assert!(played.iter().all(|&b| b == 1));
        }
        assert_eq!(stream.position(), PART);
        assert!(stream.interrupts());

        // 5 ms after the reset plays 960 bytes from entry 1, not 1920.
        assert_eq!(
            stream.step(t0 + Duration::from_millis(20), &mem, true, Some(&capture)),
            Some(LONGEST_STEP)
        );
        let played = capture.0.lock().unwrap();
        assert_eq!(played.len(), PART as usize + 960);
        assert!(played[PART as usize..].iter().all(|&b| b == 2));
        assert_eq!(stream.position(), PART + 960);
    }

    #[test]
    fn a_small_delay_within_tolerance_continues_into_the_next_part() {
        let (mut stream, mem, capture) = make_stream(&[(PART, true), (PART, true)]);
        let t0 = Instant::now();
        stream.step(t0, &mem, true, Some(&capture));

        // 11 ms = 2112 bytes; after entry 0 (1920), 192 bytes remain (<= 1920 / 4 = 480).
        stream.step(t0 + Duration::from_millis(11), &mem, true, Some(&capture));
        let played = capture.0.lock().unwrap();
        assert_eq!(played.len(), PART as usize + 192);
        assert!(played[..PART as usize].iter().all(|&b| b == 1));
        assert!(played[PART as usize..].iter().all(|&b| b == 2));
        assert_eq!(stream.position(), PART + 192);
        assert!(stream.interrupts());
    }

    #[test]
    fn a_non_interrupting_part_does_not_stop_on_a_delay() {
        let (mut stream, mem, capture) = make_stream(&[(PART, false), (PART, true)]);
        let t0 = Instant::now();
        stream.step(t0, &mem, true, Some(&capture));

        stream.step(t0 + Duration::from_millis(15), &mem, true, Some(&capture));
        let played = capture.0.lock().unwrap();
        assert_eq!(played.len(), 2880);
        assert!(played[..PART as usize].iter().all(|&b| b == 1));
        assert!(played[PART as usize..].iter().all(|&b| b == 2));
        assert_eq!(stream.position(), 2880);
        assert!(!stream.interrupts());
    }

    #[test]
    fn wait_times_round_up_and_stay_within_bounds() {
        let t0 = Instant::now();

        let (mut short, mem, capture) = make_stream(&[(4, true)]);
        assert_eq!(short.step(t0, &mem, true, Some(&capture)), Some(SHORTEST_STEP));

        let (mut exact, mem, capture) = make_stream(&[(400, true)]);
        assert_eq!(exact.step(t0, &mem, true, Some(&capture)), Some(Duration::from_nanos(2_083_334)));

        let (mut long, mem, capture) = make_stream(&[(PART, true)]);
        assert_eq!(long.step(t0, &mem, true, Some(&capture)), Some(LONGEST_STEP));
    }
}
