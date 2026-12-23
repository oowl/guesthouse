// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! RAM that OVMF reads before it writes it: the areas a loader of IGVM files hands it parameters in.
//!
//! OVMF from edk2-stable202511 on takes a memory map, a CPU count and HOBs from there on every machine,
//! and nothing there means none. That release also leaves the areas to the OS as free memory, so after a
//! restart it takes what the last OS had there for parameters. A CPU count of 1 then ends in triple
//! faults on every start and one above the real count in a wait without end, as firmware never writes
//! there itself. The image names the areas in its metadata.

use std::ops::Range;

use crate::mem::GuestMemory;

/// Ends the table of GUIDed entries, 48 bytes below the end of the image (`96b582de-...`).
const TABLE_FOOTER: [u8; 16] =
    [0xde, 0x82, 0xb5, 0x96, 0xb2, 0x1f, 0xf7, 0x45, 0xba, 0xea, 0xa3, 0x66, 0xc5, 0x5a, 0x08, 0x2d];
const FOOTER_END: usize = 32;
/// The entry with the metadata's distance from the end of the image (`784fa70e-...`).
const IGVM_METADATA: [u8; 16] =
    [0x0e, 0xa7, 0x4f, 0x78, 0x76, 0x31, 0x77, 0x46, 0x8a, 0x20, 0x04, 0xb6, 0x86, 0x99, 0xe3, 0x74];
/// Each entry ends in its length, which counts all of it, and its GUID.
const ENTRY_TAIL: usize = 2 + 16;

const SIGNATURE: &[u8] = b"IGVM";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 16;
const SECTION_BYTES: usize = 12;
const SECTION_PARAMETERS: u32 = 0x100;
const SECTION_HOBS: u32 = 0x200;

/// OVMF has a page for each. Far more is no such image, and nothing to clear on its word.
const MOST_AREA_BYTES: u32 = 1 << 20;

fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?).into())
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The data of the table's entry with this GUID.
fn table_entry<'a>(image: &'a [u8], guid: &[u8; 16]) -> Option<&'a [u8]> {
    let table = &image[..image.len().checked_sub(FOOTER_END)?];
    let mut rest = table.strip_suffix(&TABLE_FOOTER)?;
    // The footer is an entry with no data, but with the length of the whole table.
    let length = u16_at(rest, rest.len().checked_sub(2)?)?;
    rest = &rest[..rest.len() - 2];
    rest = &rest[rest.len().checked_sub(length.checked_sub(ENTRY_TAIL)?)?..];
    while !rest.is_empty() {
        let tail = rest.len().checked_sub(ENTRY_TAIL)?;
        let start = rest.len().checked_sub(u16_at(rest, tail)?)?;
        if start > tail {
            return None;
        }
        if rest[tail + 2..] == *guid {
            return Some(&rest[start..tail]);
        }
        rest = &rest[..start];
    }
    None
}

/// Guest physical areas for IGVM parameters that a firmware image names. Empty for one that names none
/// or whose metadata can't be read, as this is no reason not to start it.
pub fn igvm_parameter_areas(image: &[u8]) -> Vec<Range<u64>> {
    let read = || {
        let from_end = u32_at(table_entry(image, &IGVM_METADATA)?, 0)?;
        let metadata = &image[image.len().checked_sub(from_end as usize)?..];
        if !metadata.starts_with(SIGNATURE) || u32_at(metadata, 8)? != VERSION {
            return None;
        }
        let sections = metadata.get(HEADER_BYTES..u32_at(metadata, 4)? as usize)?;
        let sections = sections.as_chunks::<SECTION_BYTES>().0.iter().take(u32_at(metadata, 12)? as usize);
        let areas = sections.filter_map(|section| {
            let [base, size, kind] = [0, 4, 8].map(|at| u32_at(section, at));
            let (base, size) = (base?, size?);
            // The others are places within the parameter area.
            let whole = matches!(kind?, SECTION_PARAMETERS | SECTION_HOBS);
            (whole && (1..=MOST_AREA_BYTES).contains(&size))
                .then(|| u64::from(base)..u64::from(base) + u64::from(size))
        });
        Some(areas.collect())
    };
    read().unwrap_or_default()
}

