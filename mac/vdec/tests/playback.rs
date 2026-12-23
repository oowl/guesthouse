// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Feed real B pictures to the sandboxed helper, in the order a demuxer sends them.
#![cfg(target_os = "macos")]

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Decoder(Child, UnixStream);

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const MAGIC: u32 = 0x43454456;
const OPEN: u32 = 1;
const DECODE: u32 = 2;
const FLUSH: u32 = 3;
const CLOSE: u32 = 4;
const DRAIN: u32 = 5;
const DISPLAY_ORDER: u32 = 1;

impl Decoder {
    fn start(name: &str) -> Self {
        Self::with_stderr(name, Stdio::inherit())
    }

    fn with_stderr(name: &str, stderr: Stdio) -> Self {
        let path = std::env::temp_dir().join(format!("vdec-{name}-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_guesthouse-vdec"))
            .arg("--socket")
            .arg(&path)
            .stderr(stderr)
            .spawn()
            .unwrap();
        let mut poll = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: listener owns the descriptor for the whole call.
        let ready = unsafe { libc::poll(&raw mut poll, 1, 5000) };
        std::fs::remove_file(path).unwrap();
        if ready != 1 {
            let _ = child.kill();
            let _ = child.wait();
            panic!("decoder did not connect");
        }
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Self(child, stream)
    }

    fn send(&mut self, cmd: u32, session: u32, pts: i64, extra: u32, au: &[u8]) {
        let time = pts.to_le_bytes();
        let header = [
            MAGIC,
            cmd,
            session,
            u32::try_from(au.len()).unwrap(),
            u32::from_le_bytes(time[..4].try_into().unwrap()),
            u32::from_le_bytes(time[4..].try_into().unwrap()),
            0,
            0,
            extra,
        ];
        self.1.write_all(&header.map(u32::to_le_bytes).concat()).unwrap();
        self.1.write_all(au).unwrap();
    }

    fn reply(&mut self) -> [u32; 9] {
        let mut words = [[0; 4]; 9];
        self.1.read_exact(words.as_flattened_mut()).unwrap();
        let header = words.map(u32::from_le_bytes);
        assert_eq!(header[0], MAGIC);
        header
    }

    fn open(&mut self, codec: u32) -> u32 {
        self.send(OPEN, DISPLAY_ORDER, 0, codec, &[]);
        let h = self.reply();
        assert_eq!((h[1], h[3], h[8]), (0x81, 0, DISPLAY_ORDER));
        h[2]
    }

    /// Whether this Mac decodes AV1 (from M3 on). One that does not says so, as an older vdec does.
    fn has_av1(&mut self) -> bool {
        self.send(OPEN, 0, 0, 4, &[]);
        let h = self.reply();
        if h[1] == 0x81 {
            assert!(self.command(h[2], CLOSE).is_empty());
            return true;
        }
        assert_eq!((h[1], h[2], h[3], h[8]), (0x84, 0, 0, 1));
        println!("no AV1 on this Mac: its test is left out");
        false
    }

    fn frames(&mut self, session: u32) -> Vec<(i64, u32, u32)> {
        let mut out = vec![];
        loop {
            let h = self.reply();
            assert_eq!(h[2], session);
            if h[1] == 0x83 {
                assert_eq!(h[3], 0);
                return out;
            }
            assert_eq!(h[1], 0x82, "{h:?}");
            let pts = i64::from(h[4]) | (i64::from(h[5]) << 32);
            assert_eq!(h[3], h[6] * h[7] * 3 / 2);
            let mut nv12 = vec![0; h[3] as usize];
            self.1.read_exact(&mut nv12).unwrap();
            out.push((pts, h[6], h[7]));
        }
    }

    fn command(&mut self, session: u32, cmd: u32) -> Vec<(i64, u32, u32)> {
        self.send(cmd, session, 0, 0, &[]);
        self.frames(session)
    }
}

// VideoToolbox Annex B. A white square moves across five 128x96 grey frames
// (PTS 0,4,2,1,3 in decode order), followed by a 192x128 IDR with new sets.
const H264: &[u8] = include_bytes!("resize.h264");
const HEVC: &[u8] = include_bytes!("resize.hevc");

