// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The clock, the timer and the speaker.

use super::*;

fn cmos_read(rtc: &CmosRtc, index: u8) -> u8 {
    rtc.pio_write(0, 1, u32::from(index) | 0x80);
    rtc.pio_read(1, 1) as u8
}

#[test]
fn cmos_inventory_uses_qemu_units_and_saturation() {
    let rtc = CmosRtc::new(2 << 30, 0x123456 << 16, 8);
    let get = |i| cmos_read(&rtc, i);
    assert_eq!([get(0x15), get(0x16)], 640u16.to_le_bytes());
    assert_eq!([get(0x17), get(0x18), get(0x30), get(0x31)], [0xff; 4]);
    assert_eq!([get(0x34), get(0x35)], 0x7f00u16.to_le_bytes());
    assert_eq!([get(0x5b), get(0x5c), get(0x5d)], [0x56, 0x34, 0x12]);
    assert_eq!(get(0x5f), 7);
    assert_eq!(get(0x0d), 0x80);
    assert!(get(0) <= 0x59);
    let small = CmosRtc::new(8 << 20, 0, 1);
    assert_eq!(cmos_read(&small, 0x18), 28);
    assert_eq!(cmos_read(&small, 0x34), 0);
    assert_eq!(cmos_read(&small, 0x5f), 0);
}

#[test]
fn cmos_utc_leap_day_century_and_twelve_hour_mode() {
    let rtc = CmosRtc::new(64 << 20, 0, 1);
    let time = |now| {
        [0, 2, 4, 6, 7, 8, 9, 0x32].map(|i| {
            rtc.pio_write(0, 1, i);
            rtc.read_data_at(now)
        })
    };
    assert_eq!(time(0), [0, 0, 0, 5, 1, 1, 0x70, 0x19]);
    assert_eq!(time(951_868_798), [0x58, 0x59, 0x23, 3, 0x29, 2, 0, 0x20]);
    rtc.pio_write(0, 1, 0x0b);
    rtc.pio_write(1, 1, 4);
    assert_eq!(time(951_868_798), [58, 59, 0x80 | 11, 3, 29, 2, 0, 20]);
    assert_eq!(time(0)[2], 12);
    assert_eq!(time(4_107_585_600), [0, 0, 0x80 | 12, 2, 1, 3, 0, 21]);
    rtc.pio_write(0, 1, 0x0b);
    rtc.pio_write(1, 1, 0x86); // SET inhibits updates
    rtc.pio_write(0, 1, 0x04);
    rtc.pio_write(1, 1, 23);
    assert_eq!(rtc.read_data_at(0), 23);
}

#[test]
fn cmos_programmed_year_survives_clearing_set_and_changing_encoding() {
    let rtc = CmosRtc::new(64 << 20, 0, 1);
    let write = |index, value| {
        rtc.pio_write(0, 1, index);
        rtc.pio_write(1, 1, value);
    };
    write(0x0b, 0x86); // SET, binary, 24-hour
    write(7, 1); // valid even if the host is on Feb 29
    write(9, 43);
    write(0x0b, 0x06);
    assert_eq!(cmos_read(&rtc, 9), 43);
    write(0x0b, 0x02); // BCD, 24-hour
    assert_eq!(cmos_read(&rtc, 9), 0x43);
    write(9, 0x44); // Direct field writes without SET also adjust the clock.
    assert_eq!(cmos_read(&rtc, 9), 0x44);
}

#[test]
fn cmos_signed_offset_ticks_across_a_pre_epoch_leap_day_in_twelve_hour_mode() {
    let rtc = CmosRtc::new(64 << 20, 0, 1);
    let now = 1_700_000_000;
    let write = |index, value| {
        rtc.pio_write(0, 1, index);
        rtc.write_data_at(now, value);
    };
    write(0x0b, 0x80);
    for (index, value) in [(0, 0x59), (2, 0x59), (4, 0x91), (7, 0x28), (8, 2), (9, 0x68), (0x32, 0x19)] {
        write(index, value);
    }
    write(0x0b, 0);
    let time = |at| {
        [0, 2, 4, 7, 8, 9, 0x37].map(|i| {
            rtc.pio_write(0, 1, i);
            rtc.read_data_at(at)
        })
    };
    assert_eq!(time(now), [0x59, 0x59, 0x91, 0x28, 2, 0x68, 0x19]);
    assert_eq!(time(now + 1), [0, 0, 0x12, 0x29, 2, 0x68, 0x19]);
    assert_eq!(time(now + 86401), [0, 0, 0x12, 1, 3, 0x68, 0x19]);
    write(8, 0xff); // Invalid BCD cannot corrupt the running clock.
    assert_eq!(time(now + 1), [0, 0, 0x12, 0x29, 2, 0x68, 0x19]);
    // Freezing the registers just to read them must not reset the offset.
    write(0x0b, 0x80);
    rtc.write_data_at(now + 10, 0);
    assert_eq!(time(now + 10), [9, 0, 0x12, 0x29, 2, 0x68, 0x19]);
}

#[test]
fn speaker_and_userspace_pit_share_gate_and_count_latch() {
    let speaker = Arc::new(PitSpeakerPort::new());
    let mut builder = PioRouter::builder();
    builder.register(PORT_PIT_BASE, 4, Arc::new(speaker.pit_device())).register(PORT_SPEAKER, 1, speaker);
    let io = builder.build().unwrap();
    io.write(0x61, 1, 0xfe);
    io.write(0x43, 1, 0xb0); // timer 2, lobyte/hibyte, interrupt on terminal count
    io.write(0x42, 1, 0x34);
    io.write(0x42, 1, 0x12);
    io.write(0x43, 1, 0x80);
    assert_eq!((io.read(0x42, 1), io.read(0x42, 1)), (0x34, 0x12));
    assert_eq!(io.read(0x61, 1) & !0x10, 0x0e);
    io.write(0x61, 1, 3);
    wait_for(|| io.read(0x61, 1) & 0x20 != 0);
    assert_eq!(io.read(0x61, 1) & 15, 3);
    io.write(0x43, 1, 0xe8); // timer 2 read-back, status only
    assert_eq!(io.read(0x42, 1), 0xb0);
    let refresh = io.read(0x61, 1) & 0x10;
    wait_for(|| io.read(0x61, 1) & 0x10 != refresh);
}
