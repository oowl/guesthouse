// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Bounded two-lane parallel I/O worker pool and linearizable write-barrier tracker shared by
//! NVMe and VirtIO-Blk controllers.
//!
//! Design invariants:
//! - Lazy-spawned fixed pool of [`IO_POOL_THREADS`] (8) worker threads per controller with zero
//!   idle wakeups/s (workers sleep on a `Condvar` when both lanes are empty).
//! - Two bounded work lanes: `normal_q` (reads, writes, discards, write-zeroes) and `flush_q`
//!   (flush barriers). At most one worker executes a flush barrier at a time so at least 7
//!   workers remain dedicated to concurrent reads and writes (no flush head-of-line blocking and
//!   deadlock-free draining of prior writes).
//! - Strict FLUSH linearizability via [`WriteBarrier`]: modifying jobs receive a monotonic write
//!   sequence ticket atomically on enqueue; flush jobs snapshot the latest submitted write
//!   sequence atomically on enqueue and wait only for writes with `seq <= target` to finish their
//!   host `pwritev`/`discard`/`write_zeroes` before invoking `backend.flush()`.
//! - Deterministic `Arc` reclamation: each job and its [`PoolJobContext`] are fully dropped before
//!   [`QueueInflight::finish`] signals completion to `delete_sq()` / `reset()`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

/// Fixed number of worker threads lazily spawned per storage controller.
pub(crate) const IO_POOL_THREADS: usize = 8;
/// Maximum queued normal (read/write/discard/write-zeroes) jobs waiting for a worker.
const NORMAL_QUEUE_CAP: usize = 64;
/// Maximum queued flush barrier jobs waiting for the flush lane.
const FLUSH_QUEUE_CAP: usize = 32;

/// Scheduling class for a job submitted to [`BoundedIoPool`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum JobKind {
    /// Non-modifying, non-barrier command (e.g. read). Runs concurrently with everything.
    Read,
    /// Modifying command (write, write-zeroes, discard/DSM). Acquires a [`WriteTicket`] atomically
    /// on enqueue so subsequent flushes wait for its host write syscall to complete.
    Write,
    /// Flush barrier command. Runs on the flush lane (max 1 active), waits for prior writes
    /// (`seq <= target`) to complete, then runs `backend.flush()`.
    Flush,
}

/// Outcome of [`BoundedIoPool::submit`].
pub(crate) enum SubmitOutcome<J> {
    /// Job was accepted into the pool (or executed inline on spawn fallback).
    Accepted,
    /// Caller's `stop` flag or pool shutdown triggered before the job was accepted.
    Stopped(J),
}

// ---------------------------------------------------------------------------
// Per-Queue In-Flight Completion Tracker
// ---------------------------------------------------------------------------

/// Tracks in-flight pool jobs belonging to a single submission queue or virtqueue so queue
/// deletion (`ADM_DELETE_IO_SQ`) and device reset drain all jobs deterministically.
pub(crate) struct QueueInflight {
    count: AtomicU32,
    mu: Mutex<()>,
    cv: Condvar,
}

impl QueueInflight {
    pub(crate) const fn new() -> Self {
        Self { count: AtomicU32::new(0), mu: Mutex::new(()), cv: Condvar::new() }
    }

    #[inline]
    pub(crate) fn begin(&self) {
        self.count.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.count.load(Ordering::Acquire) == 0
    }

