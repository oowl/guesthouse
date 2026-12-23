// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Recursive Linux share directory notifications with bounded watch fallback.
//! Both shutdown and changes wake the poller.

use super::*;
use crate::os_poll::{Event, Poller};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STOP: usize = 0;
const CHANGES: usize = 1;
const MAX_INOTIFY_WATCHES: usize = 4096;
const SATURATED_POLL_INTERVAL: Duration = Duration::from_millis(500);
const REMOVED: u32 = libc::IN_DELETE | libc::IN_MOVED_FROM;
const INVALIDATED: u32 = libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED | libc::IN_UNMOUNT;
const MASK: u32 = REMOVED
    | libc::IN_MOVED_TO
    | libc::IN_CREATE
    | libc::IN_CLOSE_WRITE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_DONT_FOLLOW
    | libc::IN_ONLYDIR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchAdd {
    Ok,
    Saturated,
    Failed,
}

impl WatchAdd {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Saturated, _) | (_, Self::Saturated) => Self::Saturated,
            (Self::Failed, _) | (_, Self::Failed) => Self::Failed,
            (Self::Ok, Self::Ok) => Self::Ok,
        }
    }
}

struct WatchState {
    root: PathBuf,
    root_wd: i32,
    watches: HashMap<i32, PathBuf>,
    paths: HashMap<PathBuf, i32>,
    max_watches: usize,
    saturated: bool,
}

impl WatchState {
    fn new(root: PathBuf, root_wd: i32, max_watches: usize) -> Self {
        let mut watches = HashMap::new();
        let mut paths = HashMap::new();
        watches.insert(root_wd, PathBuf::new());
        paths.insert(PathBuf::new(), root_wd);
        Self { root, root_wd, watches, paths, max_watches, saturated: false }
    }

    fn record_watch(&mut self, wd: i32, rel: PathBuf) {
        if let Some(old_rel) = self.watches.insert(wd, rel.clone())
            && old_rel != rel
            && self.paths.get(&old_rel) == Some(&wd)
        {
            self.paths.remove(&old_rel);
        }
        self.paths.insert(rel, wd);
    }

    fn remove_wd(&mut self, wd: i32) {
        if let Some(rel) = self.watches.remove(&wd)
            && self.paths.get(&rel) == Some(&wd)
        {
            self.paths.remove(&rel);
        }
    }

    fn remove_subtree(&mut self, fd: RawFd, prefix: &Path) {
        let stale: Vec<(i32, PathBuf)> = self
            .watches
            .iter()
            .filter(|(_, rel)| !rel.as_os_str().is_empty() && rel.starts_with(prefix))
            .map(|(&wd, rel)| (wd, rel.clone()))
            .collect();
        for (wd, rel) in stale {
            self.watches.remove(&wd);
            if self.paths.get(&rel) == Some(&wd) {
                self.paths.remove(&rel);
            }
            // SAFETY: `fd` is our open inotify descriptor and `wd` was returned by `inotify_add_watch`.
            unsafe { libc::inotify_rm_watch(fd, wd) };
        }
    }

    fn prune_nonexistent(&mut self, fd: RawFd) {
        let stale: Vec<(i32, PathBuf)> = self
            .watches
            .iter()
            .filter(|&(&wd, rel)| {
                if wd == self.root_wd || rel.as_os_str().is_empty() {
                    return false;
                }
                let full = self.root.join(rel);
                match fs::symlink_metadata(&full) {
                    Ok(meta) => !meta.file_type().is_dir(),
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => false,
                    Err(_) => true,
                }
            })
            .map(|(&wd, rel)| (wd, rel.clone()))
            .collect();
        for (wd, rel) in stale {
            self.watches.remove(&wd);
            if self.paths.get(&rel) == Some(&wd) {
                self.paths.remove(&rel);
            }
            // SAFETY: `fd` is our open inotify descriptor and `wd` was returned by `inotify_add_watch`.
            unsafe { libc::inotify_rm_watch(fd, wd) };
        }
    }
}

pub(in crate::fs) struct FsEventWatcher {
    stop: Arc<PipePair>,
    worker: Option<JoinHandle<()>>,
}

