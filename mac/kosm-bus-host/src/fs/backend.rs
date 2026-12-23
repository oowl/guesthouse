// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Backend abstraction (`Local` in-process vs `Supervised` out-of-process) for `FsWorker`.

use super::child::{FsdChild, FsdSpawnSpec};
use super::limiter::{RestartDecision, RestartLimiter};
use super::shm::{CtrlShmRegion, GHFS_DB_FLAG_FULL_INVAL, GHFS_DB_INVAL, GhfsDoorbell};
use super::supervisor_client::{SupervisorClient, SupervisorEvent};
use super::watcher::{InvalEvent, InvalQueue};
use crate::os_poll::Poller;
use guesthouse_kosm_bus_proto::{KOSM_FS_INVAL_PATH_MAX, KOSM_FS_INVAL_RING};
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) struct ActivePipes {
    pub(super) req_tx: OwnedFd,
    pub(super) rep_rx: OwnedFd,
}

pub(super) enum FsBackend {
    Local {
        ctrl_shm: Arc<CtrlShmRegion>,
        inval_queue: Arc<Mutex<InvalQueue>>,
        inval_batch: Vec<InvalEvent>,
        inval_prod: u64,
        spawn_spec: Option<FsdSpawnSpec>,
        child: Option<FsdChild>,
        limiter: RestartLimiter,
    },
    Supervised {
        client: SupervisorClient,
        pipes: Option<ActivePipes>,
        has_fsd: bool,
        events: Vec<SupervisorEvent>,
    },
}

impl FsBackend {
    pub(super) fn local(
        ctrl_shm: Arc<CtrlShmRegion>,
        inval_queue: Arc<Mutex<InvalQueue>>,
        spawn_spec: Option<FsdSpawnSpec>,
        child: Option<FsdChild>,
    ) -> Self {
        Self::Local {
            ctrl_shm,
            inval_queue,
            inval_batch: Vec::with_capacity(64),
            inval_prod: 0,
            spawn_spec,
            child,
            limiter: RestartLimiter::new(),
        }
    }

    pub(super) fn supervised(client: SupervisorClient, pipes: Option<ActivePipes>, has_fsd: bool) -> Self {
        Self::Supervised { client, pipes, has_fsd, events: Vec::with_capacity(32) }
    }

    #[inline]
    pub(super) fn req_tx_fd(&self) -> Option<RawFd> {
        match self {
            Self::Local { child, .. } => child.as_ref().map(|c| c.req_tx.as_raw_fd()),
            Self::Supervised { pipes, .. } => pipes.as_ref().map(|p| p.req_tx.as_raw_fd()),
        }
    }

    #[inline]
    pub(super) fn rep_rx_fd(&self) -> Option<RawFd> {
        match self {
            Self::Local { child, .. } => child.as_ref().map(|c| c.rep_rx.as_raw_fd()),
            Self::Supervised { pipes, .. } => pipes.as_ref().map(|p| p.rep_rx.as_raw_fd()),
        }
    }

    #[inline]
    pub(super) fn has_active_fsd(&self) -> bool {
        self.req_tx_fd().is_some()
    }

    #[inline]
    pub(super) fn has_backend(&self) -> bool {
        match self {
            Self::Local { spawn_spec, .. } => spawn_spec.is_some(),
            Self::Supervised { has_fsd, .. } => *has_fsd,
        }
    }

    #[inline]
    pub(super) fn can_respawn(&self) -> bool {
        match self {
            Self::Local { spawn_spec, .. } => spawn_spec.is_some(),
            Self::Supervised { client, has_fsd, .. } => *has_fsd && !client.is_disconnected(),
        }
    }

    #[inline]
    pub(super) fn sup_sock_fd(&self) -> Option<RawFd> {
        match self {
            Self::Local { .. } => None,
            Self::Supervised { client, .. } => Some(client.as_raw_fd()),
        }
    }