#[test]
fn seek_drain_and_change_resolution_in_two_sessions() {
    let mut decoder = Decoder::start("play");
    let h264 = decoder.open(1);
    let hevc = decoder.open(2);
    // Pause both streams with a reference picture pending in each.
    let streams = [(h264, H264, [0, 166, 227, 267, 312, 343]), (hevc, HEVC, [0, 200, 254, 298, 335, 372])];
    for (id, clip, at) in streams {
        decoder.send(DECODE, id, 100, 1, &clip[..at[1]]);
        assert_eq!(decoder.frames(id), [(100, 128, 96)]);
        decoder.send(DECODE, id, 104, 1, &clip[at[1]..at[2]]);
        assert!(decoder.frames(id).is_empty());
    }
    assert!(decoder.command(h264, FLUSH).is_empty());
    assert!(decoder.command(h264, DRAIN).is_empty());
    assert_eq!(decoder.command(hevc, DRAIN), [(104, 128, 96)]);
    for (id, clip, at) in streams {
        let mut out = vec![];
        for (pair, pts) in at.windows(2).zip([-3, 1, -1, -2, 0]) {
            decoder.send(DECODE, id, pts, 0, &clip[pair[0]..pair[1]]);
            out.extend(decoder.frames(id));
        }
        // The new parameter sets reuse the old IDs. Old frames must leave before the new IDR.
        decoder.send(DECODE, id, 2, 0, &clip[at[5]..]);
        out.extend(decoder.frames(id));
        assert_eq!(
            out,
            [(-3, 128, 96), (-2, 128, 96), (-1, 128, 96), (0, 128, 96), (1, 128, 96), (2, 192, 128)]
        );
        assert!(decoder.command(id, DRAIN).is_empty());
        decoder.send(DECODE, id, -10, 0, &clip[..at[1]]);
        assert_eq!(decoder.frames(id), [(-10, 128, 96)]);
        assert!(decoder.command(id, DRAIN).is_empty());
        assert!(decoder.command(id, DRAIN).is_empty());
        // Rounding sample times to a coarser clock can give adjacent frames
        // equal PTS even when each has a nominal nonzero duration.
        let mut repeated = vec![];
        for (pair, pts) in at.windows(2).zip([0, 2, 1, 0, 1]) {
            decoder.send(DECODE, id, pts, 1, &clip[pair[0]..pair[1]]);
            repeated.extend(decoder.frames(id));
        }
        repeated.extend(decoder.command(id, DRAIN));
        assert_eq!(repeated.iter().map(|f| f.0).collect::<Vec<_>>(), [0, 0, 1, 1, 2]);
        assert!(decoder.command(id, CLOSE).is_empty());
    }
}

#[test]
fn full_range_and_main10_are_delivered_as_video_range_nv12() {
    // Black and white halves, neutral chroma. The sources use 0/255 and 64/940.
    let mut decoder = Decoder::start("colour");
    let full: &[u8] = include_bytes!("full.h264");
    let main10: &[u8] = include_bytes!("main10.hevc");
    // VP9 is limited range in both of its profiles here (16/235 and 64/940).
    let profile2: &[u8] = include_bytes!("profile2.vp9");
    let av1: &[u8] = include_bytes!("main10.av1");
    let with_av1 = decoder.has_av1();
    for (codec, clip) in [(1, full), (2, main10), (3, profile2), (4, av1)] {
        if codec == 4 && !with_av1 {
            continue;
        }
        let id = decoder.open(codec);
        decoder.send(DECODE, id, 0, 0, clip);
        let h = decoder.reply();
        assert_eq!((h[1], h[2], h[3], h[6], h[7]), (0x82, id, 192 * 128 * 3 / 2, 192, 128));
        let mut nv12 = vec![0u8; h[3] as usize];
        decoder.1.read_exact(&mut nv12).unwrap();
        let levels = [nv12[48], nv12[144], nv12[192 * 128], nv12[192 * 128 + 1]];
        println!("codec {codec} Y black/white and UV {levels:?}");
        for (actual, expected) in levels.into_iter().zip([16, 235, 128, 128]) {
            assert!(actual.abs_diff(expected) <= 2, "{levels:?}");
        }
        assert!(decoder.frames(id).is_empty());
        assert!(decoder.command(id, CLOSE).is_empty());
    }
}

// libvpx. The same grey 128x96 frames with the square: a key frame, a superframe of a hidden frame
// (to slot 2) and a shown one, a frame on its own. Then a key frame of 193x129.
const VP9: &[u8] = include_bytes!("hidden.vp9");
const VP9_AT: [usize; 5] = [0, 54, 103, 119, 177];

