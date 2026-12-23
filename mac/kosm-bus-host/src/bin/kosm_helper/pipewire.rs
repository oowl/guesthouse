// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The host's sound, through PipeWire's client library.
//!
//! The library is loaded when a machine with sound starts and never linked, so a PC without it only goes
//! without sound. Both streams are made and connected before the jail, as nothing can be opened after it,
//! and then only started and stopped.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub(super) const RATE: usize = 48_000;
const LIBRARY: &CStr = c"libpipewire-0.3.so.0";
const FRAME_BYTES: usize = 4;
/// About a third of a second. A power of two, for the ring's indexes.
const RING_FRAMES: usize = 1 << 14;
/// As long as PipeWire's own cycles are, so that it doesn't have to go faster for a VM.
const CYCLE: usize = 1024;
/// What is kept ready beyond a cycle, for a guest whose samples come unevenly.
const SPARE_FRAMES: usize = RATE / 50;
/// Between these it may move.
const LEAST_SPARE: usize = SPARE_FRAMES / 2;
const MOST_SPARE: usize = SPARE_FRAMES * 2;
/// In cycles.
const EVENED_OVER: usize = 32;
/// A frame less or more in a cycle shorter than this would be heard as another pitch.
const SHORTEST_STRETCH: usize = 256;
/// More than this ahead is a delay that is heard, so it is left out.
const MOST_AHEAD: usize = RATE / 10;
const CONNECT_PATIENCE: Duration = Duration::from_secs(3);

/// Frames of two 16-bit samples, from one thread to another without a lock, as one of them is PipeWire's
/// real-time thread.
pub(super) struct Ring {
    frames: Box<[AtomicU32]>,
    written: AtomicUsize,
    read: AtomicUsize,
}

impl Ring {
    fn new() -> Self {
        let frames = (0..RING_FRAMES).map(|_| AtomicU32::new(0)).collect();
        Self { frames, written: AtomicUsize::new(0), read: AtomicUsize::new(0) }
    }

    pub(super) fn waiting(&self) -> usize {
        self.written.load(Ordering::Acquire).wrapping_sub(self.read.load(Ordering::Acquire))
    }

    /// What finds no room is left out.
    pub(super) fn write(&self, samples: &[u8]) {
        let mut at = self.written.load(Ordering::Relaxed);
        let room = RING_FRAMES - self.waiting();
        for frame in samples.as_chunks::<FRAME_BYTES>().0.iter().take(room) {
            self.frames[at % RING_FRAMES].store(u32::from_ne_bytes(*frame), Ordering::Relaxed);
            at = at.wrapping_add(1);
        }
        self.written.store(at, Ordering::Release);
    }

    /// Fills as much of `samples` as there is, and returns how many frames that were.
    pub(super) fn read(&self, samples: &mut [u8]) -> usize {
        let count = self.waiting().min(samples.len() / FRAME_BYTES);
        self.read_as(&mut samples[..count * FRAME_BYTES], count);
        count
    }

    /// Fills `samples` with the next `count` frames, which are there. Where that isn't as many, they are
    /// drawn out or pressed together to fit.
    fn read_as(&self, samples: &mut [u8], count: usize) {
        let from = self.read.load(Ordering::Relaxed);
        let frame = |at: usize| {
            let frame =
                self.frames[from.wrapping_add(at) % RING_FRAMES].load(Ordering::Relaxed).to_ne_bytes();
            [[frame[0], frame[1]], [frame[2], frame[3]]].map(|sample| i32::from(i16::from_ne_bytes(sample)))
        };
        let places = samples.as_chunks_mut::<FRAME_BYTES>().0;
        let steps = places.len().saturating_sub(1).max(1);
        for (at, place) in places.iter_mut().enumerate() {
            let place_in = at * count.saturating_sub(1);
            let (before, past) = (place_in / steps, (place_in % steps) as i32);
            let mut found = frame(before);
            if past != 0 {
                let after = frame(before + 1);
                for (sample, after) in found.iter_mut().zip(after) {
                    *sample += (after - *sample) * past / steps as i32;
                }
            }
            let [left, right] = found.map(|sample| (sample as i16).to_ne_bytes());
            *place = [left[0], left[1], right[0], right[1]];
        }
        self.read.store(from.wrapping_add(count), Ordering::Release);
    }