impl FsEventWatcher {
    pub(in crate::fs) fn start(
        canonical_share: &Path,
        project: bool,
        ctrl_shm: Arc<CtrlShmRegion>,
        inval_queue: Arc<Mutex<InvalQueue>>,
        inval_pipe: Arc<PipePair>,
    ) -> Option<Self> {
        Self::start_with_cap(
            canonical_share,
            project,
            ctrl_shm,
            inval_queue,
            inval_pipe,
            MAX_INOTIFY_WATCHES,
            SATURATED_POLL_INTERVAL,
        )
    }

    fn start_with_cap(
        canonical_share: &Path,
        project: bool,
        ctrl_shm: Arc<CtrlShmRegion>,
        inval_queue: Arc<Mutex<InvalQueue>>,
        inval_pipe: Arc<PipePair>,
        max_watches: usize,
        saturated_interval: Duration,
    ) -> Option<Self> {
        let path = crate::shm::c_path(canonical_share).ok()?;
        // SAFETY: inotify_init1 takes only flags and returns a fresh descriptor.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: raw is newly allocated, and path is NUL terminated.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `raw` is a valid inotify fd and `path` is NUL terminated.
        let root_wd = unsafe { libc::inotify_add_watch(raw, path.as_ptr(), MASK) };
        if root_wd < 0 {
            return None;
        }
        let ctx = WatchContext { project, ctrl_shm, inval_queue, inval_pipe };
        let mut state = WatchState::new(canonical_share.to_path_buf(), root_wd, max_watches.max(1));
        let initial = walk_and_watch(raw, &mut state, Path::new(""), &ctx, false);
        if initial == WatchAdd::Saturated {
            state.saturated = true;
        }
        if initial != WatchAdd::Ok && ctx.enqueue(&[], true, false) {
            ctx.inval_pipe.kick();
        }
        let stop = Arc::new(PipePair::new().ok()?);
        let poller = Poller::new().ok()?;
        poller.add_read(stop.read_fd(), STOP).ok()?;
        poller.add_read(raw, CHANGES).ok()?;
        let worker = thread::Builder::new()
            .name("kosm-fs-watch".into())
            .spawn(move || {
                let mut events = [Event::default(); 4];
                let mut next_fallback = state.saturated.then(|| Instant::now() + saturated_interval);
                loop {
                    if state.saturated {
                        next_fallback.get_or_insert_with(|| Instant::now() + saturated_interval);
                    } else {
                        next_fallback = None;
                    }
                    let timeout =
                        next_fallback.map(|deadline| deadline.saturating_duration_since(Instant::now()));
                    match poller.wait(&mut events, timeout) {
                        Ok(n) => {
                            if events[..n].iter().any(|e| e.tag == STOP)
                                || (events[..n].iter().any(|e| e.tag == CHANGES)
                                    && !read_changes(&fd, &mut state, &ctx))
                            {
                                break;
                            }
                            if state.saturated {
                                let now = Instant::now();
                                let deadline = *next_fallback.get_or_insert(now + saturated_interval);
                                if now >= deadline {
                                    // Unwatched subtrees exist beyond `max_watches`: bump the
                                    // host invalidation epoch conservatively so changes inside
                                    // unwatched directories are never permanently invisible,
                                    // even while watched directories stay continuously active.
                                    if ctx.enqueue(&[], true, false) {
                                        ctx.inval_pipe.kick();
                                    }
                                    next_fallback = Some(now + saturated_interval);
                                }
                            } else {
                                next_fallback = None;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .ok()?;
        Some(Self { stop, worker: Some(worker) })
    }
}

fn join_rel(parent: &Path, name: &[u8]) -> Option<PathBuf> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return None;
    }
    let entry = OsStr::from_bytes(name);
    if parent.as_os_str().is_empty() { Some(PathBuf::from(entry)) } else { Some(parent.join(entry)) }
}

fn add_single_watch(fd: RawFd, state: &mut WatchState, rel: &Path) -> Result<bool, WatchAdd> {
    let full = if rel.as_os_str().is_empty() { state.root.clone() } else { state.root.join(rel) };
    let meta = match fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(WatchAdd::Failed),
    };
    if !meta.file_type().is_dir() {
        return Ok(false);
    }
    if !state.paths.contains_key(rel) && state.watches.len() >= state.max_watches {
        return Err(WatchAdd::Saturated);
    }
    let c_path = crate::shm::c_path(&full).map_err(|_| WatchAdd::Failed)?;
    // SAFETY: `fd` is a valid inotify fd and `c_path` is NUL terminated.
    let wd = unsafe { libc::inotify_add_watch(fd, c_path.as_ptr(), MASK) };
    if wd < 0 {
        let err = io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => Ok(false),
            Some(libc::ENOSPC | libc::EMFILE | libc::ENOMEM) => Err(WatchAdd::Saturated),
            _ => Err(WatchAdd::Failed),
        };
    }
    state.record_watch(wd, rel.to_path_buf());
    Ok(true)
}

fn walk_and_watch(
    fd: RawFd,
    state: &mut WatchState,
    start_rel: &Path,
    ctx: &WatchContext,
    emit_existing: bool,
) -> WatchAdd {
    let mut stack = vec![start_rel.to_path_buf()];
    let mut status = WatchAdd::Ok;
    while let Some(rel) = stack.pop() {
        if !rel.as_os_str().is_empty() {
            if !ctx.project && has_hidden_or_ignorable_component(rel.as_os_str().as_bytes()) {
                continue;
            }
            match add_single_watch(fd, state, &rel) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(WatchAdd::Saturated) => return WatchAdd::Saturated,
                Err(err) => {
                    status = status.merge(err);
                    continue;
                }
            }
        }
        let full = if rel.as_os_str().is_empty() { state.root.clone() } else { state.root.join(&rel) };
        let entries = match fs::read_dir(&full) {
            Ok(it) => it,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                status = status.merge(WatchAdd::Failed);
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                status = status.merge(WatchAdd::Failed);
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                status = status.merge(WatchAdd::Failed);
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(child_rel) = join_rel(&rel, name.as_bytes()) else { continue };
            if !ctx.project && has_hidden_or_ignorable_component(child_rel.as_os_str().as_bytes()) {
                continue;
            }
            if ft.is_dir() {
                if emit_existing {
                    let _ = ctx.enqueue(child_rel.as_os_str().as_bytes(), false, false);
                }
                stack.push(child_rel);
            } else if emit_existing {
                // Close the window where files are created inside a brand-new
                // subdirectory before `inotify_add_watch` attaches.
                let _ = ctx.enqueue(child_rel.as_os_str().as_bytes(), false, false);
            }
        }
    }
    status
}

fn process_inotify_buffer(
    fd: RawFd,
    mut data: &[u8],
    state: &mut WatchState,
    ctx: &WatchContext,
) -> (bool, bool) {
    let mut changed = false;
    let mut alive = true;
    while let Some((header, rest)) = data.split_at_checked(size_of::<libc::inotify_event>()) {
        // SAFETY: header holds a complete record header and may be unaligned.
        let event = unsafe { header.as_ptr().cast::<libc::inotify_event>().read_unaligned() };
        let Some((name, tail)) = rest.split_at_checked(event.len as usize) else { break };
        data = tail;
        let entry = name.split(|&b| b == 0).next().unwrap_or_default();
        let is_root = event.wd == state.root_wd;
        let is_overflow = event.mask & libc::IN_Q_OVERFLOW != 0;
        let is_ignored = event.mask & libc::IN_IGNORED != 0;
        let is_invalidated = event.mask & INVALIDATED != 0;

        if is_overflow {
            state.prune_nonexistent(fd);
            changed |= ctx.enqueue(&[], true, false);
            continue;
        }
        if is_invalidated {
            if is_root {
                alive = false;
            } else if is_ignored {
                state.remove_wd(event.wd);
            }
            changed |= ctx.enqueue(&[], true, false);
            continue;
        }

        let Some(parent_rel) = state.watches.get(&event.wd).cloned() else {
            changed |= ctx.enqueue(&[], true, false);
            continue;
        };
        let Some(child_rel) = join_rel(&parent_rel, entry) else {
            changed |= ctx.enqueue(&[], true, false);
            continue;
        };
        let rel_bytes = child_rel.as_os_str().as_bytes();
        let is_dir = event.mask & libc::IN_ISDIR != 0;
        let removed = event.mask & REMOVED != 0;

        if is_dir {
            if event.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                && (ctx.project || !has_hidden_or_ignorable_component(rel_bytes))
            {
                let add_status = walk_and_watch(fd, state, &child_rel, ctx, true);
                if add_status == WatchAdd::Saturated {
                    state.saturated = true;
                }
                if add_status != WatchAdd::Ok {
                    changed |= ctx.enqueue(&[], true, false);
                }
            } else if event.mask & libc::IN_MOVED_FROM != 0 {
                state.remove_subtree(fd, &child_rel);
            }
        }

        changed |= ctx.enqueue(rel_bytes, false, removed);
    }
    (changed, alive)
}

fn read_changes(fd: &OwnedFd, state: &mut WatchState, ctx: &WatchContext) -> bool {
    let mut buf = [0u8; 16 * 1024];
    // SAFETY: buf is writable and can hold a maximum-sized inotify record.
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return matches!(
            io::Error::last_os_error().kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
        );
    }
    if n == 0 {
        return false;
    }
    let (changed, alive) = process_inotify_buffer(fd.as_raw_fd(), &buf[..n as usize], state, ctx);
    if changed {
        ctx.inval_pipe.kick();
    }
    alive
}