// libaom, and then through the guest's VA driver, which writes the headers. The same grey 128x96 frames
// with the square: a key frame, the fifth frame and the third (both hidden), the second, the fourth,
// the fifth again. Then a key frame of 193x129. Each unit starts with its sequence header.
const AV1: &[u8] = include_bytes!("hidden.av1");
const AV1_AT: [usize; 8] = [0, 57, 92, 126, 158, 190, 223, 265];
const AV1_SEQUENCE: usize = 12;

/// One DECODE: the command of its last answer and the frames before it.
fn one(decoder: &mut Decoder, id: u32, pts: i64, unit: &[u8]) -> (u32, Vec<(u32, u32, Vec<u8>)>) {
    decoder.send(DECODE, id, pts, 0, unit);
    let mut frames = vec![];
    loop {
        let h = decoder.reply();
        assert_eq!(h[2], id);
        if h[1] != 0x82 {
            assert_eq!(h[3], 0);
            return (h[1], frames);
        }
        assert_eq!(i64::from(h[4]) | (i64::from(h[5]) << 32), pts);
        // A chroma row holds pairs of samples, also where the picture's width is odd.
        assert_eq!(h[3], h[6] * h[7] + h[6].div_ceil(2) * 2 * h[7].div_ceil(2));
        let mut nv12 = vec![0; h[3] as usize];
        decoder.1.read_exact(&mut nv12).unwrap();
        frames.push((h[6], h[7], nv12));
    }
}

/// Where the white square begins in the row through its middle.
fn square(frame: &(u32, u32, Vec<u8>)) -> Option<usize> {
    let row = 48 * frame.0 as usize;
    frame.2[row..row + frame.0 as usize].iter().position(|luma| *luma > 180)
}

#[test]
fn vp9_gives_a_picture_for_every_unit_and_takes_a_new_size_at_a_key_frame() {
    let mut decoder = Decoder::start("vp9");
    let id = decoder.open(3);
    let at = VP9_AT;
    let unit = |n: usize| &VP9[at[n]..at[n + 1]];
    let (hidden, shown) = (&VP9[54..54 + 27], &VP9[54 + 27..54 + 45]);
    // As a demuxer hands it over: the superframe is one picture, the shown one.
    let mut whole = vec![];
    for n in 0..4 {
        let (end, mut frames) = one(&mut decoder, id, n as i64, unit(n));
        assert_eq!((end, frames.len()), (0x83, 1), "unit {n}");
        whole.push(frames.remove(0));
    }
    assert_eq!(
        whole.iter().map(|f| (f.0, f.1)).collect::<Vec<_>>(),
        [(128, 96), (128, 96), (128, 96), (193, 129)]
    );
    assert_eq!(whole.iter().map(square).collect::<Vec<_>>(), [Some(12), Some(16), Some(20), Some(12)]);
    // As a VA-API program does: frame by frame, a picture for the hidden one too. Time starts again.
    let mut split = vec![];
    // show_existing_frame of slot 2, as a frame of its own.
    for (n, frame) in [unit(0), hidden, shown, unit(2), &[0x8a]].into_iter().enumerate() {
        let (end, mut frames) = one(&mut decoder, id, n as i64 - 9, frame);
        assert_eq!((end, frames.len()), (0x83, 1), "frame {n}");
        split.push(frames.remove(0));
    }
    assert!(split[0] == whole[0] && split[2] == whole[1] && split[3] == whole[2]);
    assert!(split[4] == split[1] && square(&split[1]) > square(&split[3]));
    assert!(decoder.command(id, DRAIN).is_empty());
    assert!(decoder.command(id, FLUSH).is_empty());
    assert!(decoder.command(id, CLOSE).is_empty());
}

