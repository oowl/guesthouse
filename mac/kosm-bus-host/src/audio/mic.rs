// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host-private Unix microphone ingest (`<run_dir>/mic.sock`) for Kosm-Audio capture.
//!
//! Enforces strict host authority over microphone capture:
//! - Race-free `0600` sibling-temp bind + rename, rejecting existing symlinks/directories.
//! - Verifies the peer UID on every connection. Signed macOS builds also check
//!   the Team ID and signing ID with `LOCAL_PEERTOKEN` and `csops_audittoken`.
//! - Single active viewer connection at a time (additional connections are closed cleanly).
//! - Bounded `64 KiB` sample-aligned ring buffer (`MIC_PCM_BUF_CAP`) accepting 48 kHz mono
//!   `S16_LE` PCM, dropping oldest samples on overflow so a stalled guest never grows host RAM.
//! - Clean `Drop` closes any client and unlinks `mic.sock`.

use super::helper_proto::{reject_symlink_socket_path, resolve_socket_bind_path, set_sock_nosigpipe};
use super::peer_identity::verify_mic_peer;
use crate::shm::UnixStreamListener;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

/// Maximum buffered host-private microphone PCM bytes (64 KiB = 32,768 mono S16_LE samples
/// ≈ 682 ms at 48 kHz).
pub(super) const MIC_PCM_BUF_CAP: usize = 64 * 1024;
const MIC_SAMPLE_CAP: usize = MIC_PCM_BUF_CAP / 2;
const MIC_READ_CHUNK_BYTES: usize = 8 * 1024;
const MIC_MAX_READ_PER_TICK: usize = 256 * 1024;

/// Host-private listener and bounded PCM ring for `<run_dir>/mic.sock`.
pub(super) struct MicIngest {
    listener: UnixStreamListener,
    path: PathBuf,
    expected_uid: libc::uid_t,
    client: Option<OwnedFd>,
    samples: Box<[i16; MIC_SAMPLE_CAP]>,
    head: usize,
    len: usize,
    pending_byte: Option<u8>,
}

impl MicIngest {
    /// Binds `path` (e.g. `<run_dir>/mic.sock`) with `0600` permissions using race-free sibling
    /// temp + rename, rejecting symlinks, directories, non-sockets, and foreign-owned paths.
    pub(super) fn bind(path: PathBuf) -> io::Result<Self> {
        // SAFETY: `geteuid` is always safe to call.
        let my_uid = unsafe { libc::geteuid() };
        Self::bind_with_expected_uid(path, my_uid)
    }

    pub(super) fn bind_with_expected_uid(path: PathBuf, expected_uid: libc::uid_t) -> io::Result<Self> {
        let bind_path = resolve_socket_bind_path(&path);
        reject_symlink_socket_path(&bind_path, "mic socket", true)?;
        let listener = UnixStreamListener::bind_with_expected_uid(bind_path, expected_uid)?;
        set_sock_nosigpipe(listener.as_raw_fd())?;
        Ok(Self {
            listener,
            path,
            expected_uid,
            client: None,
            samples: Box::new([0i16; MIC_SAMPLE_CAP]),
            head: 0,
            len: 0,
            pending_byte: None,
        })
    }

