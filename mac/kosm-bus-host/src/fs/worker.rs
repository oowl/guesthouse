// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Dedicated event loop (`kosm-fs-io`) bridging BAR 4 rings and `guesthouse-fsd --shm`
//! (either directly in local mode or via an out-of-process `FsdSupervisor` over `fsd-sup.sock`).

use super::backend::{ActivePipes, FsBackend};
use super::child::FsdChild;
use super::limiter::RestartDecision;
use super::shm::{
    FUSE_BATCH_FORGET_OP, FUSE_FORGET_OP, FUSE_IN_HEADER_LEN, FUSE_OUT_HEADER_LEN, FsCtrlAuthority,
    FuseOutHeader, GHFS_DB_FLAG_FORGET, GHFS_DB_FLAG_JUMBO, GHFS_DB_NOTIFY, GHFS_DB_REP, GHFS_DB_REQ,
    GHFS_MAX_REQ_LEN, GhfsDoorbell, LINUX_EBUSY, LINUX_ECONNRESET, LINUX_EINVAL, LINUX_ENODEV, PshmRegion,
    restore_fs_ring_headers,
};
use super::supervisor_client::SupervisorEvent;
use super::supervisor_proto::{RESPAWN_REASON_CRASH, RESPAWN_REASON_RESET};
use super::tx::{TxFlushOutcome, flush_doorbell_queue};
use crate::HostCallbacks;
use crate::os_poll::Poller;
use crate::shm::{Doorbell, PipePair};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_MSIX_ADMIN, KOSM_BUS_MSIX_FS_NOTIFY, KOSM_BUS_MSIX_FS_REP, KOSM_FS_DEPTH, KOSM_FS_INVAL_RING,
    KOSM_FS_MAX_READ, KOSM_FS_NOTIFY_BYTES, KOSM_FS_NOTIFY_RING, KOSM_FS_NOTIFY_RING_OFF, KOSM_FS_NUM_QUEUES,
    KOSM_FS_QUEUE_NOTIFY, KOSM_FS_QUEUE_REQ, KOSM_FS_REP_F_JUMBO, KOSM_FS_REP_RING_OFF, KOSM_FS_REQ_F_FORGET,
    KOSM_FS_REQ_F_JUMBO, KOSM_FS_REQ_RING_OFF, KOSM_FS_RING_CAPACITY, KOSM_FS_SLOT_BYTES, KOSM_IRQ_ARMED,
    KosmFsNotifyDesc, KosmFsRepDesc, dekker_clear_sleeping, dekker_mark_sleeping, irq_try_fire,
};
use std::collections::VecDeque;
use std::io;
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering, fence};
use std::time::{Duration, Instant};

// Readiness event tags
pub(super) const TAG_STOP: usize = 1;
pub(super) const TAG_DB_REQ: usize = 2;
pub(super) const TAG_DB_NOTIFY: usize = 3;
pub(super) const TAG_INVAL: usize = 4;
pub(super) const TAG_FSD_REP: usize = 5;
const TAG_FSD_REQ: usize = 6;
pub(super) const TAG_SUP_SOCK: usize = 7;
const TAG_SUP_SOCK_WR: usize = 8;

const TX_QUEUE_CAP: usize = (KOSM_FS_DEPTH + KOSM_FS_INVAL_RING + 32) as usize;

#[derive(Clone, Copy, Debug)]
struct InFlightSlot {
    token: u64,
    jumbo: bool,
    forget: bool,
}

pub(super) struct FsWorkerTelemetry {
    pub(super) fsd_epoch: Arc<AtomicU64>,
    pub(super) current_fsd_pid: Arc<AtomicI32>,
    pub(super) spawn_count: Arc<AtomicU64>,
}

