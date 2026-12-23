// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! MC146818 RTC and the QEMU PC CMOS memory/processor inventory used by OVMF.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::pio::PioDevice;

const HOUR_24: u8 = 1 << 1;
const BINARY: u8 = 1 << 2;
const SET: u8 = 1 << 7;
const REG_B: usize = 0x0b;
const REG_A_DEFAULT: u8 = 0x26; // Normal oscillator, no update in progress

struct Cmos {
    index: u8,
    bytes: [u8; 128],
    last_update: Option<u64>,
    rtc_offset_secs: i64,
    time_written: bool,
}

fn time_register(index: usize) -> bool {
    matches!(index, 0 | 2 | 4 | 6..=9 | 0x32 | 0x37)
}

fn leap_year(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn month_lengths(year: u64) -> [u64; 12] {
    [31, 28 + u64::from(leap_year(year)), 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
}

/// The Gregorian calendar repeats every 146097 days. Counting only the
/// remaining years bounds the work independently of the host epoch.
fn calendar(days: u64) -> (u8, u8, u8, u8) {
    let mut year = 1970 + 400 * (days / 146_097);
    let mut remaining = days % 146_097;
    loop {
        let n = 365 + u64::from(leap_year(year));
        if remaining < n {
            break;
        }
        remaining -= n;
        year += 1;
    }
    let months = month_lengths(year);
    let mut month = 0;
    while remaining >= months[month] {
        remaining -= months[month];
        month += 1;
    }
    (((year / 100) % 100) as u8, (year % 100) as u8, month as u8 + 1, remaining as u8 + 1)
}

impl Cmos {
    fn update(&mut self, host_secs: u64) {
        let mode = self.bytes[REG_B];
        if mode & SET != 0 || self.last_update == Some(host_secs) {
            return;
        }
        // The two year registers and the weekday repeat every 10,000 years.
        // Wrap at that boundary so pre-1970 guest dates work as well.
        let now = (host_secs as i64 + self.rtc_offset_secs).rem_euclid(25 * 146_097 * 86400) as u64;
        let encode = |n: u8| {
            if mode & BINARY != 0 { n } else { (n / 10) << 4 | (n % 10) }
        };
        let days = now / 86400;
        let (century, year, month, day) = calendar(days);
        let hour = (now / 3600 % 24) as u8;
        self.bytes[0] = encode((now % 60) as u8);
        self.bytes[2] = encode((now / 60 % 60) as u8);
        self.bytes[4] = if mode & HOUR_24 != 0 {
            encode(hour)
        } else {
            encode((hour + 11) % 12 + 1) | if hour >= 12 { 0x80 } else { 0 }
        };
        self.bytes[6] = encode(((days + 4) % 7 + 1) as u8); // Thursday, Sunday = 1
        self.bytes[7] = encode(day);
        self.bytes[8] = encode(month);
        self.bytes[9] = encode(year);
        self.bytes[0x32] = encode(century);
        self.bytes[0x37] = encode(century);
        self.last_update = Some(host_secs);
    }

    fn programmed_seconds(&self) -> Option<i64> {
        let mode = self.bytes[REG_B];
        let decode = |byte: u8| {
            if mode & BINARY != 0 {
                (byte <= 99).then_some(u64::from(byte))
            } else {
                let (hi, lo) = (byte >> 4, byte & 15);
                (hi <= 9 && lo <= 9).then_some(u64::from(hi * 10 + lo))
            }
        };
        let second = decode(self.bytes[0])?;
        let minute = decode(self.bytes[2])?;
        let hour = if mode & HOUR_24 != 0 {
            decode(self.bytes[4])?
        } else {
            let hour = decode(self.bytes[4] & 0x7f)?;
            if !(1..=12).contains(&hour) {
                return None;
            }
            hour % 12 + if self.bytes[4] & 0x80 != 0 { 12 } else { 0 }
        };
        let day = decode(self.bytes[7])?;
        let month = decode(self.bytes[8])?.checked_sub(1)? as usize;
        let year = decode(self.bytes[0x32])? * 100 + decode(self.bytes[9])?;
        let months = month_lengths(year);
        if second >= 60 || minute >= 60 || hour >= 24 || !(1..=*months.get(month)?).contains(&day) {
            return None;
        }
        let days_before_year = |year: i64| {
            let y = year - 1;
            y * 365 + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400)
        };
        let days = days_before_year(year as i64) - days_before_year(1970)
            + (months[..month].iter().sum::<u64>() + day - 1) as i64;
        Some(days * 86400 + (hour * 3600 + minute * 60 + second) as i64)
    }

    fn commit_time(&mut self, now: u64) {
        if let Some(seconds) = self.programmed_seconds() {
            self.rtc_offset_secs = seconds - now as i64;
        }
        self.last_update = None;
    }
}

pub struct CmosRtc {
    state: Mutex<Cmos>,
}

impl CmosRtc {
    pub fn new(low_ram_size: u64, high_ram_size: u64, num_cpus: u32) -> Self {
        let mut bytes = [0; 128];
        bytes[0x0a] = REG_A_DEFAULT;
        bytes[REG_B] = HOUR_24;
        bytes[0x0d] = 0x80; // Valid battery-backed RAM
        bytes[0x14] = 0x06; // FPU and pointing device
        let base_kib = (low_ram_size >> 10).min(640) as u16;
        let ext_kib = ((low_ram_size >> 10).saturating_sub(1024)).min(0xffff) as u16;
        let above_16m = ((low_ram_size >> 16).saturating_sub(256)).min(0xffff) as u16;
        let high = (high_ram_size >> 16).min(0xff_ffff);
        bytes[0x15..0x17].copy_from_slice(&base_kib.to_le_bytes());
        bytes[0x17..0x19].copy_from_slice(&ext_kib.to_le_bytes());
        bytes[0x30..0x32].copy_from_slice(&ext_kib.to_le_bytes());
        bytes[0x34..0x36].copy_from_slice(&above_16m.to_le_bytes());
        bytes[0x5b..0x5e].copy_from_slice(&high.to_le_bytes()[..3]);
        bytes[0x5f] = num_cpus.saturating_sub(1).min(255) as u8;
        let state = Cmos { index: 0, bytes, last_update: None, rtc_offset_secs: 0, time_written: false };
        Self { state: Mutex::new(state) }
    }

    pub(super) fn read_data_at(&self, now: u64) -> u8 {
        let mut st = self.state.lock().unwrap();
        let index = usize::from(st.index & 0x7f);
        if time_register(index) {
            st.update(now);
        }
        st.bytes[index]
    }

    pub(super) fn write_data_at(&self, now: u64, value: u8) {
        let mut st = self.state.lock().unwrap();
        let index = usize::from(st.index & 0x7f);
        match index {
            0x0a => st.bytes[index] = value & 0x7f,
            REG_B => {
                let was_set = st.bytes[REG_B] & SET != 0;
                st.last_update = None;
                if !was_set && value & SET != 0 {
                    // Freeze all fields in the newly selected encoding before a partial edit.
                    st.bytes[REG_B] = value & !SET;
                    st.update(now);
                } else if was_set && value & SET == 0 && st.time_written {
                    st.commit_time(now);
                    st.time_written = false;
                }
                st.bytes[REG_B] = value;
            }
            0x0c | 0x0d => {} // Read-only status
            _ if time_register(index) => {
                st.update(now);
                st.bytes[index] = value;
                if matches!(index, 0x32 | 0x37) {
                    st.bytes[0x32] = value;
                    st.bytes[0x37] = value;
                }
                if st.bytes[REG_B] & SET == 0 {
                    st.commit_time(now);
                } else {
                    st.time_written = true;
                }
            }
            _ => st.bytes[index] = value,
        }
    }

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
    }
}

impl PioDevice for CmosRtc {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        match (offset, size) {
            (0, 1) => u32::from(self.state.lock().unwrap().index),
            (1, 1) => u32::from(self.read_data_at(Self::now())),
            _ => u32::MAX,
        }
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        match (offset, size) {
            (0, 1) => self.state.lock().unwrap().index = value as u8, // High bit is the NMI mask.
            (1, 1) => self.write_data_at(Self::now(), value as u8),
            _ => {}
        }
    }

    // Battery-backed: the clock and the RAM survive. An edit the guest left behind SET is
    // dropped, or the frozen clock would follow it into the next boot.
    fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.index = 0;
        st.bytes[0x0a] = REG_A_DEFAULT;
        st.bytes[REG_B] = HOUR_24;
        st.last_update = None;
        st.time_written = false;
    }

    fn name(&self) -> &'static str {
        "cmos-rtc"
    }
}
