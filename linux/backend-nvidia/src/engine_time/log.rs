//! The graphics engine's context switch log, as the host driver hands it to a program.
//!
//! The driver writes fixed-size records into memory this process maps and may only read, and
//! moves a put position on after each. Asked to keep the newest, it never looks at where the
//! reader is, so reading is a look at mapped memory and no call into the driver: nothing here
//! can wait for the driver's lock. The price is that a reader slower than the ring loses records,
//! which the records' own sequence numbers show.

use super::tally::{Switch, TAG_END, TAG_START};
use crate::rm::classes::{CONTROL_BIND_CONTEXT_SWITCHES, CONTROL_EVENT_BUFFER_ENABLE, EVENT_BUFFER};
use crate::rm::device::Device;
use crate::rm::{Rm, RmError, STATUS_OK};
use std::ptr;

/// The record's own header, then `NV_EVENT_BUFFER_FECS_RECORD_V2` (`cl90cdtypes.h`).
pub(crate) const RECORD_SIZE: usize = 32;
const SWITCH_RECORD_SIZE: u32 = 24;
/// `NV_EVENT_BUFFER_RECORD_TYPE_FECS_CTX_SWITCH_V2`.
const RECORD_TYPE_SWITCH: u16 = 2;
const RECORD_TAG: usize = 8;
const RECORD_SEQUENCE: usize = 10;
const RECORD_CONTEXT: usize = 12;
const RECORD_TIME: usize = 24;

/// How many records the ring holds, in 3.2 MB. Seen on an RTX 5090: 950 records a second with a
/// program drawing 57 frames a second and 3,750 with one drawing 360, so this is 26 s of the
/// second. It is not a multiple of 65,536, so that a ring that came round between two reads still
/// shows in the records' 16-bit sequence numbers.
const RECORDS: u32 = 100_000;
/// `NV_EVENT_BUFFER_HEADER` has a page to itself. Its put position is the second word.
const HEADER_SIZE: usize = 4096;
const HEADER_PUT: usize = 4;

/// `NV_EVENT_BUFFER_ALLOC_PARAMETERS` (`cl90cd.h`).
const BUFFER_PARAMS: usize = 72;
const PARAM_RECORD_SIZE: usize = 16;
const PARAM_RECORD_COUNT: usize = 20;
const PARAM_SUBDEVICE: usize = 52;
const PARAM_HEADER_MEMORY: usize = 60;
const PARAM_RECORD_MEMORY: usize = 64;
/// `NV_EVENT_BUFFER_FLAG_OVERFLOW_POLICY_KEEP_NEWEST`, in the enable control's flags.
const KEEP_NEWEST: u32 = 2;
const ENABLE_PARAMS: usize = 8;
const ENABLE_FLAGS: usize = 4;
/// `NV2080_CTRL_GR_FECS_BIND_EVTBUF_FOR_UID_V2_PARAMS`: the buffer, the record size, and at the
/// end the driver's reason when it refuses.
const BIND_PARAMS: usize = 24;
const BIND_RECORD_SIZE: usize = 4;
const BIND_REASON: usize = 20;

/// What the driver's reason code says when it refuses the bind.
fn reason(code: u32) -> &'static str {
    match code {
        1 => "the card is too old",
        2 => "it isn't turned on for this card",
        3 => "it isn't turned on",
        4 => "only root may",
        5 => "a capability is needed",
        _ => "no reason given",
    }
}

/// The log, bound and mapped, and how far it has been read.
#[derive(Debug)]
pub(crate) struct SwitchLog {
    header: *const u8,
    records: *const u8,
    capacity: u32,
    /// The next record to read.
    next: u32,
    /// The sequence number the next record should have, once one has been read.
    sequence: Option<u16>,
}

impl SwitchLog {
    /// Makes the two pieces of memory the driver writes into and the event buffer over them, and
    /// has this user's context switches sent there. What a refusal leaves behind is freed.
    pub fn bind<R: Rm>(device: &mut Device<R>) -> Result<Self, RmError> {
        let mut made = Vec::new();
        let bound = Self::bind_keeping(device, &mut made);
        if bound.is_err() {
            for handle in made.into_iter().rev() {
                let _ = device.free(handle);
            }
        }
        bound
    }

