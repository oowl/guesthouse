// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unix socket framing, doorbell pipe helpers, and background RX loop for `pvg-fwd`.

use std::io::{self, ErrorKind, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::{
    PVG_FWD_INTERRUPT, PVG_FWD_KOSM_HELPER_GONE, PVG_FWD_KOSM_HELPER_STATE_OFF, PVG_FWD_KOSM_VECTOR,
    PVG_FWD_MESSAGE_BYTES, PVG_FWD_REPLY, PvgFwdMessage,
};
use crate::mem::GuestMemory;
use crate::os::{EventPoller, PollEvent, drain_raw_fd};
use crate::pci::msi::MsiState;
use crate::traits::IrqSink;

pub(super) fn send_msg_raw(
    stream: &UnixStream,
    msg: PvgFwdMessage,
    fd: Option<BorrowedFd<'_>>,
) -> io::Result<()> {
    let wire = msg.to_wire();
    if let Some(fd) = fd {
        // SAFETY: `CMSG_SPACE` is a pure size calculation on a constant.
        let room = unsafe { libc::CMSG_SPACE(mem::size_of::<libc::c_int>() as u32) } as usize;
        let mut control = [0u64; 8];
        debug_assert!(room <= mem::size_of_val(&control));

        let mut iov =
            libc::iovec { iov_base: wire.as_ptr().cast_mut().cast(), iov_len: PVG_FWD_MESSAGE_BYTES };
        // SAFETY: zero-initialized `msghdr` populated with valid iov and control buffer below.
        let mut header: libc::msghdr = unsafe { mem::zeroed() };
        header.msg_iov = &raw mut iov;
        header.msg_iovlen = 1;
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = room as _;

        // SAFETY: `control` is 8-byte aligned with room >= CMSG_SPACE(sizeof(c_int)).
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(mem::size_of::<libc::c_int>() as u32) as _;
            ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), fd.as_raw_fd());
        }

        let sent = loop {
            // SAFETY: `header` references live `wire` and `control` buffers for the duration of the call.
            let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const header, 0) };
            if n >= 0 {
                break n as usize;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        };
        if sent == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "sendmsg wrote 0 bytes"));
        }
        if sent < PVG_FWD_MESSAGE_BYTES {
            (&*stream).write_all(&wire[sent..])?;
        }
        Ok(())
    } else {
        (&*stream).write_all(&wire)
    }
}

pub(super) fn recv_msg_exact(stream: &mut UnixStream) -> io::Result<PvgFwdMessage> {
    let mut buf = [0u8; PVG_FWD_MESSAGE_BYTES];
    stream.read_exact(&mut buf)?;
    Ok(PvgFwdMessage::from_wire(&buf))
}

// ---------------------------------------------------------------------------
// Internal State Shared Between PCI Handlers & Background `pvg-fwd-rx` Thread
// ---------------------------------------------------------------------------

pub(super) struct ReplyState {
    pub(super) have_reply: bool,
    pub(super) reply: u64,
    pub(super) gone: bool,
}

pub(super) struct PvgFwdShared {
    pub(super) kosm: bool,
    pub(super) intx_intid: u32,
    pub(super) intx_disabled: AtomicBool,
    pub(super) lost_started: AtomicBool,
    pub(super) gone: AtomicBool,
    pub(super) shutting_down: AtomicBool,
    pub(super) kosm_set: AtomicBool,
    pub(super) devpage_gpa: AtomicU64,
    pub(super) msi: Arc<MsiState>,
    pub(super) irq_sink: Arc<dyn IrqSink>,
    pub(super) mem: Arc<GuestMemory>,
    pub(super) reply_lock: Mutex<ReplyState>,
    pub(super) reply_cv: Condvar,
}

impl PvgFwdShared {
    pub(super) fn mark_lost(&self) {
        let first = !self.lost_started.swap(true, Ordering::AcqRel);
        if first && !self.shutting_down.load(Ordering::Acquire) && self.kosm {
            let page = self.devpage_gpa.load(Ordering::Acquire);
            if page != 0 && self.kosm_set.load(Ordering::Acquire) {
                let _ = self
                    .mem
                    .write_u32_le(page.wrapping_add(PVG_FWD_KOSM_HELPER_STATE_OFF), PVG_FWD_KOSM_HELPER_GONE);
            }
            self.gone.store(true, Ordering::Release);
            self.raise_interrupt(PVG_FWD_KOSM_VECTOR);
        } else {
            self.gone.store(true, Ordering::Release);
        }
        let mut st = self.reply_lock.lock().unwrap();
        st.gone = true;
        self.reply_cv.notify_all();
    }