    pub(super) fn skip(&self, frames: usize) {
        let frames = frames.min(self.waiting());
        self.read.fetch_add(frames, Ordering::AcqRel);
    }
}

/// How the speaker follows the guest, whose clock and the sound device's never go quite alike.
#[derive(Default)]
pub(super) struct Pace {
    is_flowing: AtomicBool,
    /// What a cycle leaves in the ring, evened out over the last ones.
    left: AtomicUsize,
}

impl Pace {
    /// Fills one cycle. The sound starts once there is a little more than the cycle, and after it has run
    /// dry it waits for that again, so a guest that is late is heard as one gap and not as many. A ring that
    /// slowly empties or fills is met with a frame less or more in a cycle, which can't be heard.
    pub(super) fn fill(&self, ring: &Ring, samples: &mut [u8]) {
        let frames = samples.len() / FRAME_BYTES;
        let wanted = frames + SPARE_FRAMES;
        let mut waiting = ring.waiting();
        if waiting > wanted + MOST_AHEAD {
            ring.skip(waiting - wanted);
            waiting = wanted;
        }
        if !self.is_flowing.load(Ordering::Relaxed) && waiting >= wanted {
            self.is_flowing.store(true, Ordering::Relaxed);
            self.left.store(SPARE_FRAMES * EVENED_OVER, Ordering::Relaxed);
        }
        if !self.is_flowing.load(Ordering::Relaxed) || waiting < frames + 1 {
            let got = if self.is_flowing.swap(false, Ordering::Relaxed) { ring.read(samples) } else { 0 };
            samples[got * FRAME_BYTES..].fill(0);
            return;
        }
        let sum = self.left.load(Ordering::Relaxed);
        let left = sum / EVENED_OVER;
        self.left.store(sum - left + (waiting - frames), Ordering::Relaxed);
        let count = match left {
            _ if frames < SHORTEST_STRETCH => frames,
            0..LEAST_SPARE => frames - 1,
            LEAST_SPARE..=MOST_SPARE => frames,
            _ => frames + 1,
        };
        ring.read_as(samples, count);
    }
}

// The library's types, as its headers have them. Those that are only pointed to are opaque.
type Loop = c_void;
type Stream = c_void;
type Properties = c_void;

#[repr(C)]
struct Chunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct Data {
    kind: u32,
    flags: u32,
    fd: i64,
    map_offset: u32,
    max_size: u32,
    data: *mut u8,
    chunk: *mut Chunk,
}

#[repr(C)]
struct SpaBuffer {
    metas_count: u32,
    datas_count: u32,
    metas: *mut c_void,
    datas: *mut Data,
}

#[repr(C)]
struct Buffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

type Unused = Option<unsafe extern "C" fn()>;

#[repr(C)]
struct Events {
    version: u32,
    before_process: [Unused; 7],
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    after_process: [Unused; 3],
}

const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<Chunk>() == 16 && size_of::<Data>() == 40 && size_of::<SpaBuffer>() == 24);
    assert!(
        offset_of!(Data, max_size) == 20 && offset_of!(Data, data) == 24 && offset_of!(Data, chunk) == 32
    );
    assert!(offset_of!(Buffer, requested) == 24 && size_of::<Buffer>() == 40);
    assert!(offset_of!(Events, process) == 64 && size_of::<Events>() == 96);
};

