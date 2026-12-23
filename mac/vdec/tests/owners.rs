// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The guest's port has one owner at a time. One that ends in the middle of a message must not cost
//! the next one its answer, and one that is only slow must not lose its message.
//!
//! The decoder is connected as in the app, by shared rings, to the host's own end of them. The test is
//! the guest's driver (guest/drivers/linux-kosm-bus/kosm_stream_ops.h) and the programs above it.
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::Ordering;
use std::thread::sleep;
use std::time::{Duration, Instant};

use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_VDEC_SIZE, KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_VDEC, KOSM_STREAM_RING_DATA_OFFSET,
    KOSM_STREAM_STATE_GUEST_CONN_OFF, KOSM_STREAM_STATE_HOST_CONN_OFF, KOSM_STREAM_VDEC_RX_DATA_SIZE,
    KOSM_STREAM_VDEC_RX_OFFSET, KOSM_STREAM_VDEC_TX_DATA_SIZE, KOSM_STREAM_VDEC_TX_OFFSET, KosmRingHdr,
};
use kosm_bus_host::{HostCallbacks, HostConfig, KOSM_BUS_HOST_SVC_STREAM, KosmBusHost};

const MAGIC: u32 = 0x43454456;
const OPEN: u32 = 1;
const DECODE: u32 = 2;
const RESET: u32 = 4;
const OK: u32 = 0x81;
const FRAME: u32 = 0x82;
const DONE: u32 = 0x83;
const ERR: u32 = 0x84;

/// A 128x96 IDR with its parameter sets, which are the first 23 bytes.
const IDR: &[u8] = include_bytes!("resize.h264").split_at(166).0;
const SETS: usize = 23;

struct Port {
    decoder: Child,
    host: KosmBusHost,
    shm: *mut u8,
    folder: PathBuf,
    /// Whether the guest's driver says when a program opens the port and when it has gone.
    tells: bool,
}

impl Drop for Port {
    fn drop(&mut self) {
        let _ = self.decoder.kill();
        let _ = self.decoder.wait();
        // SAFETY: mapped in start() with this size, and no reference to it outlives self.
        unsafe { libc::munmap(self.shm.cast(), KOSM_BUS_BAR4_VDEC_SIZE as usize) };
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn header(cmd: u32, session: u32, len: usize, mark: u32) -> Vec<u8> {
    let codec = u32::from(cmd == OPEN);
    let words = [MAGIC, cmd, session, u32::try_from(len).unwrap(), mark, 0, 128, 96, codec];
    words.map(u32::to_le_bytes).concat()
}

impl Port {
    fn start(name: &str, tells: bool) -> Self {
        let folder = std::env::temp_dir().join(format!("vdec-own-{name}-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let host = KosmBusHost::create(HostConfig {
            run_dir: folder.clone(),
            service_mask: KOSM_BUS_HOST_SVC_STREAM,
            callbacks: HostCallbacks::default(),
            fs: None,
            net: None,
            audio: None,
        })
        .unwrap();
        let size = KOSM_BUS_BAR4_VDEC_SIZE;
        let slice = host.slices().iter().find(|s| s.service_id == KOSM_BUS_SVC_STREAM && s.size == size);
        let fd = slice.unwrap().fd;
        // SAFETY: a new shared mapping of the whole of a descriptor that the host keeps open.
        let shm = unsafe {
            let access = libc::PROT_READ | libc::PROT_WRITE;
            libc::mmap(std::ptr::null_mut(), size as usize, access, libc::MAP_SHARED, fd, 0)
        };
        assert_ne!(shm, libc::MAP_FAILED);
        let decoder = Command::new(env!("CARGO_BIN_EXE_guesthouse-vdec"))
            .arg("--socket")
            .arg(folder.join("vdec.sock"))
            .spawn()
            .unwrap();
        let port = Self { decoder, host, shm: shm.cast(), folder, tells };
        let connected =
            || port.tx().svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !connected() {
            assert!(Instant::now() < deadline, "the decoder did not connect");
            sleep(Duration::from_millis(5));
        }
        port
    }

    fn ring(&self, offset: u32) -> &KosmRingHdr {
        // SAFETY: the offset is one of a ring in the mapping, all of whose fields are atomics.
        unsafe { &*self.shm.add(offset as usize).cast() }
    }

    fn tx(&self) -> &KosmRingHdr {
        self.ring(KOSM_STREAM_VDEC_TX_OFFSET)
    }

    fn data(&self, offset: u32, at: u64, size: u32) -> *mut u8 {
        let at = (at % u64::from(size)) as usize;
        // SAFETY: at is below the ring's size, and its data lie in the mapping.
        unsafe { self.shm.add((offset + KOSM_STREAM_RING_DATA_OFFSET) as usize + at) }
    }

    fn ring_bell(&self) {
        self.host.doorbell_kick(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_VDEC * 2, 1);
    }

    fn set_open(&self, open: bool) {
        if self.tells {
            self.tx().svc_state_store_u32(
                KOSM_STREAM_STATE_GUEST_CONN_OFF,
                u32::from(open),
                Ordering::Release,
            );
        }
        self.ring_bell();
    }

    fn write(&self, bytes: &[u8]) {
        let tx = self.tx();
        let head = tx.head.load(Ordering::Relaxed);
        let used = head - tx.tail.load(Ordering::Acquire);
        assert!(used + bytes.len() as u64 <= u64::from(KOSM_STREAM_VDEC_TX_DATA_SIZE));
        for (i, byte) in (0u64..).zip(bytes) {
            let at = self.data(KOSM_STREAM_VDEC_TX_OFFSET, head + i, KOSM_STREAM_VDEC_TX_DATA_SIZE);
            // SAFETY: inside the ring, and the decoder reads it only once head says so.
            unsafe { at.write_volatile(*byte) };
        }
        tx.head.store(head + bytes.len() as u64, Ordering::SeqCst);
        if tx.cons_sleeping.load(Ordering::SeqCst) != 0 {
            self.ring_bell();
        }
    }

    /// The next bytes from the decoder, or None if they do not come in time.
    fn read(&self, len: usize) -> Option<Vec<u8>> {
        let rx = self.ring(KOSM_STREAM_VDEC_RX_OFFSET);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut out = vec![];
        while out.len() < len {
            let tail = rx.tail.load(Ordering::Relaxed);
            if rx.head.load(Ordering::Acquire) == tail {
                if Instant::now() > deadline {
                    return None;
                }
                sleep(Duration::from_micros(200));
                continue;
            }
            let at = self.data(KOSM_STREAM_VDEC_RX_OFFSET, tail, KOSM_STREAM_VDEC_RX_DATA_SIZE);
            // SAFETY: a byte that the decoder has written and published.
            out.push(unsafe { at.read_volatile() });
            rx.tail.store(tail + 1, Ordering::Release);
        }
        Some(out)
    }

    fn reply(&self) -> Option<[u32; 9]> {
        let bytes = self.read(36)?;
        let mut words = [0; 9];
        for (word, four) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*four);
        }
        assert_eq!(words[0], MAGIC);
        Some(words)
    }