    fn bind_keeping<R: Rm>(device: &mut Device<R>, made: &mut Vec<u32>) -> Result<Self, RmError> {
        let subdevice = device.subdevice;
        let page = crate::host_pages::page_size().map_err(|error| RmError::System(error.to_string()))?;
        let record_bytes = (RECORDS as usize * RECORD_SIZE).next_multiple_of(page);
        let header_bytes = HEADER_SIZE.next_multiple_of(page);
        let header_memory = device.alloc_sysmem_read_only(header_bytes as u64)?;
        made.push(header_memory);
        let header = device.rm.map_memory_read_only(subdevice, header_memory, header_bytes)?;
        let record_memory = device.alloc_sysmem_read_only(record_bytes as u64)?;
        made.push(record_memory);
        let records = device.rm.map_memory_read_only(subdevice, record_memory, record_bytes)?;

        let mut params = [0; BUFFER_PARAMS];
        let mut put = |at: usize, value: u32| params[at..at + 4].copy_from_slice(&value.to_le_bytes());
        put(PARAM_RECORD_SIZE, RECORD_SIZE as u32);
        put(PARAM_RECORD_COUNT, RECORDS);
        put(PARAM_SUBDEVICE, subdevice);
        put(PARAM_HEADER_MEMORY, header_memory);
        put(PARAM_RECORD_MEMORY, record_memory);
        let client = device.client;
        let buffer = device.alloc(client, EVENT_BUFFER, &mut params)?;
        made.push(buffer);

        let mut bind = [0; BIND_PARAMS];
        bind[..4].copy_from_slice(&buffer.to_le_bytes());
        bind[BIND_RECORD_SIZE..BIND_RECORD_SIZE + 4].copy_from_slice(&SWITCH_RECORD_SIZE.to_le_bytes());
        let status = device.rm.control(subdevice, CONTROL_BIND_CONTEXT_SWITCHES, &mut bind)?;
        if status != STATUS_OK {
            let code = u32::from_le_bytes(bind[BIND_REASON..BIND_REASON + 4].try_into().expect("four bytes"));
            return Err(RmError::refused(format!("binding the log ({})", reason(code)), status));
        }

        let mut enable = [0; ENABLE_PARAMS];
        enable[0] = 1;
        enable[ENABLE_FLAGS..ENABLE_FLAGS + 4].copy_from_slice(&KEEP_NEWEST.to_le_bytes());
        device.control(buffer, CONTROL_EVENT_BUFFER_ENABLE, &mut enable)?;
        // SAFETY: both mappings were just made at these sizes and stay until the RM client closes.
        Ok(unsafe { Self::over(header, records, RECORDS) })
    }

    /// A log over memory already there.
    ///
    /// # Safety
    /// `header` must be readable for [`HEADER_PUT`] + 4 bytes and `records` for `capacity` records,
    /// both aligned to 8 bytes, for as long as this is used.
    pub(crate) unsafe fn over(header: *const u8, records: *const u8, capacity: u32) -> Self {
        Self { header, records, capacity, next: 0, sequence: None }
    }