    #[inline]
    pub(crate) fn finish(&self) {
        if self.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            self.cv.notify_all();
        }
    }

    /// Block until every job dispatched for this queue has completed AND dropped its resources.
    pub(crate) fn wait_all_done(&self) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        while self.count.load(Ordering::Acquire) != 0 {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

// ---------------------------------------------------------------------------
// Linearizable Write Barrier Tracker
// ---------------------------------------------------------------------------

struct WriteBarrierInner {
    next_seq: u64,
    active_seqs: Vec<u64>,
}

/// Exact in-flight write sequence tracker guaranteeing FLUSH linearizability even under
/// out-of-order parallel write completion without blocking concurrent reads.
pub(crate) struct WriteBarrier {
    inner: Mutex<WriteBarrierInner>,
    cv: Condvar,
    waiters: AtomicU32,
}

impl WriteBarrier {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(WriteBarrierInner { next_seq: 1, active_seqs: Vec::with_capacity(128) }),
            cv: Condvar::new(),
            waiters: AtomicU32::new(0),
        }
    }

    /// Register a newly submitted modifying I/O and return its RAII [`WriteTicket`].
    pub(crate) fn begin_write(self: &Arc<Self>) -> WriteTicket {
        let seq = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let seq = inner.next_seq;
            inner.next_seq = inner.next_seq.wrapping_add(1).max(1);
            inner.active_seqs.push(seq);
            seq
        };
        WriteTicket { seq, barrier: Arc::clone(self) }
    }

    fn is_drained(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).active_seqs.is_empty()
    }

    /// Capture the highest write sequence submitted strictly prior to a FLUSH barrier.
    pub(crate) fn snapshot_seq(&self) -> u64 {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.next_seq - 1
    }

    /// Wait until every modifying I/O with sequence `<= target` has finished its host write.
    pub(crate) fn wait_until_drained(&self, target: u64) {
        if target == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active_seqs.iter().any(|&s| s <= target) {
            return;
        }
        self.waiters.fetch_add(1, Ordering::AcqRel);
        while inner.active_seqs.iter().any(|&s| s <= target) {
            inner = self.cv.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
        self.waiters.fetch_sub(1, Ordering::Release);
    }

    fn finish_write(&self, seq: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = inner.active_seqs.iter().position(|&s| s == seq) {
            inner.active_seqs.swap_remove(pos);
        }
        if self.waiters.load(Ordering::Acquire) > 0 {
            self.cv.notify_all();
        }
    }
}

/// RAII token for an active modifying I/O. Dropping it releases any waiting FLUSH barrier.
pub(crate) struct WriteTicket {
    seq: u64,
    barrier: Arc<WriteBarrier>,
}

impl Drop for WriteTicket {
    fn drop(&mut self) {
        self.barrier.finish_write(self.seq);
    }
}

/// Synchronization context passed to the pool job executor alongside the job payload.
pub(crate) struct PoolJobContext {
    /// Held by `JobKind::Write` jobs; callers should drop it immediately after `writev`/`discard`/
    /// `write_zeroes` finishes (before any FUA flush or completion posting).
    pub(crate) write_ticket: Option<WriteTicket>,
    /// Held by `JobKind::Flush` jobs; callers invoke `barrier.wait_until_drained(target)` before
    /// executing `backend.flush()`.
    pub(crate) flush_barrier: Option<(Arc<WriteBarrier>, u64)>,
}

impl PoolJobContext {
    /// Wait for prior writes if this is a flush job.
    #[inline]
    pub(crate) fn wait_flush_barrier(&self) {
        if let Some((ref barrier, target)) = self.flush_barrier {
            barrier.wait_until_drained(target);
        }
    }

    /// Release this job's write ticket early (immediately after host write completion).
    #[inline]
    pub(crate) fn release_write_ticket(&mut self) {
        drop(self.write_ticket.take());
    }
}

// ---------------------------------------------------------------------------
// Bounded Two-Lane Parallel I/O Worker Pool
// ---------------------------------------------------------------------------

struct PoolEntry<J> {
    job: J,
    ctx: PoolJobContext,
    inflight: Arc<QueueInflight>,
}

struct PoolState<J> {
    normal_q: VecDeque<PoolEntry<J>>,
    flush_q: VecDeque<PoolEntry<J>>,
    active_flushes: usize,
    stopping: bool,
}

struct PoolShared<J> {
    state: Mutex<PoolState<J>>,
    cv_work: Condvar,
    cv_space: Condvar,
    barrier: Arc<WriteBarrier>,
}

type ScratchFactory<S> = Arc<dyn Fn() -> S + Send + Sync>;
type JobExecutor<J, S> = Arc<dyn Fn(J, PoolJobContext, &mut S) + Send + Sync>;

/// Controller-owned bounded parallel I/O worker pool.
pub(crate) struct BoundedIoPool<J: Send + 'static, S: 'static> {
    name_prefix: String,
    num_threads: usize,
    shared: Arc<PoolShared<J>>,
    started: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
    make_scratch: ScratchFactory<S>,
    exec: JobExecutor<J, S>,
}