impl Drop for FsEventWatcher {
    fn drop(&mut self) {
        self.stop.kick();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn inotify_filters_hidden_names_and_reports_rename_and_delete() {
    use crate::fs::tests::TempDir;
    use std::time::{Duration, Instant};

    let dir = TempDir::new("inotify");
    let queue = Arc::new(Mutex::new(InvalQueue::default()));
    let pipe = Arc::new(PipePair::new().unwrap());
    let ctrl = Arc::new(CtrlShmRegion::create().unwrap());
    let watcher = FsEventWatcher::start(dir.path(), false, ctrl, queue.clone(), pipe.clone()).unwrap();
    let poller = Poller::new().unwrap();
    poller.add_read(pipe.read_fd(), CHANGES).unwrap();
    let hidden = dir.path().join(".hidden");
    let visible = dir.path().join("visible");
    std::fs::write(&hidden, b"x").unwrap();
    std::fs::rename(hidden, &visible).unwrap();
    std::fs::remove_file(visible).unwrap();

    let mut events = [Event::default(); 2];
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        assert_eq!(poller.wait(&mut events, Some(timeout)).unwrap(), 1);
        pipe.drain();
        let q = queue.lock().unwrap();
        if q.events.iter().any(|e| e.flags == GHFS_DB_FLAG_REMOVED) {
            assert!(!q.overflow);
            assert_eq!(q.events.len(), 2);
            assert_eq!(q.events[0].flags, 0);
            assert!(q.events.iter().all(|e| e.path == b"visible"));
            break;
        }
    }
    drop(watcher);
}

#[test]
fn inotify_watches_nested_and_newly_created_subdirectories() {
    use crate::fs::tests::TempDir;
    use std::time::{Duration, Instant};

    let wait_for = |poller: &Poller,
                    pipe: &PipePair,
                    queue: &Mutex<InvalQueue>,
                    path: &[u8],
                    flags: u8,
                    skip: usize|
     -> usize {
        let mut events = [Event::default(); 2];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            {
                let q = queue.lock().unwrap();
                assert!(
                    !q.overflow,
                    "unexpected overflow while waiting for {:?}",
                    String::from_utf8_lossy(path)
                );
                if let Some(idx) = q
                    .events
                    .iter()
                    .enumerate()
                    .skip(skip)
                    .find_map(|(i, e)| (e.path == path && e.flags == flags).then_some(i))
                {
                    return idx + 1;
                }
            }
            let timeout = deadline.saturating_duration_since(Instant::now());
            assert_eq!(poller.wait(&mut events, Some(timeout)).unwrap(), 1);
            pipe.drain();
        }
    };