    /// The records written since the last read, oldest first, and whether they follow straight on
    /// from the ones read before. `false` means some were lost: written over before they were
    /// read, or dropped by the card.
    pub fn read(&mut self) -> (Vec<Switch>, bool) {
        // SAFETY: the header is mapped and aligned, as `over` was promised.
        let put = unsafe { ptr::read_volatile(self.header.add(HEADER_PUT).cast::<u32>()) };
        if put >= self.capacity {
            return (Vec::new(), false);
        }
        let count = (put + self.capacity - self.next) % self.capacity;
        let mut switches = Vec::with_capacity(count as usize);
        let mut whole = true;
        for index in 0..count {
            let at = ((self.next + index) % self.capacity) as usize * RECORD_SIZE;
            let mut bytes = [0u8; RECORD_SIZE];
            // SAFETY: `at` is a whole record inside the mapping. The driver may be writing it
            // again if it has come round, which the sequence check below then shows.
            unsafe { ptr::copy_nonoverlapping(self.records.add(at), bytes.as_mut_ptr(), RECORD_SIZE) };
            let sequence = u16::from_le_bytes([bytes[RECORD_SEQUENCE], bytes[RECORD_SEQUENCE + 1]]);
            if self.sequence.is_some_and(|expected| expected != sequence) {
                // What came before the gap says nothing of what follows it.
                whole = false;
                switches.clear();
            }
            self.sequence = Some(sequence.wrapping_add(1));
            let tag = bytes[RECORD_TAG];
            if u16::from_le_bytes([bytes[0], bytes[1]]) != RECORD_TYPE_SWITCH
                || ![TAG_START, TAG_END].contains(&tag)
            {
                continue;
            }
            let context =
                u32::from_le_bytes(bytes[RECORD_CONTEXT..RECORD_CONTEXT + 4].try_into().expect("four"));
            let time = u64::from_le_bytes(bytes[RECORD_TIME..RECORD_TIME + 8].try_into().expect("eight"));
            switches.push(Switch { tag, context, time });
        }
        self.next = put;
        (switches, whole)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A ring in plain memory, written as the driver writes its own.
    pub(crate) struct Ring {
        header: Vec<u64>,
        records: Vec<u64>,
        capacity: u32,
        put: u32,
        sequence: u16,
    }

    impl Ring {
        pub fn new(capacity: u32) -> Self {
            let records = vec![0; capacity as usize * RECORD_SIZE / 8];
            Self { header: vec![0; 2], records, capacity, put: 0, sequence: 0 }
        }

        pub fn log(&self) -> SwitchLog {
            // SAFETY: both vectors are 8-byte aligned, as long as the ring, and never resized.
            unsafe {
                SwitchLog::over(self.header.as_ptr().cast(), self.records.as_ptr().cast(), self.capacity)
            }
        }

        pub fn write(&mut self, tag: u8, context: u32, time: u64) {
            let mut record = [0u8; RECORD_SIZE];
            record[..2].copy_from_slice(&RECORD_TYPE_SWITCH.to_le_bytes());
            record[RECORD_TAG] = tag;
            record[RECORD_SEQUENCE..RECORD_SEQUENCE + 2].copy_from_slice(&self.sequence.to_le_bytes());
            record[RECORD_CONTEXT..RECORD_CONTEXT + 4].copy_from_slice(&context.to_le_bytes());
            record[RECORD_TIME..RECORD_TIME + 8].copy_from_slice(&time.to_le_bytes());
            let at = self.put as usize * RECORD_SIZE / 8;
            for (word, bytes) in
                self.records[at..at + RECORD_SIZE / 8].iter_mut().zip(record.as_chunks::<8>().0)
            {
                *word = u64::from_le_bytes(*bytes);
            }
            self.sequence = self.sequence.wrapping_add(1);
            self.put = (self.put + 1) % self.capacity;
            self.header[0] = u64::from(self.put) << 32;
        }

        /// The card dropped this many records before the next one.
        pub fn drop_records(&mut self, count: u16) {
            self.sequence = self.sequence.wrapping_add(count);
        }
    }

    #[test]
    fn records_come_once_and_in_order() {
        let mut ring = Ring::new(8);
        let mut log = ring.log();
        assert_eq!(log.read(), (vec![], true));
        ring.write(TAG_START, 0x1e4, 100);
        ring.write(TAG_END, 0x1e4, 250);
        let (switches, whole) = log.read();
        assert!(whole);
        assert_eq!(
            switches,
            [
                Switch { tag: TAG_START, context: 0x1e4, time: 100 },
                Switch { tag: TAG_END, context: 0x1e4, time: 250 }
            ]
        );
        assert_eq!(log.read(), (vec![], true));
    }

    #[test]
    fn reading_follows_the_ring_round_its_end() {
        let mut ring = Ring::new(4);
        let mut log = ring.log();
        for time in 0..3 {
            ring.write(TAG_START, 1, time);
        }
        assert_eq!(log.read().0.len(), 3);
        for time in 3..6 {
            ring.write(TAG_END, 1, time);
        }
        let (switches, whole) = log.read();
        assert!(whole);
        assert_eq!(switches.iter().map(|switch| switch.time).collect::<Vec<_>>(), [3, 4, 5]);
    }

    #[test]
    fn a_ring_that_came_round_before_it_was_read_says_records_were_lost() {
        let mut ring = Ring::new(4);
        let mut log = ring.log();
        ring.write(TAG_START, 1, 0);
        assert!(log.read().1);
        for time in 1..7 {
            ring.write(TAG_START, 1, time);
        }
        let (switches, whole) = log.read();
        assert!(!whole);
        // Only what follows the last gap is handed on.
        assert!(switches.iter().all(|switch| switch.time >= 4), "{switches:?}");
        ring.write(TAG_END, 1, 7);
        assert_eq!(log.read(), (vec![Switch { tag: TAG_END, context: 1, time: 7 }], true));
    }

    #[test]
    fn records_the_card_dropped_show_as_lost() {
        let mut ring = Ring::new(8);
        let mut log = ring.log();
        ring.write(TAG_START, 1, 0);
        ring.drop_records(3);
        ring.write(TAG_END, 1, 9);
        let (switches, whole) = log.read();
        assert!(!whole);
        assert_eq!(switches, [Switch { tag: TAG_END, context: 1, time: 9 }]);
    }

    #[test]
    fn a_record_of_another_kind_is_passed_over() {
        let mut ring = Ring::new(8);
        let mut log = ring.log();
        ring.write(3, 1, 0);
        ring.write(TAG_START, 1, 5);
        assert_eq!(log.read(), (vec![Switch { tag: TAG_START, context: 1, time: 5 }], true));
    }

    #[test]
    fn a_put_position_outside_the_ring_is_not_followed() {
        let mut ring = Ring::new(4);
        let mut log = ring.log();
        ring.header[0] = 9 << 32;
        assert_eq!(log.read(), (vec![], false));
    }
}
