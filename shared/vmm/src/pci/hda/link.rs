// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The sound card's way out: packets to `guesthouse-kosm-helper sound-helper`, which has the host's sound.
//! The VMM connects before its jail and never waits for the other end.

use super::SoundEnd;
use super::codec::Format;
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PLAY: u8 = 1;
const RECORD: u8 = 2;
const HEADER: usize = 4;
/// A chunk of a stream in one channel becomes twice as long in two.
const LONGEST_PACKET: usize = HEADER + 2 * super::stream::CHUNK;
/// The helper lets go of the microphone when it isn't asked for half a second.
const ASK_EVERY: Duration = Duration::from_millis(100);
/// A tenth of a second of the microphone, stereo. What is older than that is left out.
const MOST_HEARD: usize = 19_200;
/// And 10 ms, which are waited for before the guest hears it, as it comes in parts of that length.
const SPARE_HEARD: usize = 1920;

#[derive(Default)]
struct Microphone {
    asked: Option<Instant>,
    heard: VecDeque<u8>,
    is_flowing: bool,
}

pub struct SoundLink {
    socket: OwnedFd,
    microphone: Mutex<Microphone>,
}

impl SoundLink {
    pub fn connect(path: &Path) -> io::Result<Self> {
        // SAFETY: an address of zeroes is a valid one of no family, and it is filled in below.
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let name = path.as_os_str().as_bytes();
        if name.len() >= address.sun_path.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the socket's path is too long"));
        }
        for (to, from) in address.sun_path.iter_mut().zip(name) {
            *to = *from as libc::c_char;
        }
        // SAFETY: plain calls on a descriptor that is owned from here on, with an address of the size given.
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let socket = OwnedFd::from_raw_fd(fd);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let size = size_of_val(&address) as libc::socklen_t;
            if libc::connect(fd, (&raw const address).cast(), size) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self::over(socket))
        }
    }

    fn over(socket: OwnedFd) -> Self {
        Self { socket, microphone: Mutex::default() }
    }

    /// What the helper has no room for is lost, as the guest's clock goes on.
    fn send(&self, packet: &[u8]) {
        // SAFETY: the packet's own length is given.
        unsafe {
            libc::send(
                self.socket.as_raw_fd(),
                packet.as_ptr().cast(),
                packet.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            );
        }
    }

    fn receive(&self, packet: &mut [u8]) -> usize {
        // SAFETY: the packet's own length bounds what is written to it.
        let size = unsafe {
            libc::recv(self.socket.as_raw_fd(), packet.as_mut_ptr().cast(), packet.len(), libc::MSG_DONTWAIT)
        };
        usize::try_from(size).unwrap_or(0)
    }
}

impl SoundEnd for SoundLink {
    fn play(&self, format: Format, samples: &[u8]) {
        let mut packet = [0; LONGEST_PACKET];
        packet[0] = PLAY;
        let to = &mut packet[HEADER..];
        let size = if format.channels == 1 {
            // The other end has two channels.
            for (sample, both) in samples.as_chunks::<2>().0.iter().zip(to.as_chunks_mut::<4>().0) {
                *both = [sample[0], sample[1], sample[0], sample[1]];
            }
            samples.len() * 2
        } else {
            to[..samples.len()].copy_from_slice(samples);
            samples.len()
        };
        self.send(&packet[..HEADER + size]);
    }