pub(super) struct FsWorker {
    kq: Poller,
    shm: Arc<PshmRegion>,
    ctrl_auth: FsCtrlAuthority,
    doorbells: Arc<[Doorbell; KOSM_FS_NUM_QUEUES as usize]>,
    stop_pipe: Arc<PipePair>,
    inval_pipe: Arc<PipePair>,
    reset_pending: Arc<AtomicBool>,
    telemetry: FsWorkerTelemetry,
    callbacks: Arc<HostCallbacks>,
    on_epoch_bump: Option<Arc<dyn Fn() + Send + Sync>>,
    backend: FsBackend,
    tx_queue: VecDeque<GhfsDoorbell>,
    tx_partial_off: usize,
    tx_write_armed: bool,
    rx_buf: [u8; 4096],
    rx_used: usize,
    in_flight: [Option<InFlightSlot>; KOSM_FS_DEPTH as usize],
    jumbo_busy: bool,
    // Host-private ring cursors and counters (never reloaded from guest-writable BAR 4).
    req_tail: u64,
    rep_head: u64,
    notify_head: u64,
    notify_acked_tail: u64,
    notify_epoch_floor: u64,
    host_restarts: u64,
    // In-loop respawn / throttle cooldown deadline.
    respawn_at: Option<Instant>,
    restart_throttled: bool,
}

impl Drop for FsWorker {
    fn drop(&mut self) {
        // The prepared worker can own a local child or supervisor session even if
        // the host never starts its threads, or spawning its I/O thread fails.
        self.teardown_active_fsd();
        self.backend.detach_supervisor(&self.kq);
    }
}