impl<J: Send + 'static, S: 'static> BoundedIoPool<J, S> {
    /// Create a lazy-started pool (spawns zero OS threads until the first [`Self::submit`]).
    pub(crate) fn new<F, E>(name_prefix: String, make_scratch: F, exec: E) -> Self
    where
        F: Fn() -> S + Send + Sync + 'static,
        E: Fn(J, PoolJobContext, &mut S) + Send + Sync + 'static,
    {
        Self {
            name_prefix,
            num_threads: IO_POOL_THREADS,
            shared: Arc::new(PoolShared {
                state: Mutex::new(PoolState {
                    normal_q: VecDeque::with_capacity(NORMAL_QUEUE_CAP),
                    flush_q: VecDeque::with_capacity(FLUSH_QUEUE_CAP),
                    active_flushes: 0,
                    stopping: false,
                }),
                cv_work: Condvar::new(),
                cv_space: Condvar::new(),
                barrier: Arc::new(WriteBarrier::new()),
            }),
            started: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
            make_scratch: Arc::new(make_scratch),
            exec: Arc::new(exec),
        }
    }

    /// Lazily spawn pool worker threads on first async dispatch.
    /// Returns `true` if the worker pool is running, or `false` if thread creation failed and
    /// callers should execute the job synchronously as a fallback.
    fn ensure_started(&self) -> bool {
        if self.started.load(Ordering::Acquire) {
            return true;
        }
        let mut handles = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        if self.started.load(Ordering::Acquire) {
            return true;
        }
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopping = false;
        }
        for i in 0..self.num_threads {
            let shared = Arc::clone(&self.shared);
            let make_scratch = Arc::clone(&self.make_scratch);
            let exec = Arc::clone(&self.exec);
            let name = format!("{}-io{i}", self.name_prefix);
            match thread::Builder::new().name(name).spawn(move || {
                let scratch = make_scratch();
                worker_loop(shared, scratch, exec);
            }) {
                Ok(h) => handles.push(h),
                Err(_) => break,
            }
        }
        // Require at least 2 workers (1 flush lane + >= 1 normal lane) so flushes never deadlock
        // behind unpopped writes in `normal_q`.
        if handles.len() < 2 {
            {
                let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                st.stopping = true;
                self.shared.cv_work.notify_all();
            }
            for h in handles.drain(..) {
                let _ = h.join();
            }
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopping = false;
            return false;
        }
        self.started.store(true, Ordering::Release);
        true
    }

    /// Submit a job to the appropriate lane, waiting on backpressure if that lane is full.
    /// Returns [`SubmitOutcome::Stopped`] without recording `inflight` if `stop` is raised.
    pub(crate) fn submit(
        &self,
        job: J,
        kind: JobKind,
        inflight: Arc<QueueInflight>,
        stop: &AtomicBool,
    ) -> SubmitOutcome<J> {
        if stop.load(Ordering::Acquire) {
            return SubmitOutcome::Stopped(job);
        }

        if !self.ensure_started() {
            // Graceful fallback when OS refuses thread spawning: execute inline synchronously.
            let ctx = match kind {
                JobKind::Read => PoolJobContext { write_ticket: None, flush_barrier: None },
                JobKind::Write => PoolJobContext {
                    write_ticket: Some(self.shared.barrier.begin_write()),
                    flush_barrier: None,
                },
                JobKind::Flush => {
                    let target = self.shared.barrier.snapshot_seq();
                    PoolJobContext {
                        write_ticket: None,
                        flush_barrier: Some((Arc::clone(&self.shared.barrier), target)),
                    }
                }
            };
            let mut scratch = (self.make_scratch)();
            (self.exec)(job, ctx, &mut scratch);
            return SubmitOutcome::Accepted;
        }

        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if stop.load(Ordering::Acquire) || st.stopping {
                return SubmitOutcome::Stopped(job);
            }
            let has_space = match kind {
                JobKind::Read | JobKind::Write => st.normal_q.len() < NORMAL_QUEUE_CAP,
                JobKind::Flush => st.flush_q.len() < FLUSH_QUEUE_CAP,
            };
            if has_space {
                break;
            }
            st = self.shared.cv_space.wait(st).unwrap_or_else(|e| e.into_inner());
        }

        // Assign write sequence / flush snapshot atomically while holding `shared.state` so
        // every write with `seq <= flush_target` is already enqueued ahead of any flush barrier.
        let ctx = match kind {
            JobKind::Read => PoolJobContext { write_ticket: None, flush_barrier: None },
            JobKind::Write => {
                PoolJobContext { write_ticket: Some(self.shared.barrier.begin_write()), flush_barrier: None }
            }
            JobKind::Flush => {
                let target = self.shared.barrier.snapshot_seq();
                PoolJobContext {
                    write_ticket: None,
                    flush_barrier: Some((Arc::clone(&self.shared.barrier), target)),
                }
            }
        };

        inflight.begin();
        let entry = PoolEntry { job, ctx, inflight };
        match kind {
            JobKind::Read | JobKind::Write => st.normal_q.push_back(entry),
            JobKind::Flush => st.flush_q.push_back(entry),
        }
        self.shared.cv_work.notify_one();
        SubmitOutcome::Accepted
    }

    /// Wake any queue submitter currently blocked waiting for work-queue capacity (called when
    /// deleting an individual SQ or resetting a device).
    pub(crate) fn wake_submitters(&self) {
        let _st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.cv_space.notify_all();
    }

    /// Whether no modifying I/O is on its way to the disk.
    pub(crate) fn has_written(&self) -> bool {
        self.shared.barrier.is_drained()
    }

    /// Wait for all currently submitted modifying I/Os to finish their host writes (used before
    /// synchronous controller flush / VWC disable / shutdown notification).
    pub(crate) fn wait_pending_writes(&self) {
        let target = self.shared.barrier.snapshot_seq();
        self.shared.barrier.wait_until_drained(target);
    }

    /// Drain all queued jobs, stop and join all spawned worker threads, and leave the pool clean
    /// for subsequent lazy restart after controller reset.
    pub(crate) fn shutdown(&self) {
        let mut handles = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        if handles.is_empty() {
            self.started.store(false, Ordering::Release);
            return;
        }
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopping = true;
            self.shared.cv_work.notify_all();
            self.shared.cv_space.notify_all();
        }
        for h in handles.drain(..) {
            let _ = h.join();
        }
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopping = false;
        }
        self.started.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn active_worker_count(&self) -> usize {
        self.threads.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl<J: Send + 'static, S: 'static> Drop for BoundedIoPool<J, S> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct FinishGuard<'a, J> {
    inflight: Option<Arc<QueueInflight>>,
    shared: &'a PoolShared<J>,
    is_flush: bool,
}