    #[inline]
    pub(super) fn raise_interrupt(&self, vector: u32) {
        if !self.msi.raise(vector, self.irq_sink.as_ref()) && !self.intx_disabled.load(Ordering::Acquire) {
            let _ = self.irq_sink.pulse_spi(self.intx_intid);
        }
    }
}

const RX_TOKEN: u64 = 1;
const WAKE_TOKEN: u64 = 2;

pub(super) fn create_rx_poller(rx_fd: RawFd, wake_fd: RawFd) -> io::Result<EventPoller> {
    let poller = EventPoller::new()?;
    poller.register(rx_fd, RX_TOKEN, true, false)?;
    poller.register(wake_fd, WAKE_TOKEN, true, false)?;
    Ok(poller)
}

pub(super) fn pvg_fwd_reader_loop(
    poller: EventPoller,
    rx: UnixStream,
    wake_read: OwnedFd,
    shared: &PvgFwdShared,
) {
    const RX_BATCH_MSGS: usize = 16;
    let mut events = [PollEvent::default(); 2];
    let mut buf = [0u8; PVG_FWD_MESSAGE_BYTES * RX_BATCH_MSGS];
    let mut filled = 0usize;

    'outer: while !shared.shutting_down.load(Ordering::Acquire) {
        let n = match poller.wait(&mut events, None) {
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let ready = &events[..n];
        if ready.iter().any(|ev| ev.token == WAKE_TOKEN) {
            drain_raw_fd(wake_read.as_raw_fd());
            if shared.shutting_down.load(Ordering::Acquire) {
                break;
            }
        }

        if ready.iter().any(|ev| ev.token == RX_TOKEN) {
            loop {
                // Drain up to `RX_BATCH_MSGS` 32-byte messages per `recv(MSG_DONTWAIT)` and
                // coalesce duplicate interrupt vectors within the same batch (`PERF-06`).
                // SAFETY: `buf[filled..]` is valid writable memory of length `buf.len() - filled`.
                let rc = unsafe {
                    libc::recv(
                        rx.as_raw_fd(),
                        buf[filled..].as_mut_ptr().cast(),
                        buf.len() - filled,
                        libc::MSG_DONTWAIT,
                    )
                };
                if rc > 0 {
                    filled += rc as usize;
                    let mut pos = 0usize;
                    let mut pending_irqs = 0u32;
                    while filled - pos >= PVG_FWD_MESSAGE_BYTES {
                        let frame: &[u8; PVG_FWD_MESSAGE_BYTES] =
                            buf[pos..pos + PVG_FWD_MESSAGE_BYTES].try_into().unwrap();
                        let msg = PvgFwdMessage::from_wire(frame);
                        pos += PVG_FWD_MESSAGE_BYTES;
                        match msg.kind {
                            PVG_FWD_REPLY => {
                                let mut rep = shared.reply_lock.lock().unwrap();
                                rep.reply = msg.b;
                                rep.have_reply = true;
                                shared.reply_cv.notify_all();
                            }
                            PVG_FWD_INTERRUPT if msg.arg < 32 => {
                                pending_irqs |= 1u32 << msg.arg;
                            }
                            _ => {}
                        }
                    }
                    if pos > 0 {
                        let rem = filled - pos;
                        if rem > 0 {
                            buf.copy_within(pos..filled, 0);
                        }
                        filled = rem;
                    }
                    while pending_irqs != 0 {
                        let vec = pending_irqs.trailing_zeros();
                        pending_irqs &= pending_irqs - 1;
                        shared.raise_interrupt(vec);
                    }
                } else if rc == 0 {
                    break 'outer;
                } else {
                    let err = io::Error::last_os_error();
                    match err.kind() {
                        ErrorKind::Interrupted => continue,
                        ErrorKind::WouldBlock => break,
                        _ => break 'outer,
                    }
                }
            }
        }
    }

    if !shared.shutting_down.load(Ordering::Acquire) {
        shared.mark_lost();
    }
}
