//! Putting the record together. Where a field is the same on every card it is named here, and the
//! rest comes from the card and the host.

use super::card::{
    ARCHITECTURE_INFO, BUS_INFO, CHIPSET_INFO, CPU_INFO, CardReader, DMA_CAPS, FIFO_CAPS, FRAMEBUFFER_CAPS,
    FRAMEBUFFER_INFO, GPC_MASK, GPU_INFO, GRAPHICS_CAPS, GRAPHICS_INFO, JPEG_CAPS, NAME, PCI_INFO,
    SHORT_NAME, TPC_MASK, UUID, VIDEO_DECODE_CAPS, ZCULL_INFO,
};
use super::host::HostFacts;
use crate::answers::nodes::{ENGINE_VIDEO_DECODE, ENGINE_VIDEO_ENCODE, Node, copy_record_flags, node_entry};
use crate::profile::{Generation, MemoryArchitecture, RecordLayout};
use crate::rm::classes::BUS_ENTRIES_THAT_CLEAR;
use crate::rm::{Rm, RmError};
use guesthouse_backend::Refusal;

const HEADER_MAGIC: &[u8; 4] = b"ADVN";
const HEADER_VERSION: u16 = 4;
const HEADER_REVISION: u16 = 1;
const BLOCK_MAGIC: &[u8; 4] = b"MKVN";
const BLOCK_VERSION: u32 = 1;

/// The driver model version, as a real install's record has it.
const DRIVER_MODEL_VERSION: u32 = 0x3200;

/// The Windows version in the record. The build is that of the guest this was tested with, and a
/// different guest gets this number too, as no message from the guest gives its own.
const WINDOWS_INFO_SIZE: u32 = 284;
const WINDOWS_MAJOR: u32 = 10;
const WINDOWS_MINOR: u32 = 0;
const WINDOWS_BUILD: u32 = 26300;
const WINDOWS_PLATFORM_NT: u32 = 2;
const WINDOWS_SUITE: u16 = 0x110;
const WINDOWS_WORKSTATION: u8 = 1;

const VIDEO_DECODE_CAPS_SIZE: usize = 8;
const VIDEO_DECODE_INSTANCES: u32 = 8;
const VIDEO_DECODE_INSTANCE_AT: usize = 8;
const JPEG_CAPS_SIZE: usize = 9;
const JPEG_INSTANCES: u32 = 8;
const JPEG_INSTANCE_AT: usize = 12;
const DMA_CAPS_PARAMS: [u8; 4] = [8, 0, 0, 0];

/// Bytes between one node's record and the next.
pub const RECORD_NODE_STRIDE: usize = 0x110;
const NODE_ENTRY_SIZE: usize = 40;
const NODE_ENGINE_COUNT_FIELD: usize = 0x08;
const NODE_COPY_ENGINE_FIELD: usize = 0x0C;

const CPU_KEPT: usize = 88;
const CPU_CAPS_FIELD: usize = 4;
const CPU_CAP_AVX: u32 = 1 << 19;

const GRAPHICS_CAPS_KEPT: usize = 23;
const GRAPHICS_ENTRIES: u32 = 0x3F;
const FRAMEBUFFER_ENTRIES: u32 = 0x45;
const BUS_ENTRIES: u32 = 0x34;
const GRAPHICS_GPC_COUNT: u32 = 0x14;
pub(super) const GRAPHICS_SM_VERSION: u32 = 0x0C;
pub(super) const TABLE_ENTRY_SIZE: usize = 8;

const FB_RAM: u32 = 7;
const FB_BAR1: u32 = 5;
const FB_TOTAL_RAM: u32 = 8;
const FB_HEAP: u32 = 9;
const FB_MAPPABLE_HEAP: u32 = 0x0A;
const FB_LARGEST_FREE_REGION: u32 = 0x12;
const FB_HEAP_FREE: u32 = 0x16;
const FB_RAM_LOCATION: u32 = 0x17;
const FB_BAR1_AVAILABLE: u32 = 0x1D;
const FB_BAR1_CONTIGUOUS: u32 = 0x1F;
const FB_USABLE: u32 = 0x20;
const FB_RECLAIMABLE: u32 = 0x44;
const FB_MAILBOX: [u32; 3] = [0x30, 0x31, 0x32];