impl<J> Drop for FinishGuard<'_, J> {
    fn drop(&mut self) {
        if self.is_flush {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_flushes -= 1;
            if !st.flush_q.is_empty() || st.stopping {
                self.shared.cv_work.notify_all();
            }
        }
        if let Some(inf) = self.inflight.take() {
            inf.finish();
        }
    }
}

fn worker_loop<J: Send + 'static, S>(shared: Arc<PoolShared<J>>, mut scratch: S, exec: JobExecutor<J, S>) {
    loop {
        let (entry, is_flush) = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.active_flushes == 0 && !st.flush_q.is_empty() {
                    let e = st.flush_q.pop_front().unwrap();
                    st.active_flushes += 1;
                    shared.cv_space.notify_one();
                    break (e, true);
                }
                if let Some(e) = st.normal_q.pop_front() {
                    shared.cv_space.notify_one();
                    break (e, false);
                }
                if st.stopping && st.flush_q.is_empty() {
                    return;
                }
                st = shared.cv_work.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };

        let PoolEntry { job, ctx, inflight } = entry;
        let _guard = FinishGuard { inflight: Some(inflight), shared: &shared, is_flush };
        // `job` and `ctx` are moved into `exec` and fully dropped BEFORE `_guard` drops and
        // signals `inflight.finish()`, guaranteeing zero lingering `Arc` references.
        exec(job, ctx, &mut scratch);
    }
}