    /// A program opens the port and a session, and has a picture decoded.
    fn plays(&self, flags: u32, mark: u32, sets: &[u8]) {
        self.set_open(true);
        self.write(&header(OPEN, flags, sets.len(), mark));
        if !sets.is_empty() {
            self.write(sets);
        }
        let ok = self.reply().expect("no answer to OPEN");
        assert_eq!((ok[1], ok[4]), (OK, if flags & RESET != 0 { mark } else { 0 }));
        self.write(&header(DECODE, ok[2], IDR.len(), 7));
        self.write(IDR);
        self.picture(ok[2]);
    }

    fn picture(&self, session: u32) {
        let frame = self.reply().expect("no picture");
        assert_eq!((frame[1], frame[2], frame[6], frame[7]), (FRAME, session, 128, 96));
        self.read(frame[3] as usize).unwrap();
        assert_eq!(self.reply().unwrap()[1], DONE);
    }
}

/// What a program had written of a DECODE when it ended: of its header, or of 200000 bytes behind it.
/// The next program's OPEN completes 4, 7 or 13 bytes of a header to nonsense. The last one lacks less
/// than an OPEN is long, so that the next program's fills it and goes on.
fn cut_short() -> [Vec<u8>; 7] {
    let begun = |len: usize, there: usize| [header(DECODE, 1, len, 0), vec![0x55; there]].concat();
    let header = |there: usize| begun(200_000, 0)[..there].to_vec();
    [header(4), header(7), header(10), header(13), header(36), begun(200_000, 1000), begun(1010, 1000)]
}

#[test]
fn the_next_program_is_answered_when_the_driver_tells() {
    let port = Port::start("tells", true);
    for (mark, cut) in (1..).zip(cut_short()) {
        port.plays(RESET, mark, &[]);
        port.write(&cut);
        port.set_open(false);
        sleep(Duration::from_millis(100));
        // It need not even say RESET, as an old guest does not.
        port.plays(0, 0, &[]);
        port.set_open(false);
    }
}

#[test]
fn the_next_program_is_answered_when_nobody_tells() {
    // Also what it looks like when it comes before the decoder has looked.
    let port = Port::start("silent", false);
    for sets in [&[][..], &IDR[..SETS]] {
        for (mark, cut) in (1..).zip(cut_short()) {
            port.plays(RESET, mark, &[]);
            port.write(&cut);
            port.set_open(false);
            port.set_open(true);
            port.write(&header(OPEN, RESET, sets.len(), 1000 + mark));
            sleep(Duration::from_millis(20));
            port.write(sets);
            // The last cut was a whole DECODE once more had come, and has its own answer first.
            let mut ok = port.reply().expect("no answer to OPEN");
            if ok[1] == ERR {
                ok = port.reply().expect("no answer to OPEN");
            }
            assert_eq!((ok[1], ok[4]), (OK, 1000 + mark));
            port.set_open(false);
        }
    }
}

#[test]
fn a_program_that_is_slow_keeps_its_message() {
    for tells in [true, false] {
        let port = Port::start(if tells { "slow" } else { "slow-silent" }, tells);
        port.set_open(true);
        port.write(&header(OPEN, RESET, 0, 9));
        let id = port.reply().unwrap()[2];
        let whole = [header(DECODE, id, IDR.len(), 7), IDR.to_vec()].concat();
        let mut from = 0;
        for to in [10, 36, 100, whole.len()] {
            port.write(&whole[from..to]);
            from = to;
            sleep(Duration::from_millis(500));
        }
        port.picture(id);
        // A unit that has an OPEN in it is a unit still: here as filler data.
        let filler = [&[0, 0, 0, 1, 12][..], &header(OPEN, RESET, 0, 5), &[0x80]].concat();
        let unit = [&filler, IDR].concat();
        port.write(&header(DECODE, id, unit.len(), 8));
        port.write(&unit[..60]);
        sleep(Duration::from_millis(500));
        port.write(&unit[60..]);
        port.picture(id);
    }
}