/// Fields a real install's record has filled and the Linux RM leaves at zero.
const MAILBOX_SIZE: u32 = 0x10000;
const MAILBOX_PEERS: u32 = 8;
const MAILBOX_BAR1_LIMIT: u32 = 0x80_0000;

/// The texture limits the record gives. They are not read from the card.
const TEXTURE_LIMITS: [u32; 5] = [0x8000, 0x8000, 0x2_0000, 0x2_0000, 0x800];

/// The host can't know which instance key Windows gave the adapter, so the record names the display
/// class's own key, which every Windows has. The driver keeps its defaults for what isn't under it.
const DISPLAY_CLASS_KEY: &str =
    r"\REGISTRY\MACHINE\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";

const UUID_AS_BINARY: u32 = 2;
const ECID_LOW: u32 = 1;
const ECID_HIGH: u32 = 2;

/// (byte, bit) of what the driver reports differently on Windows.
const FB_CLEARED_ON_ALLOCATION: (usize, u8) = (2, 0x02);
const FIFO_NO_PIPELINED_PAGE_TABLE_BLIT: (usize, u8) = (0, 0x80);

/// The identifiers the guest's adapter goes by, which the core's identity answer repeats. Once the
/// guest opens the adapter, the record has the guest's own identifier in their place.
const ADAPTER_ID: [u32; 2] = [0xABC, 1];

/// The most classes the record's list has room for, before the next field.
const MOST_CLASSES: usize = 200;

/// The bit NVIDIA's kernel driver puts in the record's fourth video caps word for each graphics,
/// channel and copy class: it ORs in the row of every class Windows lists for the card. The guest's
/// video library reads the graphics bits as the chip's generation: with none from Volta on, it lays
/// out the shaders of its video processor blits the Maxwell way, at addresses Ampere's graphics
/// engine refuses. The table's video engine rows are left out, as the profile says what video the
/// guest is offered.
const CLASS_WORD_BITS: [(u32, u32); 19] = [
    (0xCE97, 0x40_0000),
    (0xCD97, 0x20_0000),
    (0xCB97, 0x10_0000),
    (0xC997, 0x8_0000),
    (0xC797, 0x4_0000),
    (0xC697, 0x2_0000),
    (0xC397, 0x1_0000),
    (0xC597, 0x8000),
    (0xC197, 0x4000),
    (0xC097, 0x2000),
    (0xB197, 0x1000),
    (0xB097, 0x800),
    (0xCBB5, 0x400),
    (0xCAB5, 0x20),
    (0xCA6F, 0x10),
    (0xC96F, 0x8),
    (0xC9B5, 0x4),
    (0xC86F, 0x2),
    (0xC56F, 0x1),
];

/// The fourth video caps word's bits for the generation's own graphics, channel and copy classes.
/// Not for every class the RM lists: on Linux it also lists older channel classes that Windows
/// leaves out, and the bits here are what Windows gives.
fn class_word(generation: &Generation) -> u32 {
    let own = [generation.graphics_classes[0].0, generation.channel_class, generation.copy_class];
    let bit = |class: u32| CLASS_WORD_BITS.iter().find(|row| row.0 == class).map_or(0, |row| row.1);
    own.into_iter().map(bit).fold(0, |word, bit| word | bit)
}

/// (index, value) pairs, as the record lays them out.
type Table = Vec<(u32, u32)>;

/// Keep unsupported entries distinct from zero until the memory profile is known.
type Framebuffer = [Option<u32>; FRAMEBUFFER_ENTRIES as usize];

/// Everything goes wrong the same way here: the backend can't start.
fn card_failed(error: RmError) -> Refusal {
    Refusal(format!("Reading the card failed: {error}"))
}

struct Record {
    data: Vec<u8>,
}