#[test]
fn vp9_says_error_until_a_whole_frame_when_a_reference_is_missing() {
    let mut decoder = Decoder::start("vp9-lost");
    let id = decoder.open(3);
    let at = VP9_AT;
    let unit = |n: usize| &VP9[at[n]..at[n + 1]];
    let is_error = |decoder: &mut Decoder, what: &str, unit: &[u8]| {
        assert_eq!(one(decoder, id, 0, unit), (0x84, vec![]), "{what}");
    };
    let is_picture = |decoder: &mut Decoder, what: &str, unit: &[u8]| {
        let (end, frames) = one(decoder, id, 0, unit);
        assert_eq!((end, frames.len()), (0x83, 1), "{what}");
    };
    is_error(&mut decoder, "a session that starts in the middle", unit(1));
    is_error(&mut decoder, "nothing to show yet", &[0x8a]);
    is_picture(&mut decoder, "a key frame", unit(0));
    is_picture(&mut decoder, "and what builds on it", unit(1));
    // The same frame, but with a size of its own (no size taken from a reference): 130x96.
    // 86 00 40 92 .. is refresh 1, references 0 to 2, then the bit "size as reference 0".
    let scaled = [0x86, 0x00, 0x40, 0x90, 0x01, 0x02, 0x00, 0xbe, 0, 0, 0, 0];
    is_error(&mut decoder, "a frame of another size than its references", &scaled);
    is_error(&mut decoder, "a frame after one that was not decoded", unit(2));
    is_picture(&mut decoder, "the next key frame", unit(3));
    is_error(&mut decoder, "a frame for the size before", &[scaled.as_slice(), &[0; 8]].concat());
    is_picture(&mut decoder, "back to the first size", unit(0));
    is_error(&mut decoder, "a key frame without its data", &unit(0)[..12]);
    is_error(&mut decoder, "and what builds on it", unit(1));
    is_picture(&mut decoder, "a key frame again", unit(0));
    is_picture(&mut decoder, "and what builds on that", unit(1));
    assert!(decoder.command(id, CLOSE).is_empty());
}

#[test]
fn av1_gives_the_picture_of_a_units_last_frame() {
    let mut decoder = Decoder::start("av1");
    if !decoder.has_av1() {
        return;
    }
    let id = decoder.open(4);
    let unit = |n: usize| &AV1[AV1_AT[n]..AV1_AT[n + 1]];
    let mut each = vec![];
    for n in 0..7 {
        let (end, mut frames) = one(&mut decoder, id, n as i64, unit(n));
        assert_eq!((end, frames.len()), (0x83, 1), "unit {n}");
        each.push(frames.remove(0));
    }
    assert!(each[..6].iter().all(|f| (f.0, f.1) == (128, 96)));
    assert_eq!((each[6].0, each[6].1), (193, 129));
    let squares: Vec<_> = each[..6].iter().map(square).collect();
    assert_eq!(squares, [12, 28, 20, 16, 24, 28].map(Some));
    // Two frames in one DECODE, as a guest sends one again that now goes to a slot: one picture.
    let both = [unit(1), &unit(2)[AV1_SEQUENCE..]].concat();
    for (n, unit) in [(0, unit(0)), (2, &both), (3, unit(3)), (4, unit(4)), (5, unit(5))] {
        let (end, frames) = one(&mut decoder, id, n as i64 - 9, unit);
        assert_eq!((end, frames.len()), (0x83, 1), "unit {n} again");
        assert!(frames[0] == each[n], "unit {n} again");
    }
    assert!(decoder.command(id, DRAIN).is_empty());
    assert!(decoder.command(id, CLOSE).is_empty());
}

#[test]
fn av1_says_error_until_a_whole_frame_when_a_reference_is_missing() {
    let mut decoder = Decoder::start("av1-lost");
    if !decoder.has_av1() {
        return;
    }
    let id = decoder.open(4);
    let unit = |n: usize| &AV1[AV1_AT[n]..AV1_AT[n + 1]];
    let is_error = |decoder: &mut Decoder, what: &str, unit: &[u8]| {
        assert_eq!(one(decoder, id, 0, unit), (0x84, vec![]), "{what}");
    };
    let is_picture = |decoder: &mut Decoder, what: &str, unit: &[u8]| {
        let (end, frames) = one(decoder, id, 0, unit);
        assert_eq!((end, frames.len()), (0x83, 1), "{what}");
    };
    is_error(&mut decoder, "a session that starts in the middle", unit(1));
    is_picture(&mut decoder, "a key frame", unit(0));
    is_picture(&mut decoder, "and what builds on it", unit(1));
    is_error(&mut decoder, "a frame without a sequence header", &unit(2)[AV1_SEQUENCE..]);
    is_error(&mut decoder, "a frame after one that was not decoded", unit(2));
    is_picture(&mut decoder, "the next key frame", unit(6));
    is_error(&mut decoder, "a frame of the sequence before", unit(1));
    is_picture(&mut decoder, "back to the first sequence", unit(0));
    is_error(
        &mut decoder,
        "a frame of another sequence",
        &[&unit(6)[..AV1_SEQUENCE], &unit(1)[AV1_SEQUENCE..]].concat(),
    );
    is_picture(&mut decoder, "a key frame again", unit(0));
    is_picture(&mut decoder, "and what builds on that", unit(1));
    assert!(decoder.command(id, CLOSE).is_empty());
}