const EVENTS_VERSION: u32 = 2;
const INPUT: c_int = 0;
const OUTPUT: c_int = 1;
const ANY_NODE: u32 = u32::MAX;
/// Connected by the session, not yet started, with its buffers mapped, and served on the real-time thread.
const FLAGS: c_int = 1 | 1 << 1 | 1 << 2 | 1 << 4;
const PAUSED: c_int = 2;
const FAILED: c_int = -1;

macro_rules! library {
    ($($name:ident: $symbol:literal, fn($($argument:ty),*) $(-> $result:ty)?;)*) => {
        struct Library { $($name: unsafe extern "C" fn($($argument),*) $(-> $result)?,)* }

        impl Library {
            fn load() -> Result<Self, String> {
                // SAFETY: the name is a string that ends in a zero. The library is never unloaded.
                let library = unsafe { libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
                if library.is_null() {
                    return Err("PipeWire's client library is not installed".to_owned());
                }
                Ok(Self { $($name: {
                    // SAFETY: the library is loaded, and the name ends in a zero.
                    let found = unsafe { libc::dlsym(library, $symbol.as_ptr()) };
                    if found.is_null() {
                        return Err(format!("PipeWire's client library has no {:?}", $symbol));
                    }
                    // SAFETY: the signature is the one the library's headers give this function.
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($argument),*) $(-> $result)?>(found) }
                },)* })
            }
        }
    };
}

library! {
    init: c"pw_init", fn(*mut c_int, *mut *mut *mut c_char);
    loop_new: c"pw_thread_loop_new", fn(*const c_char, *const c_void) -> *mut Loop;
    loop_inner: c"pw_thread_loop_get_loop", fn(*mut Loop) -> *mut c_void;
    loop_start: c"pw_thread_loop_start", fn(*mut Loop) -> c_int;
    lock: c"pw_thread_loop_lock", fn(*mut Loop);
    unlock: c"pw_thread_loop_unlock", fn(*mut Loop);
    properties: c"pw_properties_new_string", fn(*const c_char) -> *mut Properties;
    stream_new: c"pw_stream_new_simple", fn(*mut c_void, *const c_char, *mut Properties, *const Events, *mut c_void) -> *mut Stream;
    connect: c"pw_stream_connect", fn(*mut Stream, c_int, u32, c_int, *mut *const c_void, u32) -> c_int;
    state: c"pw_stream_get_state", fn(*mut Stream, *mut *const c_char) -> c_int;
    set_active: c"pw_stream_set_active", fn(*mut Stream, bool) -> c_int;
    dequeue: c"pw_stream_dequeue_buffer", fn(*mut Stream) -> *mut Buffer;
    queue: c"pw_stream_queue_buffer", fn(*mut Stream, *mut Buffer) -> c_int;
}

/// What PipeWire's thread needs of a stream. It lives as long as the process.
struct Flow {
    library: Arc<Library>,
    stream: std::sync::atomic::AtomicPtr<Stream>,
    ring: Ring,
    pace: Pace,
    is_playback: bool,
}

unsafe extern "C" fn process(flow: *mut c_void) {
    // SAFETY: the pointer is the leaked `Flow` the stream was made with.
    let flow = unsafe { &*flow.cast::<Flow>() };
    let stream = flow.stream.load(Ordering::Acquire);
    if stream.is_null() {
        return;
    }
    // SAFETY: PipeWire calls this for its own live stream, and a buffer it hands out is whole and ours until
    // it is queued again. Its one block of data is mapped, as asked for when connecting.
    unsafe {
        let buffer = (flow.library.dequeue)(stream);
        if buffer.is_null() {
            return;
        }
        let inner = &*(*buffer).buffer;
        if inner.datas_count != 0 && !(*inner.datas).data.is_null() {
            let data = &*inner.datas;
            let (chunk, room) = (&mut *data.chunk, data.max_size as usize / FRAME_BYTES);
            if flow.is_playback {
                let asked = usize::try_from((*buffer).requested).unwrap_or(0);
                let frames = if asked == 0 { room } else { room.min(asked) };
                let samples = std::slice::from_raw_parts_mut(data.data, frames * FRAME_BYTES);
                flow.pace.fill(&flow.ring, samples);
                (chunk.offset, chunk.stride) = (0, FRAME_BYTES as i32);
                chunk.size = (frames * FRAME_BYTES) as u32;
            } else {
                let start = (chunk.offset as usize).min(data.max_size as usize);
                let size = (chunk.size as usize).min(data.max_size as usize - start);
                flow.ring.write(std::slice::from_raw_parts(data.data.add(start), size));
            }
        }
        (flow.library.queue)(stream, buffer);
    }
}