impl Record {
    fn put(&mut self, at: usize, bytes: &[u8]) {
        self.data[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn word(&mut self, at: usize, value: u32) {
        self.put(at, &value.to_le_bytes());
    }

    fn words(&mut self, at: usize, values: &[u32]) {
        for (index, &value) in values.iter().enumerate() {
            self.word(at + index * 4, value);
        }
    }

    /// A list with its length in front. The guest's runtime copies as many words as the length says
    /// into a buffer of its own, so a word out of place here overruns its stack.
    fn counted_words(&mut self, at: usize, values: &[u32]) -> Result<(), Refusal> {
        if values.len() > MOST_CLASSES {
            return Err(Refusal(format!(
                "The card has {} classes, and the guest's record holds {MOST_CLASSES}.",
                values.len()
            )));
        }
        self.word(at, values.len() as u32);
        self.words(at + 4, values);
        Ok(())
    }

    fn table(&mut self, at: usize, values: &[(u32, u32)]) {
        for &(index, value) in values {
            self.words(at + index as usize * TABLE_ENTRY_SIZE, &[index, value]);
        }
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn clear_bit(mut table: Vec<u8>, (byte, bit): (usize, u8)) -> Vec<u8> {
    table[byte] &= !bit;
    table
}

fn put_fixed_fields(record: &mut Record, layout: &RecordLayout) {
    record.put(0, HEADER_MAGIC);
    record.put(4, &HEADER_VERSION.to_le_bytes());
    record.put(6, &HEADER_REVISION.to_le_bytes());
    record.put(layout.block_magic_field, BLOCK_MAGIC);
    record.word(layout.block_magic_field + 4, BLOCK_VERSION);
    record.word(layout.driver_model_version, DRIVER_MODEL_VERSION);
    layout.always_set.iter().for_each(|&field| record.word(field, 1));
    let windows = [WINDOWS_INFO_SIZE, WINDOWS_MAJOR, WINDOWS_MINOR, WINDOWS_BUILD, WINDOWS_PLATFORM_NT];
    record.words(layout.windows_version, &windows);
    record.put(layout.windows_suite, &WINDOWS_SUITE.to_le_bytes());
    record.put(layout.windows_suite + 2, &[WINDOWS_WORKSTATION]);
}

fn put_engines<R: Rm>(
    record: &mut Record,
    layout: &RecordLayout,
    card: &mut CardReader<'_, R>,
    nodes: &[Node],
    copy_node_flags: Option<u32>,
) -> Result<(), RmError> {
    for instance in 0..VIDEO_DECODE_INSTANCES {
        let at = layout.video_decode_caps + instance as usize * VIDEO_DECODE_CAPS_SIZE;
        let caps =
            card.instance(VIDEO_DECODE_CAPS, instance, VIDEO_DECODE_INSTANCE_AT, VIDEO_DECODE_CAPS_SIZE);
        record.put(at, &caps);
    }
    for instance in 0..JPEG_INSTANCES {
        let at = layout.jpeg_caps + instance as usize * JPEG_CAPS_SIZE;
        record.put(at, &card.instance(JPEG_CAPS, instance, JPEG_INSTANCE_AT, JPEG_CAPS_SIZE));
    }
    record.put(layout.dma_caps, &card.read(DMA_CAPS, &DMA_CAPS_PARAMS)?[4..5]);
    record.word(layout.node_count, nodes.len() as u32);
    for (ordinal, node) in nodes.iter().enumerate() {
        record.put(layout.node_entries + ordinal * NODE_ENTRY_SIZE, &node_entry(node));
        if node.copy_engine != 0 {
            let at = layout.node_records + ordinal * RECORD_NODE_STRIDE;
            let physical = card.copy_engine_mask(node.copy_engine)?;
            let capabilities = match copy_node_flags {
                Some(flags) => flags,
                None => card.copy_engine_caps(node.copy_engine)?,
            };
            record.word(at, copy_record_flags(node, capabilities));
            record.word(at + NODE_ENGINE_COUNT_FIELD, physical.count_ones());
            record.word(at + NODE_COPY_ENGINE_FIELD, node.copy_engine);
        }
    }
    Ok(())
}

/// Some SoCs omit chipset, bus or framebuffer properties. Only an explicit
/// "not supported" means absent. Report other errors to the caller.
fn optional<T>(answer: Result<T, RmError>, absent: impl FnOnce() -> T) -> Result<T, RmError> {
    match answer {
        Err(RmError::Refused { status: crate::rm::STATUS_NOT_SUPPORTED, .. }) => Ok(absent()),
        other => other,
    }
}

/// What the guest's video runtimes choose from: the generation's classes, and the engines they may use.
fn put_video(record: &mut Record, layout: &RecordLayout, generation: &Generation, nodes: &[Node]) {
    let flags = &generation.video_record_flags;
    let mut caps = flags.caps;
    caps[3] |= class_word(generation);
    record.words(layout.video_caps, &caps);
    let engines = |kind: u32| {
        nodes.iter().filter(move |node| node.engine == kind).filter_map(|node| Some(node.video?.0))
    };
    record.put(layout.decoder_flags, &[flags.decoder_byte(engines(ENGINE_VIDEO_DECODE))]);
    record.put(layout.encoder_flags, &[flags.encoder_byte(engines(ENGINE_VIDEO_ENCODE))]);
}

/// The framebuffer table, with the fields the RM leaves for another OS filled in.
fn windows_memory_table<R: Rm>(card: &mut CardReader<'_, R>) -> Result<Framebuffer, RmError> {
    let mut values = [None; FRAMEBUFFER_ENTRIES as usize];
    for (index, value) in values.iter_mut().enumerate() {
        *value = optional(card.entry(FRAMEBUFFER_INFO, index as u32).map(Some), || None)?;
    }
    let bar1 = values[FB_BAR1 as usize].unwrap_or_default();
    let changes = [
        (FB_RECLAIMABLE, 0),
        (FB_BAR1_AVAILABLE, bar1),
        (FB_BAR1_CONTIGUOUS, bar1),
        (FB_MAILBOX[0], MAILBOX_SIZE * MAILBOX_PEERS),
        (FB_MAILBOX[1], MAILBOX_SIZE),
        (FB_MAILBOX[2], MAILBOX_BAR1_LIMIT),
    ];
    for (index, new) in changes {
        values[index as usize] = Some(new);
    }
    Ok(values)
}

fn put_cpu<R: Rm>(
    record: &mut Record,
    layout: &RecordLayout,
    card: &mut CardReader<'_, R>,
    host: &HostFacts,
) -> Result<(), RmError> {
    let mut cpu = optional(card.read(CPU_INFO, &[]), || vec![0; CPU_KEPT])?;
    cpu.truncate(CPU_KEPT);
    let capabilities = word(&cpu, CPU_CAPS_FIELD) | if host.has_avx { CPU_CAP_AVX } else { 0 };
    cpu[CPU_CAPS_FIELD..CPU_CAPS_FIELD + 4].copy_from_slice(&capabilities.to_le_bytes());
    cpu[CPU_CAPS_FIELD + 4..CPU_CAPS_FIELD + 8].copy_from_slice(&host.cpu_megahertz.to_le_bytes());
    record.put(layout.cpu, &cpu);
    let short = [&cpu[0..1], &cpu[4..7], &cpu[8..12]].concat();
    record.put(layout.cpu_short, &short);
    let megabytes = u32::try_from(host.total_ram_kib / 1024).unwrap_or(u32::MAX);
    layout.ram_megabytes.iter().for_each(|&field| record.word(field, megabytes));
    Ok(())
}

fn shader_set(generation: &Generation, sm_version: u32) -> Result<u32, Refusal> {
    let known = generation.shader_sets.iter().find(|set| set.0 == sm_version);
    known
        .map(|set| set.1)
        .ok_or_else(|| Refusal(format!("SM {sm_version:#x} has not been tested with this project.")))
}

fn put_tables<R: Rm>(
    record: &mut Record,
    layout: &RecordLayout,
    card: &mut CardReader<'_, R>,
    generation: &Generation,
) -> Result<(Table, Framebuffer), Refusal> {
    let mut graphics = Vec::with_capacity(GRAPHICS_ENTRIES as usize);
    for index in 0..GRAPHICS_ENTRIES {
        graphics.push((index, card.entry(GRAPHICS_INFO, index).map_err(card_failed)?));
    }
    record.table(layout.graphics_table, &graphics);
    let sm_version = graphics[GRAPHICS_SM_VERSION as usize].1;
    record.word(layout.shader_set, shader_set(generation, sm_version)?);
    let framebuffer = windows_memory_table(card).map_err(card_failed)?;
    let mut bus = Vec::with_capacity(BUS_ENTRIES as usize);
    for index in 0..BUS_ENTRIES {
        let left = BUS_ENTRIES_THAT_CLEAR.contains(&index);
        bus.push((
            index,
            if left { 0 } else { optional(card.entry(BUS_INFO, index), || 0).map_err(card_failed)? },
        ));
    }
    record.table(layout.bus_table, &bus);
    Ok((graphics, framebuffer))
}

/// Keep a whole row of TPCs through the highest active GPC, even where
/// parts of a row have been disabled. A population count can miss holes.
/// The record is already filled from RM. No extra control is sent on the
/// submission path. An inconsistent topology leaves the original pool alone.
pub(crate) fn shader_slots(layout: &RecordLayout, data: &[u8]) -> Option<u32> {
    // NV0080_CTRL_GR_INFO_INDEX_LITTER_NUM_{TPC_PER_GPC,SM_PER_TPC}.
    const TPCS: u32 = 0x17;
    const SMS: u32 = 0x20;
    let read = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let dimension = |index: u32| {
        let at = layout.graphics_table + index as usize * TABLE_ENTRY_SIZE;
        if read(at)? != index {
            return None;
        }
        read(at + 4)
    };
    let rows = dimension(GRAPHICS_GPC_COUNT)?;
    let columns = dimension(TPCS)?;
    let sms = dimension(SMS)?;
    let active = read(layout.gpc_mask)?;
    let span = u32::BITS - active.leading_zeros();
    if !(1..=32).contains(&rows)
        || !(1..=32).contains(&columns)
        || !(1..=2).contains(&sms)
        || span == 0
        || span > rows
    {
        return None;
    }
    for row in 0..rows {
        let mask = read(layout.tpc_masks + row as usize * 4)?;
        if (mask != 0) != (active & (1 << row) != 0) || u32::BITS - mask.leading_zeros() > columns {
            return None;
        }
    }
    Some(span * columns * sms)
}

/// Builds the record.
pub fn build<R: Rm>(
    layout: &RecordLayout,
    generation: &Generation,
    card: &mut CardReader<'_, R>,
    host: &HostFacts,
    nodes: &[Node],
) -> Result<Vec<u8>, Refusal> {
    build_with_memory(layout, generation, card, host, nodes, None).map(|(record, _)| record)
}

/// The same profile guides RM allocations, the adapter record and WDDM's segment answer.
pub(crate) fn build_with_memory<R: Rm>(
    layout: &RecordLayout,
    generation: &Generation,
    card: &mut CardReader<'_, R>,
    host: &HostFacts,
    nodes: &[Node],
    requested_share: Option<u64>,
) -> Result<(Vec<u8>, MemoryArchitecture), Refusal> {
    let mut record = Record { data: vec![0; layout.size] };
    put_fixed_fields(&mut record, layout);
    record.put(layout.system_ram, &(host.total_ram_kib << 10).to_le_bytes());
    put_engines(&mut record, layout, card, nodes, generation.copy_node_flags).map_err(card_failed)?;

    record.word(layout.gpu_id, card.gpu_id().map_err(card_failed)?);
    let pci = card.read(PCI_INFO, &[]).map_err(card_failed)?;
    let (device, subsystem, revision, extended) =
        (word(&pci, 0), word(&pci, 4), word(&pci, 8), word(&pci, 12));
    record.words(layout.pci, &[extended, subsystem, revision, device]);
    put_cpu(&mut record, layout, card, host).map_err(card_failed)?;

    let chipset = optional(card.read(CHIPSET_INFO, &[]), || vec![0; CHIPSET_INFO.1]).map_err(card_failed)?;
    record.put(layout.chipset, &chipset[0..4]);
    let bridge_vendor = u16::from_le_bytes([chipset[8], chipset[9]]);
    let bridge_device = u16::from_le_bytes([chipset[10], chipset[11]]);
    record.words(layout.host_bridge, &[u32::from(bridge_device), u32::from(bridge_vendor)]);
    record.put(layout.architecture, &card.read(ARCHITECTURE_INFO, &[]).map_err(card_failed)?[..12]);

    let caps = card.read(FRAMEBUFFER_CAPS, &[]).map_err(card_failed)?;
    record.put(layout.framebuffer_caps, &clear_bit(caps, FB_CLEARED_ON_ALLOCATION));
    let caps = card.read(FIFO_CAPS, &[]).map_err(card_failed)?;
    record.put(layout.fifo_caps, &clear_bit(caps, FIFO_NO_PIPELINED_PAGE_TABLE_BLIT));
    let caps = card.read(GRAPHICS_CAPS, &[]).map_err(card_failed)?;
    record.put(layout.graphics_caps, &caps[..GRAPHICS_CAPS_KEPT]);

    let (graphics, framebuffer) = put_tables(&mut record, layout, card, generation)?;

    let params = [0, UUID_AS_BINARY, 0].map(u32::to_le_bytes).concat();
    record.put(layout.uuid, &card.read(UUID, &params).map_err(card_failed)?[12..28]);
    record.put(layout.gpc_mask, &card.read(GPC_MASK, &[]).map_err(card_failed)?[16..20]);
    for gpc in 0..graphics[GRAPHICS_GPC_COUNT as usize].1 {
        let params = [&[0; 16][..], &gpc.to_le_bytes()].concat();
        let mask = card.read(TPC_MASK, &params).map_err(card_failed)?;
        record.put(layout.tpc_masks + gpc as usize * 4, &mask[20..24]);
    }
    record.put(layout.zcull, &card.read(ZCULL_INFO, &[]).map_err(card_failed)?);
    record.word(layout.ecid, card.entry(GPU_INFO, ECID_LOW).map_err(card_failed)?);
    record.word(layout.ecid + 4, card.entry(GPU_INFO, ECID_HIGH).map_err(card_failed)?);

    let memory = MemoryArchitecture::from_rm(
        framebuffer[FB_RAM_LOCATION as usize],
        framebuffer[FB_HEAP as usize].map(u64::from),
        framebuffer[FB_BAR1 as usize].unwrap_or_default(),
        host.total_ram_kib,
        requested_share,
    )?;
    let mut framebuffer: Table = (0..).zip(framebuffer.map(Option::unwrap_or_default)).collect();
    let sizes = match memory {
        MemoryArchitecture::Discrete { vram_bytes, .. } => {
            let ram = u64::from(framebuffer[FB_RAM as usize].1) << 10;
            let usable = u64::from(framebuffer[FB_USABLE as usize].1) << 10;
            [usable, vram_bytes, (host.total_ram_kib << 10) / 2, ram]
        }
        MemoryArchitecture::Unified { guest_share_bytes, .. } => {
            for (index, value) in &mut framebuffer {
                if let Some(replacement) = unified_fb_value(*index, guest_share_bytes, guest_share_bytes) {
                    *value = replacement;
                }
            }
            [guest_share_bytes, 0, guest_share_bytes, guest_share_bytes]
        }
    };
    record.table(layout.framebuffer_table, &framebuffer);
    record.put(layout.dedicated, &sizes[1].to_le_bytes());
    for (index, size) in sizes.into_iter().enumerate() {
        record.put(layout.memory + index * 8, &size.to_le_bytes());
        // Branch 617 mirrors just the low words here, including on cards over 4 GiB.
        // Never reconstruct a size or a budget from these compatibility fields.
        record.word(layout.memory_low + index * 4, size as u32);
    }

    put_video(&mut record, layout, generation, nodes);
    record.counted_words(layout.classes, &card.classes().map_err(card_failed)?)?;

    let (graphics_hertz, memory_hertz) = host.rated_clocks;
    let graphics_khz = (graphics_hertz / 1000) as u32;
    let memory_khz = (memory_hertz / 1000) as u32;
    record.words(layout.rated_clocks, &[graphics_khz, memory_khz, graphics_khz, graphics_khz]);
    record.words(layout.current_clocks, &[graphics_khz, memory_khz, graphics_khz]);
    record.words(layout.texture_limits, &TEXTURE_LIMITS);
    record.words(layout.adapter_id, &ADAPTER_ID);
    let name = card.text(NAME, 4).map_err(card_failed)?;
    record.put(layout.name, &utf16(&name));
    record.put(layout.short_name, card.text(SHORT_NAME, 0).map_err(card_failed)?.as_bytes());
    record.put(layout.registry_key, &utf16(DISPLAY_CLASS_KEY));
    record.word(layout.size_field, layout.size as u32);
    Ok((record.data, memory))
}

/// The same view for FB_GET_INFO_V2 escapes and the startup record. The
/// GPU can use this heap, but it does not occupy a dedicated PCI BAR.
pub(crate) fn unified_fb_value(index: u32, share: u64, free: u64) -> Option<u32> {
    let kib = |bytes| u32::try_from(bytes / 1024).unwrap_or(u32::MAX);
    match index {
        FB_RAM | FB_TOTAL_RAM | FB_HEAP | FB_MAPPABLE_HEAP | FB_USABLE => Some(kib(share)),
        FB_RAM_LOCATION => Some(MemoryArchitecture::SYS_SHARED),
        FB_HEAP_FREE | FB_LARGEST_FREE_REGION => Some(kib(free.min(share))),
        FB_BAR1 | FB_BAR1_AVAILABLE | FB_BAR1_CONTIGUOUS | FB_RECLAIMABLE => Some(0),
        index if FB_MAILBOX.contains(&index) => Some(0),
        _ => None,
    }
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{ADA, AMPERE, BLACKWELL, GUEST_617, HOST_615, TURING};
    use crate::rm::device::Device;
    use crate::rm::fake::FakeRm;
    use crate::rm::fake_card;

    #[test]
    fn unified_record_caps_mappable_heap_and_largest_free_region() {
        let mut rm = FakeRm::new();
        fake_card::install(&mut rm);
        rm.answer(FRAMEBUFFER_INFO.0, |params| {
            let value = match word(params, 4) {
                FB_HEAP => 0,
                FB_MAPPABLE_HEAP | FB_LARGEST_FREE_REGION => 128_u32 << 20,
                _ => return crate::rm::STATUS_NOT_SUPPORTED,
            };
            params[8..12].copy_from_slice(&value.to_le_bytes());
            0
        });
        let mut device = Device::open(rm, &HOST_615).unwrap();
        let mut card = CardReader::new(&mut device);
        let host =
            HostFacts { total_ram_kib: 128 << 20, has_avx: false, cpu_megahertz: 0, rated_clocks: (0, 0) };
        let layout = &GUEST_617.record;
        let (record, memory) =
            build_with_memory(layout, &BLACKWELL, &mut card, &host, &[], Some(8 << 30)).unwrap();
        assert_eq!(memory.unified_share(), Some(8 << 30));
        for index in [0x0A, 0x12] {
            let at = layout.framebuffer_table + index * TABLE_ENTRY_SIZE;
            assert_eq!(word(&record, at + 4), 8 << 20);
        }
        assert_eq!(unified_fb_value(0x0A, 8 << 30, 2 << 30), Some(8 << 20));
        assert_eq!(unified_fb_value(0x12, 8 << 30, 2 << 30), Some(2 << 20));
        assert_eq!(unified_fb_value(0x12, 8 << 30, 9 << 30), Some(8 << 20));
    }

    /// What native Windows gave each card in this word: the 5090's real record, and the class lists
    /// of the 3050 Laptop, 4080 and 1660 SUPER card reports (driver 621) put through the table.
    #[test]
    fn the_fourth_video_word_is_what_nvidias_driver_gives_each_generation() {
        assert_eq!(class_word(&BLACKWELL), 0x40_0030);
        assert_eq!(class_word(&AMPERE), 0x4_0001);
        assert_eq!(class_word(&ADA), 0x8_0001);
        assert_eq!(class_word(&TURING), 0x8000);
    }

    /// The guest's video library lays its programs out the Volta way only with a bit of this mask,
    /// and takes Hopper's shaders, which have none for SM 7.x or 8.x, with one of the second.
    #[test]
    fn every_generation_gets_the_volta_layout_and_only_blackwell_hoppers_shaders() {
        const VOLTA_LAYOUT: u32 = 0xFE_8000;
        const HOPPER_SHADERS: u32 = 0xF0_0000;
        for generation in [&BLACKWELL, &ADA, &AMPERE, &TURING] {
            assert_ne!(class_word(generation) & VOLTA_LAYOUT, 0, "{}", generation.name);
            let hopper = class_word(generation) & HOPPER_SHADERS != 0;
            assert_eq!(hopper, generation.name == "Blackwell", "{}", generation.name);
        }
    }

    #[test]
    fn each_turing_sm_version_has_its_own_shader_set() {
        assert_eq!(shader_set(&TURING, 0x703).ok(), Some(0x6000));
        assert_eq!(shader_set(&TURING, 0x705).ok(), Some(0x6001));
        assert!(shader_set(&TURING, 0x700).is_err());
    }

    #[test]
    fn an_sm_version_nobody_has_run_refuses() {
        assert!(shader_set(&BLACKWELL, BLACKWELL.shader_sets[0].0).is_ok());
        assert!(shader_set(&BLACKWELL, 0xFFF).is_err());
    }
}

#[cfg(test)]
mod topology_tests {
    use super::*;
    use crate::profile::GUEST_617;

    fn topology() -> Record {
        let layout = &GUEST_617.record;
        let mut r = Record { data: vec![0; layout.tpc_masks + 12 * 4] };
        r.table(layout.graphics_table, &[(0x14, 12), (0x17, 8), (0x20, 2)]);
        r.word(layout.gpc_mask, 0x7f);
        r.words(layout.tpc_masks, &[0x3f; 7]);
        r
    }

    #[test]
    fn cover_disabled_slots_without_charging_for_unused_rows() {
        let layout = &GUEST_617.record;
        let mut r = topology();
        assert_eq!(shader_slots(layout, &r.data), Some(112));
        r.word(layout.gpc_mask, 0x7d);
        r.word(layout.tpc_masks + 4, 0);
        r.word(layout.tpc_masks + 8, 0x81);
        assert_eq!(shader_slots(layout, &r.data), Some(112));
        r.table(layout.graphics_table, &[(0x20, 1)]);
        assert_eq!(shader_slots(layout, &r.data), Some(56));
    }

    #[test]
    fn incomplete_or_conflicting_topology_keeps_the_full_pool() {
        let l = &GUEST_617.record;
        assert_eq!(shader_slots(l, &[]), None);
        for (at, value) in [
            (l.gpc_mask, 0),
            (l.gpc_mask, 1 << 12),
            (l.tpc_masks, 0),
            (l.tpc_masks, 256),
            (l.tpc_masks + 28, 1),
            (l.graphics_table + 0x14 * 8 + 4, 33),
            (l.graphics_table + 0x17 * 8 + 4, 0),
            (l.graphics_table + 0x20 * 8 + 4, 3),
            (l.graphics_table + 0x17 * 8, 0),
        ] {
            let mut r = topology();
            r.word(at, value);
            assert_eq!(shader_slots(l, &r.data), None);
        }
    }
}
