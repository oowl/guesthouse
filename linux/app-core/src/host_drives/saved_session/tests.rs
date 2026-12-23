use super::*;
use crate::testing::{Scratch, scratch_context};

/// Where the partition starts, 4 KiB into a page, as one on a drive with small sectors can.
const START: u64 = 2048 * SECTOR_BYTES + 512;
const CLUSTER: usize = 4096;
const RECORD: usize = 1024;
/// The clusters of the made-up volume, and the record of its file.
const TABLE_AT: usize = 4;
const INDEX_AT: usize = 20;
const FILE_AT: usize = 24;
const RECORD_OF_FILE: u64 = 40;

fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

/// Takes the ends of its strides out of a block, as NTFS writes it.
fn as_written(mut block: Vec<u8>, kind: &[u8], ends_at: usize) -> Vec<u8> {
    let count = block.len() / STRIDE + 1;
    put(&mut block, 0, kind);
    put(&mut block, 4, &(ends_at as u16).to_le_bytes());
    put(&mut block, 6, &(count as u16).to_le_bytes());
    put(&mut block, ends_at, &[7, 7]);
    for n in 1..count {
        let last = n * STRIDE - 2;
        let end = [block[last], block[last + 1]];
        put(&mut block, ends_at + 2 * n, &end);
        put(&mut block, last, &[7, 7]);
    }
    block
}

fn held(kind: u32, value: &[u8]) -> Vec<u8> {
    let length = (0x18 + value.len()).next_multiple_of(8);
    let mut attribute = vec![0; length];
    put(&mut attribute, 0, &kind.to_le_bytes());
    put(&mut attribute, 4, &(length as u32).to_le_bytes());
    put(&mut attribute, 0x10, &(value.len() as u32).to_le_bytes());
    put(&mut attribute, 0x14, &[0x18]);
    put(&mut attribute, 0x18, value);
    attribute
}

fn elsewhere(kind: u32, runs: &[u8], written: u64) -> Vec<u8> {
    let mut attribute = vec![0; (0x40 + runs.len()).next_multiple_of(8)];
    let length = attribute.len() as u32;
    put(&mut attribute, 0, &kind.to_le_bytes());
    put(&mut attribute, 4, &length.to_le_bytes());
    attribute[8] = 1;
    put(&mut attribute, 0x20, &[0x40]);
    put(&mut attribute, 0x30, &written.to_le_bytes());
    put(&mut attribute, 0x38, &written.to_le_bytes());
    put(&mut attribute, 0x40, runs);
    attribute
}

fn record(attributes: &[Vec<u8>]) -> Vec<u8> {
    let mut record = vec![0; RECORD];
    let mut body = attributes.concat();
    body.extend(ATTRIBUTES_END.to_le_bytes());
    put(&mut record, 0x14, &[0x38]);
    put(&mut record, 0x38, &body);
    as_written(record, b"FILE", 0x30)
}

/// An index's entry for a file, or its last one, with the node below it if there is one.
fn entry(file: Option<(&str, u64)>, below: Option<u64>) -> Vec<u8> {
    let mut bytes = vec![0; 0x10];
    if let Some((name, number)) = file {
        put(&mut bytes, 0, &(number | 5 << 48).to_le_bytes());
        bytes.resize(0x52, 0);
        bytes[0x50] = name.len() as u8;
        bytes.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
    }
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    bytes.extend(below.iter().flat_map(|node| node.to_le_bytes()));
    let length = bytes.len() as u16;
    put(&mut bytes, 8, &length.to_le_bytes());
    bytes[12] = u8::from(below.is_some()) | u8::from(file.is_none()) << 1;
    bytes
}

fn node(entries: &[Vec<u8>], first: usize) -> Vec<u8> {
    let entries = entries.concat();
    let mut node = vec![0; first];
    put(&mut node, 0, &(first as u32).to_le_bytes());
    put(&mut node, 4, &((first + entries.len()) as u32).to_le_bytes());
    node.extend(entries);
    node
}

/// A volume whose root folder has too many files for its own record, so that `name` is in a block of its
/// index, and whose table of files is in two places. The file's data is `data`.
fn volume(name: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 32 * CLUSTER];
    put(&mut bytes, OEM_AT, NTFS);
    put(&mut bytes, 0x0b, &512_u16.to_le_bytes());
    bytes[0x0d] = (CLUSTER / 512) as u8;
    bytes[0x30] = TABLE_AT as u8;
    bytes[0x40] = 0xf6; // Records of 1024 bytes.

    // Four clusters at 4, and the next eight at 12: records 16 to 47.
    let table = record(&[elsewhere(DATA, &[0x11, 4, 4, 0x11, 8, 8, 0], 48 * RECORD as u64)]);
    let mut top = vec![0; 0x10];
    put(&mut top, 8, &(CLUSTER as u32).to_le_bytes());
    top.extend(node(&[entry(Some(("Windows", 36)), Some(0)), entry(None, Some(1))], 0x10));
    // The blocks are at 21 and, going back, at 20.
    let root = record(&[
        held(INDEX_ROOT, &top),
        elsewhere(INDEX_ALLOCATION, &[0x11, 1, 21, 0x11, 1, 0xff, 0], 8192),
    ]);
    let block = |entries: &[Vec<u8>]| {
        let mut block = vec![0; CLUSTER];
        put(&mut block, 0x18, &node(entries, 0x28));
        as_written(block, b"INDX", 0x28)
    };
    let below = block(&[
        entry(Some(("$Volume", 3)), None),
        entry(Some((name, RECORD_OF_FILE)), None),
        entry(None, None),
    ]);
    let after = block(&[entry(Some(("$WINDOWS.~BT", 39)), None), entry(None, None)]);
    let file = record(&[elsewhere(DATA, &[0x11, 2, FILE_AT as u8, 0], data.len() as u64)]);

    put(&mut bytes, TABLE_AT * CLUSTER, &table);
    put(&mut bytes, TABLE_AT * CLUSTER + ROOT_FOLDER as usize * RECORD, &root);
    put(&mut bytes, 12 * CLUSTER + (RECORD_OF_FILE as usize - 16) * RECORD, &file);
    put(&mut bytes, (INDEX_AT + 1) * CLUSTER, &below);
    put(&mut bytes, INDEX_AT * CLUSTER, &after);
    put(&mut bytes, FILE_AT * CLUSTER, data);
    bytes
}