    /// Drains queued in-process FSEvents invalidations into host-private `CtrlShmRegion`
    /// and pushes `GHFS_DB_INVAL` entries onto `tx_queue`. Returns `true` if any entries
    /// were queued. No-op in `Supervised` mode (where `FsdSupervisor` owns `CtrlShmRegion`).
    pub(super) fn drain_local_inval_into(
        &mut self,
        tx_queue: &mut VecDeque<GhfsDoorbell>,
        tx_queue_cap: usize,
    ) -> bool {
        let Self::Local { ctrl_shm, inval_queue, inval_batch, inval_prod, child, .. } = self else {
            return false;
        };

        inval_batch.clear();
        let mut overflow = false;
        if let Ok(mut q) = inval_queue.lock() {
            overflow = q.overflow;
            q.overflow = false;
            while let Some(ev) = q.events.pop_front() {
                inval_batch.push(ev);
            }
        }

        if child.is_none() || (inval_batch.is_empty() && !overflow) {
            inval_batch.clear();
            return false;
        }

        let ghfs_hdr = ctrl_shm.hdr();
        let epoch = ghfs_hdr.host_epoch.load(Ordering::Acquire);
        let mut need_full = overflow;
        let mut queued_any = false;

        for ev in inval_batch.iter() {
            let consumed = ghfs_hdr.inval_consumed.load(Ordering::Acquire);
            if inval_prod.wrapping_sub(consumed) >= u64::from(KOSM_FS_INVAL_RING) {
                ghfs_hdr.inval_dropped.fetch_add(1, Ordering::Relaxed);
                need_full = true;
                break;
            }
            if tx_queue.len() >= tx_queue_cap {
                need_full = true;
                break;
            }
            let slot = (*inval_prod % u64::from(KOSM_FS_INVAL_RING)) as u16;
            let Some(dst) = ctrl_shm.inval_path_ptr(slot) else {
                need_full = true;
                break;
            };
            let len = ev.path.len();
            if len == 0 || len >= KOSM_FS_INVAL_PATH_MAX as usize {
                need_full = true;
                break;
            }
            // SAFETY: `dst` points to `KOSM_FS_INVAL_PATH_MAX` bytes in host-private
            // `ctrl_shm` (never mapped into guest BAR 4) and `len + 1 <= 1024`.
            unsafe {
                std::ptr::copy_nonoverlapping(ev.path.as_ptr(), dst, len);
                *dst.add(len) = 0;
            }
            *inval_prod = inval_prod.wrapping_add(1);

            tx_queue.push_back(GhfsDoorbell {
                token: epoch,
                len: len as u32,
                error: 0,
                slot,
                kind: GHFS_DB_INVAL,
                flags: ev.flags,
                aux: 0,
            });
            queued_any = true;
        }
        inval_batch.clear();

        if need_full && tx_queue.len() < tx_queue_cap {
            tx_queue.push_back(GhfsDoorbell {
                token: epoch,
                len: 0,
                error: 0,
                slot: 0,
                kind: GHFS_DB_INVAL,
                flags: GHFS_DB_FLAG_FULL_INVAL,
                aux: 0,
            });
            queued_any = true;
        }

        queued_any
    }

    /// Credits `notify_consumed` / `notify_dropped` either locally in `CtrlShmRegion` or via
    /// `SUP_REQ_NOTIFY_ACK` to `FsdSupervisor`. Returns `false` if the supervisor disconnected.
    pub(super) fn credit_notify(
        &mut self,
        kq: &Poller,
        sup_write_tag: usize,
        credit: u64,
        dropped: u64,
    ) -> bool {
        if credit == 0 && dropped == 0 {
            return true;
        }
        match self {
            Self::Local { ctrl_shm, child, .. } => {
                if child.is_some() {
                    let hdr = ctrl_shm.hdr();
                    if credit > 0 {
                        hdr.notify_consumed.fetch_add(credit, Ordering::Release);
                    }
                    if dropped > 0 {
                        hdr.notify_dropped.fetch_add(dropped, Ordering::Relaxed);
                    }
                }
                true
            }
            Self::Supervised { client, pipes, .. } => {
                if pipes.is_some() && !client.is_disconnected() {
                    client.queue_notify_ack(credit.min(1024) as u32, dropped.min(1024) as u32);
                    return client.flush_tx(kq, sup_write_tag);
                }
                true
            }
        }
    }

    /// Tears down the active local child (reaping it and returning uptime) or drops the
    /// active supervised pipes (sending EOF to `fsd` stdin).
    pub(super) fn drop_active_child(&mut self) -> Option<Duration> {
        match self {
            Self::Local { child, .. } => {
                let c = child.take()?;
                let uptime = c.started_at.elapsed();
                c.terminate_and_reap();
                Some(uptime)
            }
            Self::Supervised { pipes, .. } => {
                pipes.take();
                None
            }
        }
    }

    /// Resets local `CtrlShmRegion` counters and notes uptime in the local `RestartLimiter`.
    pub(super) fn reset_local_state(&mut self, uptime: Option<Duration>) {
        if let Self::Local { ctrl_shm, inval_prod, limiter, .. } = self {
            if let Some(u) = uptime {
                limiter.note_uptime(u);
            }
            ctrl_shm.reset_for_restart();
            *inval_prod = 0;
        }
    }

    /// Computes a local restart decision; returns `None` in `Supervised` or dry mode.
    pub(super) fn schedule_local_restart(
        &mut self,
        now: Instant,
        immediate_if_clear: bool,
    ) -> Option<RestartDecision> {
        let Self::Local { spawn_spec, limiter, .. } = self else {
            return None;
        };
        spawn_spec.as_ref()?;
        Some(limiter.schedule_restart(now, immediate_if_clear))
    }

    /// Requests a respawn from `FsdSupervisor`; returns `false` if the supervisor disconnected.
    pub(super) fn request_supervised_respawn(
        &mut self,
        kq: &Poller,
        sup_write_tag: usize,
        reason: u64,
    ) -> bool {
        let Self::Supervised { client, has_fsd, .. } = self else {
            return true;
        };
        if !*has_fsd || client.is_disconnected() {
            return true;
        }
        if !client.respawn_in_flight() {
            client.queue_respawn(reason);
        }
        client.flush_tx(kq, sup_write_tag)
    }

    pub(super) fn detach_supervisor(&mut self, kq: &Poller) {
        if let Self::Supervised { client, .. } = self {
            client.detach_from_poller(kq);
        }
    }
}