impl FsWorker {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        kq: Poller,
        shm: Arc<PshmRegion>,
        ctrl_auth: FsCtrlAuthority,
        doorbells: Arc<[Doorbell; KOSM_FS_NUM_QUEUES as usize]>,
        stop_pipe: Arc<PipePair>,
        inval_pipe: Arc<PipePair>,
        reset_pending: Arc<AtomicBool>,
        telemetry: FsWorkerTelemetry,
        callbacks: Arc<HostCallbacks>,
        on_epoch_bump: Option<Arc<dyn Fn() + Send + Sync>>,
        backend: FsBackend,
    ) -> Self {
        Self {
            kq,
            shm,
            ctrl_auth,
            doorbells,
            stop_pipe,
            inval_pipe,
            reset_pending,
            telemetry,
            callbacks,
            on_epoch_bump,
            backend,
            tx_queue: VecDeque::with_capacity(TX_QUEUE_CAP),
            tx_partial_off: 0,
            tx_write_armed: false,
            rx_buf: [0u8; 4096],
            rx_used: 0,
            in_flight: [const { None }; KOSM_FS_DEPTH as usize],
            jumbo_busy: false,
            req_tail: 0,
            rep_head: 0,
            notify_head: 0,
            notify_acked_tail: 0,
            notify_epoch_floor: 0,
            host_restarts: 0,
            respawn_at: None,
            restart_throttled: false,
        }
    }

    pub(super) fn run(mut self) {
        let mut events = [crate::os_poll::Event::default(); 32];

        loop {
            let wait_budget = if let Some(deadline) = self.respawn_at {
                let now = Instant::now();
                if now >= deadline {
                    self.try_respawn_child();
                    self.respawn_at.map(|d| d.saturating_duration_since(Instant::now()))
                } else {
                    Some(deadline.saturating_duration_since(now))
                }
            } else {
                None
            };

            let n = match self.kq.wait_deadline(&mut events, wait_budget) {
                Ok(n) => n,
                Err(_) => break,
            };

            if self.reset_pending.swap(false, Ordering::AcqRel) {
                self.handle_host_reset();
            }

            let mut should_stop = false;
            for ev in &events[..n] {
                let tag = ev.tag;
                match tag {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        should_stop = true;
                        break;
                    }
                    TAG_DB_REQ => {
                        self.doorbells[KOSM_FS_QUEUE_REQ as usize].drain();
                        self.drain_req_ring();
                    }
                    TAG_DB_NOTIFY => {
                        self.doorbells[KOSM_FS_QUEUE_NOTIFY as usize].drain();
                        self.sync_notify_consumed();
                    }
                    TAG_INVAL => {
                        self.inval_pipe.drain();
                        if self.reset_pending.swap(false, Ordering::AcqRel) {
                            self.handle_host_reset();
                        }
                        self.drain_local_inval_queue();
                    }
                    TAG_FSD_REP => {
                        let is_cur =
                            self.backend.rep_rx_fd().is_some_and(|fd| fd as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.read_fsd_replies();
                        }
                    }
                    TAG_FSD_REQ => {
                        let is_cur =
                            self.backend.req_tx_fd().is_some_and(|fd| fd as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.flush_tx_queue();
                        }
                    }
                    TAG_SUP_SOCK => {
                        let is_cur =
                            self.backend.sup_sock_fd().is_some_and(|fd| fd as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.handle_supervisor_readable();
                        }
                    }
                    TAG_SUP_SOCK_WR => {
                        let is_cur =
                            self.backend.sup_sock_fd().is_some_and(|fd| fd as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.flush_supervisor_tx();
                        }
                    }
                    _ => {}
                }
            }

            if should_stop {
                break;
            }
        }
    }

    fn drain_req_ring(&mut self) {
        // Hold pending guest requests during brief normal respawn backoff; if the
        // restart circuit-breaker is tripped or supervisor disconnected, drain with error.
        if !self.backend.has_active_fsd() && self.backend.can_respawn() && !self.restart_throttled {
            return;
        }

        let mut flushed_any = false;
        let mut pushed_err_rep = false;

        loop {
            let mut tail = self.req_tail;
            let avail = {
                let req_hdr = self.shm.ring_hdr_at(KOSM_FS_REQ_RING_OFF);
                dekker_clear_sleeping(&req_hdr.cons_sleeping);
                let head = req_hdr.head.load(Ordering::Acquire);
                let avail = head.wrapping_sub(tail);
                if avail == 0 {
                    dekker_mark_sleeping(&req_hdr.cons_sleeping);
                    req_hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);
                    fence(Ordering::SeqCst);
                    if req_hdr.head.load(Ordering::Acquire) != tail {
                        continue;
                    }
                    break;
                }
                if avail > u64::from(KOSM_FS_RING_CAPACITY) {
                    // Corrupt untrusted guest indices: park safely without panicking.
                    dekker_mark_sleeping(&req_hdr.cons_sleeping);
                    break;
                }
                avail
            };

            let mut consumed = 0u64;
            while consumed < avail {
                // Stop draining if tx_queue is full (wait for EVFILT_WRITE to free room).
                if self.backend.has_active_fsd() && self.tx_queue.len() >= TX_QUEUE_CAP {
                    break;
                }

                // SAFETY: `tail` is within ring capacity and `head` was loaded with Acquire.
                let desc = unsafe { std::ptr::read_volatile(self.shm.req_desc_at(tail)) };
                tail = tail.wrapping_add(1);
                consumed += 1;

                if !self.backend.has_active_fsd() {
                    let err = if self.backend.has_backend() { LINUX_ECONNRESET } else { LINUX_ENODEV };
                    self.push_error_reply(desc.token, desc.slot, err);
                    pushed_err_rep = true;
                    continue;
                }

                let slot_idx = usize::from(desc.slot);
                let want_jumbo = (desc.flags & KOSM_FS_REQ_F_JUMBO) != 0;
                let is_forget = (desc.flags & KOSM_FS_REQ_F_FORGET) != 0;

                if slot_idx >= KOSM_FS_DEPTH as usize
                    || desc.len < FUSE_IN_HEADER_LEN
                    || desc.len > GHFS_MAX_REQ_LEN
                {
                    self.push_error_reply(desc.token, desc.slot, LINUX_EINVAL);
                    pushed_err_rep = true;
                    continue;
                }

                if self.in_flight[slot_idx].is_some() || (want_jumbo && self.jumbo_busy) {
                    self.push_error_reply(desc.token, desc.slot, LINUX_EBUSY);
                    pushed_err_rep = true;
                    continue;
                }

                let Some(slot_base) = self.shm.slot_ptr(desc.slot) else {
                    self.push_error_reply(desc.token, desc.slot, LINUX_EINVAL);
                    pushed_err_rep = true;
                    continue;
                };
                // `req_hdr.head.load(Ordering::Acquire)` already establishes Acquire ordering
                // for all descriptors and slot headers published in this batch.
                // SAFETY: `slot_base` has `KOSM_FS_SLOT_BYTES >= 8` readable bytes (16 KiB aligned).
                let wire_len = unsafe { std::ptr::read_volatile(slot_base.cast::<u32>()) };
                // SAFETY: offset +4 is 4-byte aligned within `slot_base`.
                let wire_opcode = unsafe { std::ptr::read_volatile(slot_base.add(4).cast::<u32>()) };
                if wire_len != desc.len {
                    self.push_error_reply(desc.token, desc.slot, LINUX_EINVAL);
                    pushed_err_rep = true;
                    continue;
                }
                if is_forget && wire_opcode != FUSE_FORGET_OP && wire_opcode != FUSE_BATCH_FORGET_OP {
                    self.push_error_reply(desc.token, desc.slot, LINUX_EINVAL);
                    pushed_err_rep = true;
                    continue;
                }

                self.in_flight[slot_idx] =
                    Some(InFlightSlot { token: desc.token, jumbo: want_jumbo, forget: is_forget });
                if want_jumbo {
                    self.jumbo_busy = true;
                }

                let mut db_flags = 0u8;
                if want_jumbo {
                    db_flags |= GHFS_DB_FLAG_JUMBO;
                }
                if is_forget {
                    db_flags |= GHFS_DB_FLAG_FORGET;
                }
                self.tx_queue.push_back(GhfsDoorbell {
                    token: desc.token,
                    len: desc.len,
                    error: 0,
                    slot: desc.slot,
                    kind: GHFS_DB_REQ,
                    flags: db_flags,
                    aux: desc.aux,
                });
                flushed_any = true;
            }

            if consumed > 0 {
                self.req_tail = tail;
                let req_hdr = self.shm.ring_hdr_at(KOSM_FS_REQ_RING_OFF);
                req_hdr.tail.store(tail, Ordering::Release);
                req_hdr.cons_batches.fetch_add(1, Ordering::Relaxed);
            }
            if consumed < avail {
                break;
            }
        }

        if pushed_err_rep {
            self.signal_rep_irq(false);
        }
        if flushed_any {
            fence(Ordering::Release);
            self.flush_tx_queue();
        }
    }

    fn drain_local_inval_queue(&mut self) {
        if self.backend.drain_local_inval_into(&mut self.tx_queue, TX_QUEUE_CAP) {
            fence(Ordering::Release);
            self.flush_tx_queue();
        }
    }

    fn handle_supervisor_readable(&mut self) {
        let mut drained = Vec::new();
        if let FsBackend::Supervised { ref mut client, ref mut events, .. } = self.backend {
            events.clear();
            client.read_events(&self.kq, events);
            std::mem::swap(&mut drained, events);
        } else {
            return;
        }

        let mut flush_fsd_tx = false;
        let mut drain_reqs = false;

        for ev in drained {
            match ev {
                SupervisorEvent::InvalReady(db) => {
                    if self.backend.has_active_fsd() && self.tx_queue.len() < TX_QUEUE_CAP {
                        self.tx_queue.push_back(db);
                        flush_fsd_tx = true;
                    }
                }
                SupervisorEvent::Spawned { pid, req_tx, rep_rx } => {
                    let _ = self.teardown_active_fsd();
                    if self.kq.add_read(rep_rx.as_raw_fd(), TAG_FSD_REP).is_ok() {
                        if let FsBackend::Supervised { ref mut pipes, .. } = self.backend {
                            *pipes = Some(ActivePipes { req_tx, rep_rx });
                        }
                        self.telemetry.current_fsd_pid.store(pid, Ordering::Release);
                        self.telemetry.spawn_count.fetch_add(1, Ordering::AcqRel);
                        self.restart_throttled = false;
                        self.respawn_at = None;
                        self.restore_guest_headers();
                        drain_reqs = true;
                    }
                }
                SupervisorEvent::Throttled { retry_after_ms } => {
                    self.restart_throttled = true;
                    self.respawn_at = Some(Instant::now() + Duration::from_millis(retry_after_ms.max(1)));
                    drain_reqs = true;
                }
                SupervisorEvent::Disconnected => {
                    self.handle_supervisor_disconnect();
                    drain_reqs = true;
                    flush_fsd_tx = false;
                }
            }
        }

        if drain_reqs {
            self.drain_req_ring();
        }
        if flush_fsd_tx && self.backend.has_active_fsd() {
            fence(Ordering::Release);
            self.flush_tx_queue();
        }
    }

    fn flush_supervisor_tx(&mut self) {
        let alive = match self.backend {
            FsBackend::Supervised { ref mut client, .. } => client.flush_tx(&self.kq, TAG_SUP_SOCK_WR),
            FsBackend::Local { .. } => true,
        };
        if !alive {
            self.handle_supervisor_disconnect();
            self.drain_req_ring();
        }
    }

    fn handle_supervisor_disconnect(&mut self) {
        let _ = self.teardown_active_fsd();
        let failed = self.fail_all_in_flight(LINUX_ECONNRESET);
        self.restart_throttled = true;
        self.respawn_at = None;
        if failed {
            self.signal_rep_irq(true);
        }
    }

    fn flush_tx_queue(&mut self) {
        let Some(tx_fd) = self.backend.req_tx_fd() else {
            return;
        };

        let (outcome, _) = flush_doorbell_queue(tx_fd, &mut self.tx_queue, &mut self.tx_partial_off);
        if outcome == TxFlushOutcome::Closed {
            self.handle_fsd_crash();
            return;
        }

        let want_write = !self.tx_queue.is_empty();
        if want_write && !self.tx_write_armed {
            if self.kq.add_write(tx_fd, TAG_FSD_REQ).is_ok() {
                self.tx_write_armed = true;
            }
        } else if !want_write && self.tx_write_armed {
            self.kq.delete_write(tx_fd);
            self.tx_write_armed = false;
            // Free TX queue room may allow draining more guest requests.
            self.drain_req_ring();
        }
    }

    fn read_fsd_replies(&mut self) {
        let Some(rx_fd) = self.backend.rep_rx_fd() else {
            return;
        };

        let mut pushed_rep = false;
        let mut pushed_notify = false;
        let mut crashed = false;

        loop {
            let dst = &mut self.rx_buf[self.rx_used..];
            // SAFETY: `rx_fd` is a valid non-blocking pipe; `dst` is writable.
            let n = unsafe { libc::read(rx_fd, dst.as_mut_ptr().cast(), dst.len()) };
            if n > 0 {
                self.rx_used += n as usize;
                let mut pos = 0usize;
                while self.rx_used - pos >= size_of::<GhfsDoorbell>() {
                    let mut db = GhfsDoorbell::default();
                    // SAFETY: copying 24 aligned bytes into `GhfsDoorbell`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            self.rx_buf.as_ptr().add(pos),
                            (&mut db as *mut GhfsDoorbell).cast::<u8>(),
                            size_of::<GhfsDoorbell>(),
                        );
                    }
                    pos += size_of::<GhfsDoorbell>();

                    match db.kind {
                        GHFS_DB_REP => {
                            if !self.handle_fsd_rep(db) {
                                crashed = true;
                                break;
                            }
                            pushed_rep = true;
                        }
                        GHFS_DB_NOTIFY => {
                            if !self.handle_fsd_notify(db, &mut pushed_notify) {
                                crashed = true;
                                break;
                            }
                        }
                        _ => {
                            crashed = true;
                            break;
                        }
                    }
                }
                if crashed {
                    break;
                }
                self.rx_used -= pos;
                if self.rx_used > 0 {
                    self.rx_buf.copy_within(pos..pos + self.rx_used, 0);
                }
                continue;
            }
            if n == 0 {
                crashed = true;
                break;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => break,
                _ => {
                    crashed = true;
                    break;
                }
            }
        }

        if pushed_rep {
            self.signal_rep_irq(false);
        }
        if pushed_notify {
            self.signal_notify_irq();
        }
        if crashed {
            self.handle_fsd_crash();
        }
    }

    fn handle_fsd_rep(&mut self, db: GhfsDoorbell) -> bool {
        let slot_idx = usize::from(db.slot);
        if slot_idx >= KOSM_FS_DEPTH as usize || db.error > 0 {
            return false;
        }
        let Some(slot_state) = self.in_flight[slot_idx] else {
            return false;
        };
        let db_jumbo = (db.flags & GHFS_DB_FLAG_JUMBO) != 0;
        let max_rep =
            if slot_state.jumbo { FUSE_OUT_HEADER_LEN + KOSM_FS_MAX_READ } else { KOSM_FS_SLOT_BYTES };
        if db.token != slot_state.token
            || db_jumbo != slot_state.jumbo
            || db.len < FUSE_OUT_HEADER_LEN
            || db.len > max_rep
            || (db.error != 0 && db.len != FUSE_OUT_HEADER_LEN)
        {
            return false;
        }

        fence(Ordering::Acquire);
        self.in_flight[slot_idx] = None;
        if slot_state.jumbo {
            self.jumbo_busy = false;
        }

        // A guest-supplied FORGET flag paired with a non-empty reply must fail
        // only this request, never kill/respawn guesthouse-fsd.
        if slot_state.forget && db.len != FUSE_OUT_HEADER_LEN {
            self.push_error_reply(db.token, db.slot, LINUX_EINVAL);
            return true;
        }

        let rep_flags = if db_jumbo { KOSM_FS_REP_F_JUMBO } else { 0 };
        self.push_rep_desc(KosmFsRepDesc {
            token: db.token,
            len: db.len,
            error: db.error,
            slot: db.slot,
            flags: rep_flags,
            _pad: 0,
            _reserved: 0,
        });
        true
    }

    fn handle_fsd_notify(&mut self, db: GhfsDoorbell, pushed_notify: &mut bool) -> bool {
        if u32::from(db.slot) >= KOSM_FS_NOTIFY_RING
            || db.len < FUSE_OUT_HEADER_LEN
            || db.len > KOSM_FS_NOTIFY_BYTES
            || db.error <= 0
        {
            return false;
        }

        // First credit any notify slots the guest already consumed.
        self.sync_notify_consumed();

        let notify_hdr = self.shm.ring_hdr_at(KOSM_FS_NOTIFY_RING_OFF);
        let head = self.notify_head;
        let tail = notify_hdr.tail.load(Ordering::Acquire);
        let used = head.wrapping_sub(tail);

        if used >= u64::from(KOSM_FS_RING_CAPACITY) {
            // Guest notify ring full: release the host-private notify slot immediately
            // so fsd does not stall permanently, and count the drop.
            notify_hdr.prod_full.fetch_add(1, Ordering::Relaxed);
            self.credit_notify(1, 1);
            return true;
        }

        let desc = KosmFsNotifyDesc {
            seq: db.token,
            len: db.len,
            notify_code: db.error,
            slot: db.slot,
            flags: u16::from(db.flags),
            _pad: 0,
            _reserved: 0,
        };
        // SAFETY: `head` is host-private producer-owned and unoccupied (`used < capacity`).
        unsafe { std::ptr::write_volatile(self.shm.notify_desc_at(head), desc) };
        let new_head = head.wrapping_add(1);
        self.notify_head = new_head;
        notify_hdr.head.store(new_head, Ordering::Release);
        notify_hdr.prod_kicks.fetch_add(1, Ordering::Relaxed);
        *pushed_notify = true;
        true
    }

    fn credit_notify(&mut self, credit: u64, dropped: u64) {
        if !self.backend.credit_notify(&self.kq, TAG_SUP_SOCK_WR, credit, dropped) {
            self.handle_supervisor_disconnect();
        }
    }

    fn sync_notify_consumed(&mut self) {
        let notify_hdr = self.shm.ring_hdr_at(KOSM_FS_NOTIFY_RING_OFF);
        let cur_tail = notify_hdr.tail.load(Ordering::Acquire);
        let unacked = self.notify_head.wrapping_sub(self.notify_acked_tail);
        let delta = cur_tail.wrapping_sub(self.notify_acked_tail);
        if delta == 0 || delta > unacked {
            return;
        }

        // Only entries pushed since the current fsd instance started (`>= notify_epoch_floor`)
        // correspond to slots inside the live fsd's `notify_bufs[]`.
        let prev = self.notify_acked_tail;
        let next = cur_tail;
        self.notify_acked_tail = next;

        let effective_start = if prev.wrapping_sub(self.notify_epoch_floor) < u64::MAX / 2 {
            prev
        } else {
            self.notify_epoch_floor
        };
        if next.wrapping_sub(effective_start) < u64::MAX / 2 {
            let credit = next.wrapping_sub(effective_start);
            if credit > 0 && self.backend.has_active_fsd() {
                self.credit_notify(credit, 0);
            }
        }
    }

    fn push_rep_desc(&mut self, desc: KosmFsRepDesc) {
        let rep_hdr = self.shm.ring_hdr_at(KOSM_FS_REP_RING_OFF);
        let head = self.rep_head;
        let tail = rep_hdr.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= u64::from(KOSM_FS_RING_CAPACITY) {
            rep_hdr.prod_full.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // SAFETY: `head` points to an unoccupied producer-owned slot inside `rep_ring`.
        unsafe { std::ptr::write_volatile(self.shm.rep_desc_at(head), desc) };
        let new_head = head.wrapping_add(1);
        self.rep_head = new_head;
        rep_hdr.head.store(new_head, Ordering::Release);
        rep_hdr.prod_kicks.fetch_add(1, Ordering::Relaxed);
    }

    fn push_error_reply(&mut self, token: u64, slot: u16, err: i32) {
        if let Some(slot_ptr) = self.shm.slot_ptr(slot) {
            let hdr = FuseOutHeader { len: FUSE_OUT_HEADER_LEN, error: err, unique: token };
            // SAFETY: `slot_ptr` has `KOSM_FS_SLOT_BYTES >= 16` writable bytes.
            unsafe {
                std::ptr::write_unaligned(slot_ptr.cast::<FuseOutHeader>(), hdr);
            }
            fence(Ordering::Release);
        }
        self.push_rep_desc(KosmFsRepDesc {
            token,
            len: FUSE_OUT_HEADER_LEN,
            error: err,
            slot,
            flags: 0,
            _pad: 0,
            _reserved: 0,
        });
    }

    fn signal_rep_irq(&self, force: bool) {
        let rep_hdr = self.shm.ring_hdr_at(KOSM_FS_REP_RING_OFF);
        if force || irq_try_fire(&rep_hdr.irq_state) {
            rep_hdr.cons_irqs.fetch_add(1, Ordering::Relaxed);
            self.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_FS_REP));
        }
    }

    fn signal_notify_irq(&self) {
        let notify_hdr = self.shm.ring_hdr_at(KOSM_FS_NOTIFY_RING_OFF);
        if irq_try_fire(&notify_hdr.irq_state) {
            notify_hdr.cons_irqs.fetch_add(1, Ordering::Relaxed);
            self.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_FS_NOTIFY));
        }
    }

    fn fail_all_in_flight(&mut self, err: i32) -> bool {
        let mut any = false;
        for slot_idx in 0..self.in_flight.len() {
            if let Some(st) = self.in_flight[slot_idx].take() {
                self.push_error_reply(st.token, slot_idx as u16, err);
                any = true;
            }
        }
        self.jumbo_busy = false;
        any
    }

    fn restore_guest_headers(&self) {
        let epoch = self.telemetry.fsd_epoch.load(Ordering::Acquire);
        self.shm.write_informational_ghfs_geom();
        self.ctrl_auth.publish(&self.shm, epoch, self.host_restarts);
        restore_fs_ring_headers(&self.shm, self.req_tail, self.rep_head, self.notify_head);
    }

    fn teardown_active_fsd(&mut self) -> Option<Duration> {
        let (rep_fd, req_fd) = (self.backend.rep_rx_fd()?, self.backend.req_tx_fd()?);
        self.telemetry.current_fsd_pid.store(0, Ordering::Release);
        self.kq.delete_read(rep_fd);
        if self.tx_write_armed {
            self.kq.delete_write(req_fd);
            self.tx_write_armed = false;
        }
        self.tx_queue.clear();
        self.tx_partial_off = 0;
        self.rx_used = 0;

        self.backend.drop_active_child()
    }

    fn schedule_local_respawn(&mut self, immediate_if_clear: bool) {
        if self.respawn_at.is_some() {
            return;
        }
        let now = Instant::now();
        let Some(decision) = self.backend.schedule_local_restart(now, immediate_if_clear) else {
            return;
        };
        match decision {
            RestartDecision::Now => {
                self.restart_throttled = false;
                self.try_respawn_child();
            }
            RestartDecision::Backoff(delay) => {
                self.restart_throttled = false;
                self.respawn_at = Some(now + delay);
            }
            RestartDecision::Throttled(wait) => {
                self.restart_throttled = true;
                self.respawn_at = Some(now + wait);
            }
        }
    }

    fn request_supervised_respawn(&mut self, reason: u64) {
        if !self.backend.request_supervised_respawn(&self.kq, TAG_SUP_SOCK_WR, reason) {
            self.handle_supervisor_disconnect();
        }
    }

    fn handle_host_reset(&mut self) {
        let uptime = self.teardown_active_fsd();
        let _ = self.fail_all_in_flight(LINUX_ECONNRESET);
        self.notify_epoch_floor = self.notify_head;
        self.backend.reset_local_state(uptime);
        self.restore_guest_headers();

        match self.backend {
            FsBackend::Local { .. } => {
                if !self.backend.has_active_fsd() {
                    self.schedule_local_respawn(true);
                }
            }
            FsBackend::Supervised { .. } => {
                if !self.restart_throttled {
                    self.respawn_at = None;
                }
                self.request_supervised_respawn(RESPAWN_REASON_RESET);
            }
        }

        self.signal_rep_irq(true);
        self.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_ADMIN));
    }

    fn handle_fsd_crash(&mut self) {
        let uptime = self.teardown_active_fsd().unwrap_or_default();
        let _ = self.fail_all_in_flight(LINUX_ECONNRESET);
        self.notify_epoch_floor = self.notify_head;

        self.host_restarts = self.host_restarts.wrapping_add(1);
        self.telemetry.fsd_epoch.fetch_add(1, Ordering::AcqRel);
        self.backend.reset_local_state(Some(uptime));
        self.restore_guest_headers();

        if let Some(ref hook) = self.on_epoch_bump {
            hook();
        }

        // Notify guest on both Admin (epoch cb) and FS REP (unblock waiters).
        self.signal_rep_irq(true);
        self.callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_ADMIN));

        match self.backend {
            FsBackend::Local { .. } => self.schedule_local_respawn(false),
            FsBackend::Supervised { .. } => self.request_supervised_respawn(RESPAWN_REASON_CRASH),
        }
    }

    fn try_respawn_child(&mut self) {
        self.respawn_at = None;
        match self.backend {
            FsBackend::Supervised { .. } => {
                self.request_supervised_respawn(RESPAWN_REASON_CRASH);
            }
            FsBackend::Local { ref ctrl_shm, ref spawn_spec, ref mut child, ref mut limiter, .. } => {
                let Some(spec) = spawn_spec.clone() else {
                    return;
                };
                let now = Instant::now();
                if let Some(wait) = limiter.throttle_remaining(now) {
                    self.restart_throttled = true;
                    self.respawn_at = Some(now + wait);
                    return;
                }

                ctrl_shm.reset_for_restart();
                let ctrl_fd = ctrl_shm.as_raw_fd();
                limiter.record_spawn(now);

                let spawn_res = FsdChild::spawn(&spec, self.shm.as_raw_fd(), ctrl_fd);
                match spawn_res {
                    Ok(new_child) => {
                        if self.kq.add_read(new_child.rep_rx.as_raw_fd(), TAG_FSD_REP).is_ok() {
                            let pid = new_child.pid();
                            *child = Some(new_child);
                            self.telemetry.current_fsd_pid.store(pid, Ordering::Release);
                            self.telemetry.spawn_count.fetch_add(1, Ordering::AcqRel);
                            self.restart_throttled = false;
                            self.restore_guest_headers();
                            // Immediately serve any queued requests (such as fresh FUSE_INIT)
                            // and any accumulated host FSEvents invalidations.
                            self.drain_req_ring();
                            self.drain_local_inval_queue();
                        } else {
                            new_child.terminate_and_reap();
                            self.schedule_local_respawn(false);
                        }
                    }
                    Err(_) => {
                        self.schedule_local_respawn(false);
                    }
                }
            }
        }
    }
}