static EVENTS: Events = Events {
    version: EVENTS_VERSION,
    before_process: [None; 7],
    process: Some(process),
    after_process: [None; 3],
};

/// 16-bit stereo at 48 kHz as PipeWire's own notation has it: an object of keys, each with a value that is
/// its size, its type and itself, filled up to eight bytes.
fn format() -> Vec<u32> {
    const ID: u32 = 3;
    const INT: u32 = 4;
    const ARRAY: u32 = 13;
    const OBJECT: u32 = 15;
    let mut words = vec![0, OBJECT, 0x4_0003, 3];
    let of_one =
        [(1, ID, 1), (2, ID, 1), (0x1_0001, ID, 0x103), (0x1_0003, INT, RATE as u32), (0x1_0004, INT, 2)];
    for (key, kind, value) in of_one {
        words.extend([key, 0, 4, kind, value, 0]);
    }
    // Front left and front right.
    words.extend([0x1_0005, 0, 16, ARRAY, 4, ID, 3, 4]);
    words[0] = (words.len() as u32 - 2) * 4;
    words
}

/// A machine's name in PipeWire's notation, which has its own quotes.
fn quoted(name: &str) -> String {
    name.chars().filter(|letter| !letter.is_control() && !matches!(letter, '"' | '\\')).collect()
}

/// One stream, stopped until it is needed.
pub(super) struct Line {
    flow: &'static Flow,
    main_loop: *mut Loop,
    is_active: bool,
}

// SAFETY: the loop's pointer is only used with the loop's own lock held, which PipeWire has for this.
unsafe impl Send for Line {}

impl Line {
    pub(super) fn ring(&self) -> &Ring {
        &self.flow.ring
    }

    pub(super) fn is_active(&self) -> bool {
        self.is_active
    }

    pub(super) fn set_active(&mut self, is_active: bool) {
        if self.is_active == is_active {
            return;
        }
        self.is_active = is_active;
        let library = &self.flow.library;
        // SAFETY: the loop and the stream live as long as the process, and the loop's lock is held.
        unsafe {
            (library.lock)(self.main_loop);
            (library.set_active)(self.flow.stream.load(Ordering::Acquire), is_active);
            if !is_active {
                self.flow.ring.skip(self.flow.ring.waiting());
            }
            (library.unlock)(self.main_loop);
        }
    }
}

pub(super) struct Lines {
    pub(super) speaker: Line,
    pub(super) microphone: Option<Line>,
}

/// Where its client looks for the user's PipeWire, the first of these that is set.
const FOLDER_VARIABLES: [&str; 2] = ["PIPEWIRE_RUNTIME_DIR", "XDG_RUNTIME_DIR"];
const SOCKET: &str = "pipewire-0";

/// The user's PipeWire, if there is one.
pub(super) fn socket() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|folder| !folder.is_empty());
    let folder = FOLDER_VARIABLES.into_iter().find_map(set)?;
    Some(Path::new(&folder).join(SOCKET)).filter(|socket| socket.exists())
}