/// The volume on a drive, at `START`.
fn on_drive(scratch: &Scratch, volume: &[u8]) -> File {
    let mut bytes = vec![0; START as usize];
    bytes.extend(volume);
    File::open(scratch.write("drive", bytes)).unwrap()
}

#[test]
fn a_session_is_seen_in_either_case_and_by_any_case_of_the_name() {
    let scratch = Scratch::new();
    for (name, data) in
        [("hiberfil.sys", "HIBR"), ("HIBERFIL.SYS", "hibr"), ("Hiberfil.sys", "HIBR and more")]
    {
        let file = on_drive(&scratch, &volume(name, data.as_bytes()));
        assert_eq!(has_session(&file, START), Some(true), "{name} {data}");
    }
}

#[test]
fn a_file_with_no_session_or_no_file_is_none() {
    let scratch = Scratch::new();
    for (name, data) in [
        ("hiberfil.sys", &[0; 64][..]),
        ("hiberfil.sys", b"WAKE"),
        ("hiberfil.sys", b"RSTR"),
        ("pagefile.sys", b"HIBR"),
        ("hiberfil.sys.old", b"HIBR"),
    ] {
        let file = on_drive(&scratch, &volume(name, data));
        assert_eq!(has_session(&file, START), Some(false), "{name}");
    }
    // What the drive had there before is not the file's.
    let mut never_written = volume("hiberfil.sys", b"");
    put(&mut never_written, FILE_AT * CLUSTER, b"HIBR");
    assert_eq!(has_session(&on_drive(&scratch, &never_written), START), Some(false));
}

/// A file in many pieces has a list of the records that say where they are.
#[test]
fn a_file_whose_places_are_in_another_record_is_followed() {
    let scratch = Scratch::new();
    let mut bytes = volume("hiberfil.sys", b"HIBR");
    let at = |number: u64| 12 * CLUSTER + (number as usize - 16) * RECORD;
    let part = |kind: u32, number: u64| {
        let mut part = vec![0; 0x20];
        put(&mut part, 0, &kind.to_le_bytes());
        part[4] = 0x20;
        put(&mut part, 0x10, &(number | 9 << 48).to_le_bytes());
        part
    };
    let list = [part(0x10, RECORD_OF_FILE), part(DATA, RECORD_OF_FILE + 1)].concat();
    let moved = bytes[at(RECORD_OF_FILE)..][..RECORD].to_vec();
    put(&mut bytes, at(RECORD_OF_FILE + 1), &moved);
    put(&mut bytes, at(RECORD_OF_FILE), &record(&[held(ATTRIBUTE_LIST, &list)]));
    assert_eq!(has_session(&on_drive(&scratch, &bytes), START), Some(true));
}

#[test]
fn a_locked_or_damaged_volume_is_not_guessed_at() {
    let scratch = Scratch::new();
    let good = volume("hiberfil.sys", b"HIBR");
    let answer = |at: usize, value: &[u8]| {
        let mut bytes = good.clone();
        put(&mut bytes, at, value);
        has_session(&on_drive(&scratch, &bytes), START)
    };
    assert_eq!(answer(OEM_AT, b"-FVE-FS-"), None, "BitLocker");
    assert_eq!(answer(0x0d, &[0]), None, "no clusters");
    assert_eq!(answer(0x30, &[0xff; 8]), None, "a table outside the drive");
    assert_eq!(answer(TABLE_AT * CLUSTER + STRIDE - 2, &[1, 2]), None, "a record written by half");
    assert_eq!(answer((INDEX_AT + 1) * CLUSTER, b"none"), None, "no block of the index");
    assert_eq!(has_session(&on_drive(&scratch, &good[..5 * CLUSTER]), START), None, "cut short");
}

/// Whatever is wrong with a volume, reading it ends, and without a panic.
#[test]
fn no_changed_byte_is_too_much_for_it() {
    let scratch = Scratch::new();
    let good = volume("hiberfil.sys", b"HIBR");
    let places =
        [0..0x60, TABLE_AT * CLUSTER..TABLE_AT * CLUSTER + 6 * RECORD, 21 * CLUSTER..21 * CLUSTER + 0x140];
    for at in places.into_iter().flatten() {
        for value in [0, 0xff] {
            let mut bytes = good.clone();
            bytes[at] = value;
            let _ = has_session(&on_drive(&scratch, &bytes), START);
        }
    }
}

#[test]
fn every_partition_of_the_drive_is_looked_at() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let file = on_drive(&scratch, &volume("hiberfil.sys", b"HIBR"));
    assert!(!is_on(&context, "sdq", &file), "no partitions");
    scratch.write("block/sdq/sdq1/start", "2048\n");
    scratch.write("block/sdq/queue/start", "2049\n");
    assert!(!is_on(&context, "sdq", &file), "another place");
    scratch.write("block/sdq/sdq2/start", "2049\n");
    assert!(is_on(&context, "sdq", &file));
}