    #[inline]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    #[inline]
    pub(super) fn listener_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    #[inline]
    pub(super) fn client_fd(&self) -> Option<RawFd> {
        self.client.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Host-private authority gate: `true` strictly while an authenticated host viewer
    /// holds `mic.sock` open.
    #[inline]
    pub(super) fn is_host_connected(&self) -> bool {
        self.client.is_some()
    }

    /// Accepts pending connections on `mic.sock`.
    ///
    /// Returns `Some(client_fd)` if a new active viewer was accepted (caller must register
    /// `client_fd` in `Poller`). Any extra connections while one viewer is already active
    /// are closed immediately and cleanly.
    pub(super) fn on_listener_readable(&mut self) -> Option<RawFd> {
        let mut accepted_fd = None;
        while let Ok(Some(peer_fd)) = self.listener.accept_nonblocking() {
            if self.client.is_some() {
                // Single active viewer client at a time: close additional peers cleanly.
                drop(peer_fd);
                continue;
            }
            if verify_mic_peer(peer_fd.as_raw_fd(), self.expected_uid).is_err()
                || set_sock_nosigpipe(peer_fd.as_raw_fd()).is_err()
            {
                drop(peer_fd);
                continue;
            }
            self.clear_buffer();
            let raw = peer_fd.as_raw_fd();
            self.client = Some(peer_fd);
            accepted_fd = Some(raw);
        }
        accepted_fd
    }

    /// Reads available raw 48 kHz mono `S16_LE` PCM bytes from the active viewer client into the
    /// bounded ring buffer (dropping oldest samples on overflow).
    ///
    /// Returns `true` if the client remains connected, or `false` if the client disconnected
    /// (in which case the client FD is closed and buffered PCM is immediately cleared).
    pub(super) fn on_client_readable(&mut self) -> bool {
        let Some(fd) = self.client.as_ref().map(AsRawFd::as_raw_fd) else {
            return false;
        };

        let mut buf = [0u8; MIC_READ_CHUNK_BYTES];
        let mut read_total = 0usize;
        while read_total < MIC_MAX_READ_PER_TICK {
            // SAFETY: `buf` is writable for `buf.len()` bytes; `fd` is non-blocking.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let count = n as usize;
                self.push_s16_le_bytes(&buf[..count]);
                read_total += count;
                continue;
            }
            if n == 0 {
                self.disconnect_client();
                return false;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => return true,
                _ => {
                    self.disconnect_client();
                    return false;
                }
            }
        }
        true
    }

    /// Pops up to `dst.len()` mono `S16_LE` samples from the host-private ring buffer.
    /// Returns `0` whenever `!self.is_host_connected()`.
    pub(super) fn pop_mono_s16(&mut self, dst: &mut [i16]) -> usize {
        if !self.is_host_connected() || dst.is_empty() || self.len == 0 {
            return 0;
        }
        let count = dst.len().min(self.len);
        let first = count.min(MIC_SAMPLE_CAP - self.head);
        let second = count - first;
        dst[..first].copy_from_slice(&self.samples[self.head..self.head + first]);
        if second > 0 {
            dst[first..count].copy_from_slice(&self.samples[..second]);
        }
        self.head = (self.head + count) % MIC_SAMPLE_CAP;
        self.len -= count;
        count
    }

    /// Disconnects any active viewer (e.g. if kqueue registration failed) and clears buffered PCM.
    pub(super) fn disconnect_client(&mut self) {
        self.client = None;
        self.clear_buffer();
    }

    #[cfg(test)]
    pub(super) fn buffered_bytes(&self) -> usize {
        self.len * 2 + usize::from(self.pending_byte.is_some())
    }

    fn clear_buffer(&mut self) {
        self.head = 0;
        self.len = 0;
        self.pending_byte = None;
    }

    fn push_s16_le_bytes(&mut self, mut bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(lo) = self.pending_byte.take() {
            let sample = i16::from_le_bytes([lo, bytes[0]]);
            self.push_sample(sample);
            bytes = &bytes[1..];
        }
        let (chunks, rem) = bytes.as_chunks::<2>();
        for &pair in chunks {
            self.push_sample(i16::from_le_bytes(pair));
        }
        if let Some(&b) = rem.first() {
            self.pending_byte = Some(b);
        }
    }

    #[inline]
    fn push_sample(&mut self, sample: i16) {
        if self.len == MIC_SAMPLE_CAP {
            // Bounded ring: overwrite oldest sample so a stalled guest never grows host RAM.
            self.samples[self.head] = sample;
            self.head = (self.head + 1) % MIC_SAMPLE_CAP;
        } else {
            let tail = (self.head + self.len) % MIC_SAMPLE_CAP;
            self.samples[tail] = sample;
            self.len += 1;
        }
    }
}
