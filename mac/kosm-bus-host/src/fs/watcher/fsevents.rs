// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native macOS CoreServices FSEvents watcher.
use super::*;
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::ptr::addr_of;

type CFAllocatorRef = *const c_void;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type FSEventStreamRef = *mut c_void;
type ConstFSEventStreamRef = *const c_void;
type DispatchQueue = *mut c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: u64 = 0xffff_ffff_ffff_ffff;
const K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER: u32 = 0x0000_0002;
const K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS: u32 = 0x0000_0010;

const K_FS_EVENT_FLAG_MUST_SCAN_SUBDIRS: u32 = 0x0000_0001;
const K_FS_EVENT_FLAG_USER_DROPPED: u32 = 0x0000_0002;
const K_FS_EVENT_FLAG_KERNEL_DROPPED: u32 = 0x0000_0004;
const K_FS_EVENT_FLAG_EVENT_IDS_WRAPPED: u32 = 0x0000_0008;
const K_FS_EVENT_FLAG_ROOT_CHANGED: u32 = 0x0000_0020;
const K_FS_EVENT_FLAG_ITEM_CREATED: u32 = 0x0000_0100;
const K_FS_EVENT_FLAG_ITEM_REMOVED: u32 = 0x0000_0200;
const K_FS_EVENT_FLAG_ITEM_INODE_META_MOD: u32 = 0x0000_0400;
const K_FS_EVENT_FLAG_ITEM_RENAMED: u32 = 0x0000_0800;
const K_FS_EVENT_FLAG_ITEM_MODIFIED: u32 = 0x0000_1000;
const K_FS_EVENT_FLAG_ITEM_CHANGE_OWNER: u32 = 0x0000_4000;
const K_FS_EVENT_FLAG_ITEM_XATTR_MOD: u32 = 0x0000_8000;

type FSEventStreamCallback = unsafe extern "C" fn(
    stream_ref: ConstFSEventStreamRef,
    client_callback_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
);