#[test]
fn a_replacement_decoder_needs_a_new_session_and_keyframe() {
    let mut old = Decoder::start("old");
    let id = old.open(1);
    old.send(DECODE, id, 0, 1, &H264[..166]);
    assert_eq!(old.frames(id), [(0, 128, 96)]);
    old.send(DECODE, id, 4, 1, &H264[166..227]);
    assert!(old.frames(id).is_empty());
    old.0.kill().unwrap();
    old.0.wait().unwrap();
    assert_eq!(old.1.read(&mut [0]).unwrap(), 0);

    let mut new = Decoder::start("new");
    new.send(DRAIN, id, 0, 0, &[]);
    let h = new.reply();
    assert_eq!((h[1], h[2], h[8]), (0x84, id, 2));
    let fresh = new.open(1);
    new.send(DECODE, fresh, 10, 1, &H264[..166]);
    assert_eq!(new.frames(fresh), [(10, 128, 96)]);
    assert!(new.command(fresh, DRAIN).is_empty());
    assert!(new.command(fresh, CLOSE).is_empty());
}

#[test]
fn consecutive_h264_picture_numbers_do_not_wait_for_the_level_limit() {
    // VideoToolbox High profile, no VUI restriction, no B pictures. The
    // level permits a much larger DPB than these three frames need.
    let mut decoder = Decoder::start("low-delay");
    let id = decoder.open(1);
    let clip = include_bytes!("low-delay.h264");
    for (pair, pts) in [0, 1350, 2357, clip.len()].windows(2).zip([0, 0, 5]) {
        decoder.send(DECODE, id, pts, 1, &clip[pair[0]..pair[1]]);
        assert_eq!(decoder.frames(id), [(pts, 128, 96)]);
    }
    assert!(decoder.command(id, DRAIN).is_empty());
}

#[test]
fn the_media_type_alone_can_supply_the_parameter_sets() {
    let mut decoder = Decoder::start("sets");
    for (codec, clip, split, end) in [(1, H264, 23, 166), (2, HEVC, 73, 200)] {
        for mark in [51, 52] {
            decoder.send(OPEN, DISPLAY_ORDER | 4, mark, codec, &clip[..split]);
            let h = decoder.reply();
            assert_eq!((h[1], h[3], h[4], h[8]), (0x81, 0, mark as u32, DISPLAY_ORDER | 4));
            decoder.send(DECODE, h[2], 123, 1, &clip[split..end]);
            assert_eq!(decoder.frames(h[2]), [(123, 128, 96)]);
        }
    }
    decoder.send(OPEN, 4, 0, 1, &vec![0; 3 * 4 * (2048 + 4) + 1]);
    let h = decoder.reply();
    assert_eq!((h[1], h[2], h[8]), (0x84, 0, 5));
    decoder.open(1);
}

#[test]
#[ignore = "set VDEC_TEST_STREAMS to the directory of indexed 1080p and 2160p kit streams"]
fn first_picture_in_the_sandbox() {
    let dir = std::path::PathBuf::from(std::env::var_os("VDEC_TEST_STREAMS").unwrap());
    assert_ne!(std::env::var("GUESTHOUSE_JAIL").as_deref(), Ok("off"));
    let mut decoder = Decoder::with_stderr("first", Stdio::piped());
    println!("decoder pid {}", decoder.0.id());
    for (codec, name) in [(1, "h264"), (2, "hevc")] {
        for (w, h) in [(1920, 1080), (3840, 2160)] {
            let path = dir.join(format!("{name}-{h}.bin"));
            let index = std::fs::read_to_string(path.with_extension("bin.idx")).unwrap();
            let size: usize = index.split_whitespace().nth(1).unwrap().parse().unwrap();
            let mut first = vec![0; size];
            std::fs::File::open(path).unwrap().read_exact(&mut first).unwrap();
            let id = decoder.open(codec);
            decoder.send(DECODE, id, 42, 0, &first);
            let mut pictures = decoder.frames(id);
            pictures.extend(decoder.command(id, DRAIN));
            assert_eq!(pictures, [(42, w, h)]);
            println!("{name} {w}x{h} first picture OK");
            assert!(decoder.command(id, CLOSE).is_empty());
        }
    }
    decoder.0.kill().unwrap();
    decoder.0.wait().unwrap();
    let mut log = String::new();
    decoder.0.stderr.take().unwrap().read_to_string(&mut log).unwrap();
    eprint!("{log}");
    for session in 1..=4 {
        assert!(log.contains(&format!("session {session}: hardware yes")));
    }
}