/// Connects to the user's PipeWire. Only for a process that has no other thread yet. `sink` is a device to play on in place of the default one.
pub(super) fn connect(name: &str, sink: Option<&str>, has_microphone: bool) -> Result<Lines, String> {
    // SAFETY: no other thread is there to read the environment. The client then takes its settings from
    // where it is installed, and not from the user's folders, which the jail doesn't open to it.
    unsafe { std::env::set_var("PIPEWIRE_NO_CONFIG", "true") };
    let library = Arc::new(Library::load()?);
    // SAFETY: the library allows no arguments, and the loop's name ends in a zero.
    let main_loop = unsafe {
        (library.init)(ptr::null_mut(), ptr::null_mut());
        (library.loop_new)(c"guesthouse-sound".as_ptr(), ptr::null())
    };
    // SAFETY: the loop is checked first.
    if main_loop.is_null() || unsafe { (library.loop_start)(main_loop) } < 0 {
        return Err("PipeWire's loop did not start".to_owned());
    }
    let speaker = line(&library, main_loop, name, sink, true)?;
    let microphone = if has_microphone { Some(line(&library, main_loop, name, None, false)?) } else { None };
    Ok(Lines { speaker, microphone })
}

fn line(
    library: &Arc<Library>,
    main_loop: *mut Loop,
    name: &str,
    device: Option<&str>,
    is_playback: bool,
) -> Result<Line, String> {
    let name = quoted(name);
    let category = if is_playback { "Playback" } else { "Capture" };
    let target = device.map(|device| format!(" target.object = \"{}\"", quoted(device))).unwrap_or_default();
    let properties = format!(
        "{{ media.type = Audio media.category = {category} media.role = Game media.name = \"{name}\" \
         application.name = Guesthouse application.icon-name = guesthouse node.name = \"Guesthouse {name}\" \
         node.latency = {CYCLE}/{RATE}{target} }}"
    );
    let text = |text: String| CString::new(text).map_err(|_| "a name with a zero in it".to_owned());
    let (properties, title) = (text(properties)?, text(format!("Guesthouse {name}"))?);
    let flow: &'static Flow = Box::leak(Box::new(Flow {
        library: Arc::clone(library),
        stream: Default::default(),
        ring: Ring::new(),
        pace: Pace::default(),
        is_playback,
    }));
    let format = format();
    let mut formats = [format.as_ptr().cast::<c_void>()];
    // SAFETY: the loop's lock is held for all of it. The strings and the format outlive the calls, which copy
    // them, and the events and the flow live as long as the process.
    let connected = unsafe {
        (library.lock)(main_loop);
        let properties = (library.properties)(properties.as_ptr());
        let data = ptr::from_ref(flow).cast_mut().cast();
        let inner = (library.loop_inner)(main_loop);
        let stream = (library.stream_new)(inner, title.as_ptr(), properties, &raw const EVENTS, data);
        flow.stream.store(stream, Ordering::Release);
        let direction = if is_playback { OUTPUT } else { INPUT };
        let connected = !stream.is_null()
            && (library.connect)(stream, direction, ANY_NODE, FLAGS, formats.as_mut_ptr(), 1) >= 0;
        (library.unlock)(main_loop);
        connected
    };
    let until = Instant::now() + CONNECT_PATIENCE;
    while connected && Instant::now() < until {
        // SAFETY: the stream is there, and the loop's lock is held.
        let state = unsafe {
            (library.lock)(main_loop);
            let state = (library.state)(flow.stream.load(Ordering::Acquire), ptr::null_mut());
            (library.unlock)(main_loop);
            state
        };
        match state {
            FAILED => break,
            PAUSED.. => return Ok(Line { flow, main_loop, is_active: false }),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    Err("PipeWire can't be reached".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(from: u32, count: u32) -> Vec<u8> {
        (from..from + count).flat_map(u32::to_ne_bytes).collect()
    }

    #[test]
    fn a_ring_gives_back_what_it_took_in_order_and_leaves_out_what_has_no_room() {
        let ring = Ring::new();
        let mut out = vec![0; 4000];
        for round in 0..50 {
            ring.write(&frames(round * 1000, 1000));
            assert_eq!(ring.read(&mut out), 1000);
            assert_eq!(out, frames(round * 1000, 1000), "round {round}");
        }
        ring.write(&frames(0, RING_FRAMES as u32 + 500));
        assert_eq!(ring.waiting(), RING_FRAMES);
        ring.skip(RING_FRAMES - 10);
        assert_eq!(ring.read(&mut out), 10);
        assert_eq!(out[..40], frames(RING_FRAMES as u32 - 10, 10));
    }

    #[test]
    fn a_cycle_waits_for_enough_and_leaves_out_what_is_late() {
        let (ring, pace) = (Ring::new(), Pace::default());
        let mut cycle = vec![1; 1024 * FRAME_BYTES];
        ring.write(&frames(1, 1024));
        pace.fill(&ring, &mut cycle);
        assert!(cycle.iter().all(|byte| *byte == 0), "not yet enough");
        ring.write(&frames(1025, SPARE_FRAMES as u32));
        pace.fill(&ring, &mut cycle);
        assert_eq!(cycle, frames(1, 1024));
        // Dry: what there is, then silence until there is enough again.
        pace.fill(&ring, &mut cycle);
        assert_eq!(cycle[..SPARE_FRAMES * FRAME_BYTES], frames(1025, SPARE_FRAMES as u32));
        assert!(cycle[SPARE_FRAMES * FRAME_BYTES..].iter().all(|byte| *byte == 0));
        ring.write(&frames(1, 1024));
        pace.fill(&ring, &mut cycle);
        assert!(cycle.iter().all(|byte| *byte == 0));
        // Far ahead: only the newest is kept.
        ring.write(&frames(1025, 12_000));
        pace.fill(&ring, &mut cycle);
        assert_eq!(cycle, frames(13_025 - (1024 + SPARE_FRAMES as u32), 1024));
    }

    /// A minute of a tone from a guest whose clock is off by so many parts in a million, in the
    /// uneven steps it comes in. Returns the largest step between two frames that are heard.
    fn largest_step(off_by: i64) -> i32 {
        const CYCLE: usize = 1024;
        let (ring, pace) = (Ring::new(), Pace::default());
        let mut cycle = vec![0; CYCLE * FRAME_BYTES];
        let (mut written, mut last, mut largest) = (0i64, None, 0);
        for at in 1..=(60 * RATE / CYCLE) as i64 {
            let due = at * CYCLE as i64 * (1_000_000 + off_by) / 1_000_000;
            // Up to 5 ms of it are late.
            let due = due - (at * 97) % 240;
            let samples = (written..due).flat_map(|at| {
                let sample = ((at as f64 / 100.0).sin() * 10_000.0) as i16;
                [sample.to_ne_bytes(), sample.to_ne_bytes()].concat()
            });
            ring.write(&samples.collect::<Vec<_>>());
            written = due;
            pace.fill(&ring, &mut cycle);
            for frame in cycle.as_chunks::<FRAME_BYTES>().0 {
                let sample = i32::from(i16::from_ne_bytes([frame[0], frame[1]]));
                if let Some(last) = last {
                    largest = largest.max(i32::abs(sample - last));
                }
                // Only from the first sound on, as it starts with silence.
                last = if last.is_some() || sample != 0 { Some(sample) } else { None };
            }
        }
        largest
    }

    #[test]
    fn a_guest_whose_clock_is_a_little_off_is_heard_without_a_gap() {
        for off_by in [0, 500, -500] {
            let largest = largest_step(off_by);
            assert!(largest <= 102, "{off_by} parts in a million: a step of {largest}");
        }
    }

    #[test]
    fn a_name_can_not_end_its_quotes() {
        assert_eq!(quoted("Office \"PC\"\\\n target = x"), "Office PC target = x");
    }
}