    let dir = TempDir::new("inotify_nested");
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();

    let queue = Arc::new(Mutex::new(InvalQueue::default()));
    let pipe = Arc::new(PipePair::new().unwrap());
    let ctrl = Arc::new(CtrlShmRegion::create().unwrap());
    let watcher = FsEventWatcher::start(dir.path(), false, ctrl, queue.clone(), pipe.clone()).unwrap();
    let poller = Poller::new().unwrap();
    poller.add_read(pipe.read_fd(), CHANGES).unwrap();

    // Pre-existing nested directory: create, modify, delete.
    let nested = sub.join("nested.txt");
    std::fs::write(&nested, b"one").unwrap();
    let after_create = wait_for(&poller, &pipe, &queue, b"sub/nested.txt", 0, 0);
    std::fs::write(&nested, b"two").unwrap();
    let after_modify = wait_for(&poller, &pipe, &queue, b"sub/nested.txt", 0, after_create);
    std::fs::remove_file(&nested).unwrap();
    let after_delete =
        wait_for(&poller, &pipe, &queue, b"sub/nested.txt", GHFS_DB_FLAG_REMOVED, after_modify);

    // Newly created directory: create dir, then create, modify, delete file inside it.
    let new_sub = dir.path().join("new_sub");
    std::fs::create_dir(&new_sub).unwrap();
    let after_mkdir = wait_for(&poller, &pipe, &queue, b"new_sub", 0, after_delete);
    let fresh = new_sub.join("fresh.txt");
    std::fs::write(&fresh, b"alpha").unwrap();
    let after_fresh_create = wait_for(&poller, &pipe, &queue, b"new_sub/fresh.txt", 0, after_mkdir);
    std::fs::write(&fresh, b"beta").unwrap();
    let after_fresh_modify = wait_for(&poller, &pipe, &queue, b"new_sub/fresh.txt", 0, after_fresh_create);
    std::fs::remove_file(&fresh).unwrap();
    let _ = wait_for(&poller, &pipe, &queue, b"new_sub/fresh.txt", GHFS_DB_FLAG_REMOVED, after_fresh_modify);