#[repr(C)]
struct FSEventStreamContext {
    version: libc::c_long,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

#[repr(C)]
struct CFArrayCallBacks {
    _opaque: [usize; 6],
}

unsafe extern "C" {
    static kCFTypeArrayCallBacks: CFArrayCallBacks;

    fn CFStringCreateWithCString(alloc: CFAllocatorRef, c_str: *const c_char, encoding: u32) -> CFStringRef;
    fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: libc::c_long,
        call_backs: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    fn CFRelease(cf: CFTypeRef);

    fn FSEventStreamCreate(
        allocator: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *mut FSEventStreamContext,
        paths_to_watch: CFArrayRef,
        since_when: u64,
        latency: f64,
        flags: u32,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream_ref: FSEventStreamRef, q: DispatchQueue);
    fn FSEventStreamStart(stream_ref: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream_ref: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream_ref: FSEventStreamRef);
    fn FSEventStreamRelease(stream_ref: FSEventStreamRef);

    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_sync_f(queue: DispatchQueue, context: *mut c_void, work: unsafe extern "C" fn(*mut c_void));
    fn dispatch_release(object: DispatchQueue);
}

pub(in crate::fs) struct FsEventWatcher {
    stream: FSEventStreamRef,
    queue: DispatchQueue,
    ctx_ptr: *mut WatchContext,
}

// SAFETY: `FsEventWatcher` owns its GCD queue and FSEventStream; its raw pointers
// are never accessed via `&self` and are only torn down synchronously in `Drop` (`&mut self`).
unsafe impl Send for FsEventWatcher {}
unsafe impl Sync for FsEventWatcher {}

unsafe extern "C" fn watch_drain_noop(_unused: *mut c_void) {}

unsafe extern "C" fn fsevents_callback(
    _stream_ref: ConstFSEventStreamRef,
    client_callback_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    _event_ids: *const u64,
) {
    if client_callback_info.is_null() || event_paths.is_null() || event_flags.is_null() {
        return;
    }
    // SAFETY: `client_callback_info` is a live `WatchContext` kept alive until
    // `dispatch_sync_f` drains this serial queue in `FsEventWatcher::drop`.
    let ctx = unsafe { &*client_callback_info.cast::<WatchContext>() };
    let paths_ptr = event_paths.cast::<*const c_char>();
    let mut kicked = false;

    for i in 0..num_events {
        // SAFETY: `i < num_events` per CoreServices FSEvents contract.
        let f = unsafe { *event_flags.add(i) };
        let mut is_full = (f
            & (K_FS_EVENT_FLAG_MUST_SCAN_SUBDIRS
                | K_FS_EVENT_FLAG_USER_DROPPED
                | K_FS_EVENT_FLAG_KERNEL_DROPPED
                | K_FS_EVENT_FLAG_EVENT_IDS_WRAPPED
                | K_FS_EVENT_FLAG_ROOT_CHANGED))
            != 0;
        let is_removed = (f & (K_FS_EVENT_FLAG_ITEM_REMOVED | K_FS_EVENT_FLAG_ITEM_RENAMED)) != 0;
        let is_modified = (f
            & (K_FS_EVENT_FLAG_ITEM_CREATED
                | K_FS_EVENT_FLAG_ITEM_MODIFIED
                | K_FS_EVENT_FLAG_ITEM_INODE_META_MOD
                | K_FS_EVENT_FLAG_ITEM_XATTR_MOD
                | K_FS_EVENT_FLAG_ITEM_CHANGE_OWNER))
            != 0;

        if !is_full && !is_removed && !is_modified {
            continue;
        }

        // SAFETY: `i < num_events` and `paths_ptr[i]` is a NUL-terminated C path string.
        let raw_path = unsafe { *paths_ptr.add(i) };
        let mut rel: &[u8] = &[];
        if !raw_path.is_null() {
            // SAFETY: `raw_path` is a valid C string provided by CoreServices.
            let p_bytes = unsafe { CStr::from_ptr(raw_path) }.to_bytes();
            if p_bytes.starts_with(&ctx.root) {
                let tail = &p_bytes[ctx.root.len()..];
                if tail.is_empty() {
                    is_full = true;
                } else if tail[0] == b'/' {
                    let mut trimmed = &tail[1..];
                    while trimmed.last() == Some(&b'/') {
                        trimmed = &trimmed[..trimmed.len() - 1];
                    }
                    rel = trimmed;
                } else if !is_full {
                    continue;
                }
            } else if !is_full {
                continue;
            }
        } else if !is_full {
            continue;
        }

        kicked |= ctx.enqueue(rel, is_full, is_removed);
    }

    if kicked {
        ctx.inval_pipe.kick();
    }
}

impl FsEventWatcher {
    pub(in crate::fs) fn start(
        canonical_share: &Path,
        project: bool,
        ctrl_shm: Arc<CtrlShmRegion>,
        inval_queue: Arc<Mutex<InvalQueue>>,
        inval_pipe: Arc<PipePair>,
    ) -> Option<Self> {
        let mut root = canonical_share.as_os_str().as_bytes().to_vec();
        if root.len() < 2 || root[0] != b'/' {
            return None;
        }
        while root.len() > 1 && root.last() == Some(&b'/') {
            root.pop();
        }
        let c_root = CString::new(root.clone()).ok()?;

        // SAFETY: `c_root` is NUL-terminated UTF-8/POSIX path; CF objects released on all paths.
        let cf_root = unsafe {
            CFStringCreateWithCString(std::ptr::null(), c_root.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        };
        if cf_root.is_null() {
            return None;
        }
        // SAFETY: `cf_root` is a valid CFStringRef; `kCFTypeArrayCallBacks` is a CF static.
        let cf_paths =
            unsafe { CFArrayCreate(std::ptr::null(), &cf_root, 1, addr_of!(kCFTypeArrayCallBacks)) };
        // SAFETY: `cf_root` is retained by `cf_paths` (or we are aborting).
        unsafe { CFRelease(cf_root) };
        if cf_paths.is_null() {
            return None;
        }

        let ctx_ptr =
            Box::into_raw(Box::new(WatchContext { root, project, ctrl_shm, inval_queue, inval_pipe }));

        let mut fs_ctx = FSEventStreamContext {
            version: 0,
            info: ctx_ptr.cast(),
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };

        // NoDefer delivers the first change immediately; 5 ms latency coalesces bursts.
        // SAFETY: `fs_ctx` is copied by CoreServices; `cf_paths` is a valid CFArrayRef.
        let stream = unsafe {
            FSEventStreamCreate(
                std::ptr::null(),
                fsevents_callback,
                &mut fs_ctx,
                cf_paths,
                K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW,
                0.005,
                K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS | K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER,
            )
        };
        // SAFETY: `cf_paths` is no longer needed after `FSEventStreamCreate`.
        unsafe { CFRelease(cf_paths) };
        if stream.is_null() {
            // SAFETY: `stream` failed to create, so no callback can reference `ctx_ptr`.
            drop(unsafe { Box::from_raw(ctx_ptr) });
            return None;
        }

        // SAFETY: label is static NUL-terminated C string; NULL attr = DISPATCH_QUEUE_SERIAL.
        let queue = unsafe { dispatch_queue_create(c"kosm-fs.watch".as_ptr(), std::ptr::null()) };
        if queue.is_null() {
            // SAFETY: `stream` was created above and never started.
            unsafe { FSEventStreamRelease(stream) };
            // SAFETY: no callback ever ran on `ctx_ptr`.
            drop(unsafe { Box::from_raw(ctx_ptr) });
            return None;
        }

        // SAFETY: `stream` and `queue` are both valid.
        unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
        // SAFETY: `stream` has a dispatch queue attached.
        let started = unsafe { FSEventStreamStart(stream) };
        if started == 0 {
            // SAFETY: tear down stream and drain serial queue before freeing `ctx_ptr`.
            unsafe {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_sync_f(queue, std::ptr::null_mut(), watch_drain_noop);
                dispatch_release(queue);
                drop(Box::from_raw(ctx_ptr));
            }
            return None;
        }

        Some(Self { stream, queue, ctx_ptr })
    }
}

impl Drop for FsEventWatcher {
    fn drop(&mut self) {
        // Stop, invalidate, release stream, then run a synchronous barrier on the serial
        // GCD queue so all in-flight callbacks finish before `ctx_ptr` is freed.
        // SAFETY: `stream`, `queue`, and `ctx_ptr` were validly initialized in `start`.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_sync_f(self.queue, std::ptr::null_mut(), watch_drain_noop);
            dispatch_release(self.queue);
            drop(Box::from_raw(self.ctx_ptr));
        }
    }
}
