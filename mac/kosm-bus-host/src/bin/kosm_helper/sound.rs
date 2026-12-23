// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `sound-helper`: plays what the VMM's sound card gives it, and hands it the microphone while the guest
//! records. The VMM has a socket to this program and none to the host's sound.
//!
//! A packet of the VMM's is a word for its kind and then, for [`PLAY`], samples: 16 bits, stereo, 48 kHz.
//! A packet to the VMM is samples alone.

use super::pipewire::{Line, Lines, RATE};
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

const PLAY: u8 = 1;
/// Said again and again while the guest records. The microphone is let go once it isn't.
const RECORD: u8 = 2;
const HEADER: usize = 4;
const LONGEST_PACKET: usize = HEADER + 8192;
/// How long a silent stream stays open, so that a pause between two sounds doesn't close it.
const PLAYBACK_LINGERS: Duration = Duration::from_secs(3);
const MICROPHONE_LINGERS: Duration = Duration::from_millis(500);
const WHILE_RECORDING: Duration = Duration::from_millis(5);
const WHILE_PLAYING: Duration = Duration::from_millis(500);

fn checked(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

/// The socket for the VMM, which only this user can reach.
pub(super) fn listen(path: &Path) -> io::Result<OwnedFd> {
    let _ = std::fs::remove_file(path);
    // SAFETY: an address of zeroes is a valid one of no family, and it is filled in below.
    let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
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
        let fd = checked(libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0))?;
        let fd = OwnedFd::from_raw_fd(fd);
        let size = mem::size_of_val(&address) as libc::socklen_t;
        checked(libc::bind(fd.as_raw_fd(), (&raw const address).cast(), size))?;
        checked(libc::listen(fd.as_raw_fd(), 1))?;
        Ok(fd)
    }
}

fn accept(listener: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: the listener is open, no address is asked for, and the new descriptor is owned at once.
    unsafe {
        let fd =
            checked(libc::accept4(listener, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC))?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// Whether the other end is a process of this user.
fn is_own(connection: RawFd) -> bool {
    let mut peer = libc::ucred { pid: 0, uid: u32::MAX, gid: 0 };
    let mut size = mem::size_of_val(&peer) as libc::socklen_t;
    // SAFETY: `peer` has room for the `size` bytes the call may write.
    let found = unsafe {
        libc::getsockopt(
            connection,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &raw mut size,
        )
    };
    // SAFETY: `getuid` can't fail.
    found == 0 && peer.uid == unsafe { libc::getuid() }
}

/// The next packet, or `None` when there was none for this long. An empty one is the connection's end.
fn receive(connection: RawFd, packet: &mut [u8], patience: Option<Duration>) -> io::Result<Option<usize>> {
    let patience = patience.map_or(-1, |time| time.as_millis() as libc::c_int);
    let mut waited = libc::pollfd { fd: connection, events: libc::POLLIN, revents: 0 };
    // SAFETY: one descriptor is polled, and the packet's own length bounds what is written to it.
    unsafe {
        if checked(libc::poll(&raw mut waited, 1, patience))? == 0 {
            return Ok(None);
        }
        let size = libc::recv(connection, packet.as_mut_ptr().cast(), packet.len(), 0);
        if size < 0 { Err(io::Error::last_os_error()) } else { Ok(Some(size as usize)) }
    }
}

/// Starts a line when it is used, and stops it once it hasn't been for a while.
struct Use {
    last: Option<Instant>,
    lingers: Duration,
}

impl Use {
    fn is_wanted(&self, now: Instant) -> bool {
        self.last.is_some_and(|last| now.saturating_duration_since(last) < self.lingers)
    }

    fn follow(&self, line: &mut Line, now: Instant) {
        line.set_active(self.is_wanted(now));
    }
}

/// Serves one VMM until it goes. With no lines there is no sound on this PC, and the guest's is dropped.
fn serve(connection: RawFd, lines: &mut Option<Lines>) {
    let mut packet = [0; LONGEST_PACKET];
    let mut heard = [0; RATE / 100 * 4];
    let mut played = Use { last: None, lingers: PLAYBACK_LINGERS };
    let mut recorded = Use { last: None, lingers: MICROPHONE_LINGERS };
    loop {
        let now = Instant::now();
        let patience = if recorded.is_wanted(now) {
            Some(WHILE_RECORDING)
        } else {
            played.is_wanted(now).then_some(WHILE_PLAYING)
        };
        let got = match receive(connection, &mut packet, patience) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) | Ok(Some(0)) => break,
            Ok(got) => got.map(|size| &packet[..size]),
        };
        let now = Instant::now();
        let Some(lines) = lines else { continue };
        match got {
            Some([PLAY, _, _, _, samples @ ..]) => {
                played.last = Some(now);
                lines.speaker.ring().write(samples);
            }
            Some([RECORD, ..]) => recorded.last = Some(now),
            _ => {}
        }
        played.follow(&mut lines.speaker, now);
        if let Some(microphone) = &mut lines.microphone {
            recorded.follow(microphone, now);
            while microphone.is_active() && microphone.ring().waiting() >= heard.len() / 4 {
                microphone.ring().read(&mut heard);
                // SAFETY: the buffer's own length is given. A VMM that doesn't read loses the samples.
                unsafe {
                    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
                    libc::send(connection, heard.as_ptr().cast(), heard.len(), flags);
                }
            }
        }
    }
    if let Some(lines) = lines {
        lines.speaker.set_active(false);
        if let Some(microphone) = &mut lines.microphone {
            microphone.set_active(false);
        }
    }
}

/// Serves one VMM after another.
pub(super) fn run(listener: &OwnedFd, mut lines: Option<Lines>) -> io::Result<()> {
    loop {
        match accept(listener.as_raw_fd()) {
            Ok(connection) if is_own(connection.as_raw_fd()) => serve(connection.as_raw_fd(), &mut lines),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn a_pc_without_sound_takes_everything_and_ends_with_the_vmm() {
        let mut ends = [0; 2];
        // SAFETY: the call writes two descriptors into `ends`, and each is owned from here on.
        let [vmm, helper] = unsafe {
            assert_eq!(libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, ends.as_mut_ptr()), 0);
            ends.map(|end| OwnedFd::from_raw_fd(end))
        };
        assert!(is_own(helper.as_raw_fd()));
        let serving = std::thread::spawn(move || serve(helper.as_raw_fd(), &mut None));
        // It only sends and receives whole packets, whatever kind of socket it is for.
        let vmm = UnixDatagram::from(vmm);
        for _ in 0..1000 {
            vmm.send(&[PLAY, 0, 0, 0, 1, 2, 3, 4]).unwrap();
            vmm.send(&[RECORD, 0, 0, 0]).unwrap();
            vmm.send(&[9]).unwrap();
        }
        vmm.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        assert!(vmm.recv(&mut [0; 16]).is_err(), "there is no microphone to hear");
        drop(vmm);
        serving.join().unwrap();
    }

    #[test]
    fn a_line_is_wanted_for_a_while_after_it_was_used() {
        let now = Instant::now();
        let mut played = Use { last: None, lingers: PLAYBACK_LINGERS };
        assert!(!played.is_wanted(now));
        played.last = Some(now);
        assert!(played.is_wanted(now + PLAYBACK_LINGERS / 2));
        assert!(!played.is_wanted(now + PLAYBACK_LINGERS));
    }
}