    fn record(&self, format: Format, samples: &mut [u8]) {
        let mut microphone = self.microphone.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let is_due = |asked: Instant| now.saturating_duration_since(asked) >= ASK_EVERY;
        if microphone.asked.is_none_or(is_due) {
            // After a while without recording, what is left is of then.
            if microphone.asked.is_none_or(|asked| now.saturating_duration_since(asked) > 5 * ASK_EVERY) {
                microphone.heard.clear();
            }
            microphone.asked = Some(now);
            self.send(&[RECORD, 0, 0, 0]);
        }
        let mut packet = [0; LONGEST_PACKET];
        loop {
            let size = self.receive(&mut packet);
            if size == 0 {
                break;
            }
            microphone.heard.extend(&packet[..size - size % 4]);
        }
        let late = microphone.heard.len().saturating_sub(MOST_HEARD);
        let late = late.next_multiple_of(4).min(microphone.heard.len());
        microphone.heard.drain(..late);
        let is_mono = format.channels == 1;
        let wanted = if is_mono { samples.len() * 2 } else { samples.len() };
        let least = if microphone.is_flowing { wanted } else { wanted + SPARE_HEARD };
        microphone.is_flowing = microphone.heard.len() >= least;
        if !microphone.is_flowing {
            return;
        }
        for sample in samples.as_chunks_mut::<2>().0 {
            sample.fill_with(|| microphone.heard.pop_front().unwrap_or(0));
            if is_mono {
                microphone.heard.drain(..2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONO: Format = Format { channels: 1 };
    const STEREO: Format = Format { channels: 2 };

    /// A link, and the helper's end of it.
    fn pair() -> (SoundLink, SoundLink) {
        let mut ends = [0; 2];
        // SAFETY: the call writes two descriptors into `ends`, and each is owned from here on.
        let [link, helper] = unsafe {
            assert_eq!(libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, ends.as_mut_ptr()), 0);
            ends.map(|end| OwnedFd::from_raw_fd(end))
        };
        (SoundLink::over(link), SoundLink::over(helper))
    }

    fn next(end: &SoundLink) -> Vec<u8> {
        let mut packet = [0; LONGEST_PACKET];
        let size = end.receive(&mut packet);
        packet[..size].to_vec()
    }

    #[test]
    fn a_whole_chunk_arrives_and_one_channel_is_heard_on_both() {
        let (link, helper) = pair();
        let chunk: Vec<u8> = (0..super::super::stream::CHUNK).map(|at| (at % 251) as u8).collect();
        link.play(STEREO, &chunk);
        let packet = next(&helper);
        assert_eq!((packet[0], &packet[HEADER..]), (PLAY, &chunk[..]));
        link.play(MONO, &chunk);
        let packet = next(&helper);
        assert_eq!(packet.len(), LONGEST_PACKET);
        for (sample, both) in chunk.as_chunks::<2>().0.iter().zip(packet[HEADER..].as_chunks::<4>().0) {
            assert_eq!((both[..2].as_array(), both[2..].as_array()), (Some(sample), Some(sample)));
        }
    }

    #[test]
    fn a_helper_that_takes_nothing_or_has_gone_holds_nobody_up() {
        let (link, helper) = pair();
        for _ in 0..1000 {
            link.play(STEREO, &[1; 4096]);
        }
        drop(helper);
        link.play(STEREO, &[1; 4096]);
        let mut samples = [0; 960];
        link.record(STEREO, &mut samples);
        assert_eq!(samples, [0; 960]);
    }

    #[test]
    fn the_microphone_is_asked_for_now_and_then_and_only_while_the_guest_records() {
        let (link, helper) = pair();
        assert!(next(&helper).is_empty());
        let mut samples = [0; 960];
        let started = Instant::now();
        while started.elapsed() < ASK_EVERY * 5 / 2 {
            link.record(STEREO, &mut samples);
        }
        let asked: Vec<_> =
            std::iter::repeat_with(|| next(&helper)).take_while(|got| !got.is_empty()).collect();
        assert_eq!(asked, vec![vec![RECORD, 0, 0, 0]; 3]);
    }

    #[test]
    fn the_guest_gets_whole_parts_of_the_newest_that_was_heard() {
        let (link, helper) = pair();
        let mut samples = [0; 960];
        link.record(STEREO, &mut samples);
        // Not enough for the whole part and a little more: all of it stays silent, and what there is waits.
        helper.send(&[7; 960]);
        link.record(STEREO, &mut samples);
        assert_eq!(samples, [0; 960]);
        helper.send(&[1, 2, 3, 4].repeat(480));
        link.record(STEREO, &mut samples);
        assert_eq!(samples, [7; 960]);
        // One channel is the first of the two.
        let mut mono = [0; 960];
        link.record(MONO, &mut mono);
        assert_eq!(mono[..], [1, 2].repeat(480));
        mono.fill(0);
        link.record(MONO, &mut mono);
        assert_eq!(mono, [0; 960], "nothing is left");
        // Three tenths of a second at once: the last tenth is kept.
        for tenth in 1..=3 {
            for _ in 0..10 {
                helper.send(&[tenth; 1920]);
            }
        }
        link.record(STEREO, &mut samples);
        assert_eq!(samples, [3; 960]);
    }
}