/// Make the areas read as after power-on. One that isn't all RAM is left alone.
pub fn clear_igvm_parameter_areas(mem: &GuestMemory, areas: &[Range<u64>]) {
    for area in areas {
        if mem.write_bytes(area.start, &vec![0; (area.end - area.start) as usize]).is_none() {
            eprintln!("guesthouse-vmm: the firmware's IGVM parameter area {area:x?} is not in RAM");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPACE: usize = 0x1000;

    fn section(base: u32, size: u32, kind: u32) -> Vec<u8> {
        [base, size, kind].iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn entry(data: &[u8], guid: &[u8; 16]) -> Vec<u8> {
        [data, &((data.len() + ENTRY_TAIL) as u16).to_le_bytes(), guid].concat()
    }

    /// Laid out as OVMF's: metadata, other code, the table, the reset vector.
    fn image(sections: &[Vec<u8>]) -> Vec<u8> {
        let sections = sections.concat();
        let mut image = vec![0x90; SPACE];
        image.extend(SIGNATURE);
        for word in [(HEADER_BYTES + sections.len()) as u32, VERSION, (sections.len() / SECTION_BYTES) as u32]
        {
            image.extend(word.to_le_bytes());
        }
        image.extend(&sections);
        image.extend([0x90; 64]);
        let entries = |from_end: u32| {
            [entry(&from_end.to_le_bytes(), &IGVM_METADATA), entry(&[7; 8], &[0x5a; 16])].concat()
        };
        let table = entries(0).len() + ENTRY_TAIL;
        let from_end = image.len() - SPACE + table + FOOTER_END;
        image.extend(entries(from_end as u32));
        image.extend((table as u16).to_le_bytes());
        image.extend(TABLE_FOOTER);
        image.extend([0xf4; FOOTER_END]);
        image
    }

    /// The sections of edk2-stable202511.
    fn ovmf() -> Vec<u8> {
        image(&[
            section(0x81_2000, 0x1000, SECTION_PARAMETERS),
            section(0, 0xc0, 0x101),
            section(0xc0, 0x10, 0x102),
            section(0x81_3000, 0x1000, SECTION_HOBS),
        ])
    }

    #[test]
    fn a_cpu_count_the_last_guest_left_is_gone_and_its_neighbours_stay() {
        const CPU_COUNT: u64 = 0x81_20c0;
        let areas = igvm_parameter_areas(&ovmf());
        assert_eq!(areas, [0x81_2000..0x81_3000, 0x81_3000..0x81_4000]);
        let mem = GuestMemory::new_shm(0, 16 << 20).unwrap();
        for left in [1, 5] {
            for gpa in [0x81_1ffc, 0x81_2000, CPU_COUNT, 0x81_3000, 0x81_3ffc, 0x81_4000] {
                mem.write_u32_le(gpa, left).unwrap();
            }
            clear_igvm_parameter_areas(&mem, &areas);
            for gpa in [0x81_2000, CPU_COUNT, 0x81_3000, 0x81_3ffc] {
                assert_eq!(mem.read_u32_le(gpa), Some(0), "{gpa:#x}");
            }
            assert_eq!([0x81_1ffc, 0x81_4000].map(|gpa| mem.read_u32_le(gpa)), [Some(left); 2]);
        }
    }

    #[test]
    fn an_area_outside_ram_clears_nothing() {
        let mem = GuestMemory::new_shm(0, 1 << 20).unwrap();
        mem.write_u32_le((1 << 20) - 4, 5).unwrap();
        let odd = [section(0xf_f000, 0x2000, SECTION_PARAMETERS), section(0xffff_f000, 0x1000, SECTION_HOBS)];
        let areas = igvm_parameter_areas(&image(&odd));
        assert_eq!(areas, [0xf_f000..0x10_1000, 0xffff_f000..0x1_0000_0000]);
        clear_igvm_parameter_areas(&mem, &areas);
        assert_eq!(mem.read_u32_le((1 << 20) - 4), Some(5));
    }

    #[test]
    fn an_image_without_readable_metadata_names_no_areas() {
        let none = |image: &[u8]| assert!(igvm_parameter_areas(image).is_empty());
        none(&[]);
        none(&[0xff; SPACE]);
        none(&image(&[]));
        none(&image(&[section(0x81_2000, 0, SECTION_PARAMETERS), section(0, u32::MAX, SECTION_HOBS)]));
        let good = ovmf();
        none(&good[1..good.len() - 1]);
        for (at, value) in [(0, b'X'), (4, 0xff), (5, 0xff), (8, 2), (12, 0)] {
            let mut bad = good.clone();
            bad[SPACE + at] = value;
            none(&bad);
        }
        // Whatever a byte of the table or the metadata is, nothing panics and no area is too large.
        for at in SPACE..good.len() {
            for value in [0, 1, 0x7f, 0xff] {
                let mut bad = good.clone();
                bad[at] = value;
                let areas = igvm_parameter_areas(&bad);
                assert!(areas.iter().all(|area| area.end - area.start <= u64::from(MOST_AREA_BYTES)));
            }
        }
    }
}