    drop(watcher);
}

#[test]
fn inotify_skips_symlinks_and_falls_back_when_watch_cap_exceeded() {
    use crate::fs::tests::TempDir;

    let outside = TempDir::new("inotify_outside");
    let dir = TempDir::new("inotify_cap");
    let d1 = dir.path().join("d1");
    let d2 = dir.path().join("d2");
    std::fs::create_dir(&d1).unwrap();
    std::fs::create_dir(&d2).unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link_dir")).unwrap();

    // Cap of 2 watches (root + 1 subdir): second subdir triggers saturated fallback.
    let queue = Arc::new(Mutex::new(InvalQueue::default()));
    let pipe = Arc::new(PipePair::new().unwrap());
    let ctrl = Arc::new(CtrlShmRegion::create().unwrap());
    let watcher = FsEventWatcher::start_with_cap(
        dir.path(),
        false,
        Arc::clone(&ctrl),
        queue.clone(),
        pipe.clone(),
        2,
        Duration::from_millis(25),
    )
    .unwrap();
    assert!(queue.lock().unwrap().overflow);
    let initial_epoch = ctrl.hdr().host_epoch.load(Ordering::Acquire);
    queue.lock().unwrap().overflow = false;
    pipe.drain();
    // Subsequent change inside an unwatched subdirectory must still advance host_epoch + overflow.
    // Directory order decides which one got the last watch, so change both and wait for the
    // overflow: the watched one advances host_epoch without it.
    std::fs::write(d1.join("changed.txt"), b"changed").unwrap();
    std::fs::write(d2.join("changed.txt"), b"changed").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !queue.lock().unwrap().overflow {
        assert!(std::time::Instant::now() < deadline, "saturated fallback did not report an overflow");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(ctrl.hdr().host_epoch.load(Ordering::Acquire), initial_epoch);
    drop(watcher);

    // With room for all real dirs, the symlink target stays unwatched and does not overflow.
    let queue = Arc::new(Mutex::new(InvalQueue::default()));
    let pipe = Arc::new(PipePair::new().unwrap());
    let ctrl = Arc::new(CtrlShmRegion::create().unwrap());
    let watcher = FsEventWatcher::start_with_cap(
        dir.path(),
        false,
        ctrl,
        queue.clone(),
        pipe.clone(),
        3,
        Duration::from_millis(25),
    )
    .unwrap();
    assert!(!queue.lock().unwrap().overflow);
    drop(watcher);
}

#[test]
fn inotify_saturated_fallback_fires_under_continuous_watched_activity() {
    use crate::fs::tests::TempDir;

    let dir = TempDir::new("inotify_sat_busy");
    std::fs::create_dir(dir.path().join("d1")).unwrap();
    std::fs::create_dir(dir.path().join("d2")).unwrap();

    let queue = Arc::new(Mutex::new(InvalQueue::default()));
    let pipe = Arc::new(PipePair::new().unwrap());
    let ctrl = Arc::new(CtrlShmRegion::create().unwrap());
    let watcher = FsEventWatcher::start_with_cap(
        dir.path(),
        false,
        Arc::clone(&ctrl),
        queue.clone(),
        pipe.clone(),
        2,
        Duration::from_millis(40),
    )
    .unwrap();
    assert!(queue.lock().unwrap().overflow);
    queue.lock().unwrap().overflow = false;
    queue.lock().unwrap().events.clear();
    pipe.drain();

    // Continuously churn the watched root directory faster than the 40 ms fallback interval
    // so `poller.wait` keeps returning `n > 0` instead of timing out with `0`.
    let active_file = dir.path().join("busy.txt");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut seq = 0u64;
    while !queue.lock().unwrap().overflow {
        assert!(Instant::now() < deadline, "saturated fallback starved under continuous watched activity");
        std::fs::write(&active_file, seq.to_le_bytes()).unwrap();
        seq += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(watcher);
}

#[test]
fn inotify_overflow_prunes_nonexistent_watches_to_reclaim_capacity() {
    use crate::fs::tests::TempDir;

    let dir = TempDir::new("inotify_overflow_prune");
    let d1 = dir.path().join("d1");
    let d2 = dir.path().join("d2");
    let d3 = dir.path().join("d3");
    std::fs::create_dir(&d1).unwrap();
    std::fs::create_dir(&d2).unwrap();

    // SAFETY: inotify_init1 takes only flags and returns a fresh descriptor.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(raw >= 0);
    // SAFETY: raw is a fresh owned inotify descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let root_c = crate::shm::c_path(dir.path()).unwrap();
    // SAFETY: valid fd and NUL-terminated path.
    let root_wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), root_c.as_ptr(), MASK) };
    assert!(root_wd >= 0);

    let ctx = WatchContext {
        project: false,
        ctrl_shm: Arc::new(CtrlShmRegion::create().unwrap()),
        inval_queue: Arc::new(Mutex::new(InvalQueue::default())),
        inval_pipe: Arc::new(PipePair::new().unwrap()),
    };
    let mut state = WatchState::new(dir.path().to_path_buf(), root_wd, 3);
    assert_eq!(add_single_watch(fd.as_raw_fd(), &mut state, Path::new("d1")), Ok(true));
    assert_eq!(add_single_watch(fd.as_raw_fd(), &mut state, Path::new("d2")), Ok(true));
    assert_eq!(state.watches.len(), 3);

    // Delete `d1` without draining `IN_IGNORED` (simulating a dropped event during queue overflow).
    std::fs::remove_dir(&d1).unwrap();
    std::fs::create_dir(&d3).unwrap();
    assert_eq!(add_single_watch(fd.as_raw_fd(), &mut state, Path::new("d3")), Err(WatchAdd::Saturated));

    // Deliver a synthetic `IN_Q_OVERFLOW` record through `process_inotify_buffer`.
    let overflow = libc::inotify_event { wd: -1, mask: libc::IN_Q_OVERFLOW, cookie: 0, len: 0 };
    // SAFETY: `overflow` is an initialized POD struct.
    let bytes = unsafe {
        std::slice::from_raw_parts((&raw const overflow).cast::<u8>(), size_of::<libc::inotify_event>())
    };
    let (changed, alive) = process_inotify_buffer(fd.as_raw_fd(), bytes, &mut state, &ctx);
    assert!(changed && alive);
    assert!(ctx.inval_queue.lock().unwrap().overflow);

    // Dead watch `d1` was pruned, freeing capacity for `d3` while keeping `root` and `d2`.
    assert_eq!(state.watches.len(), 2);
    assert!(!state.paths.contains_key(Path::new("d1")));
    assert!(state.paths.contains_key(Path::new("d2")));
    assert_eq!(add_single_watch(fd.as_raw_fd(), &mut state, Path::new("d3")), Ok(true));
    assert_eq!(state.watches.len(), 3);
}
