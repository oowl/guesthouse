// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! libvirglrenderer.so.1 (virglrenderer 1.3, callback ABI v4). The renderer is
//! process-global. Only the worker loop calls it. Its fence threads only touch Cookie.

use crate::Mode;
use crate::backend::*;
use crate::proto::*;
use guesthouse_gpu_worker_proto::MAX_GPU_WORKER_PAYLOAD;
use libc::{c_char, c_int, c_void, iovec};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::ptr::{NonNull, null_mut};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

const USE_EGL: c_int = 1;
const THREAD_SYNC: c_int = 1 << 1;
const USE_EXTERNAL_BLOB: c_int = 1 << 5;
const VENUS: c_int = 1 << 6;
const ASYNC_FENCE_CB: c_int = 1 << 8;
const RENDER_SERVER: c_int = 1 << 9;
const DRM: c_int = 1 << 10;

#[repr(C)]
struct BlobArgs {
    handle: u32,
    ctx_id: u32,
    blob_mem: u32,
    blob_flags: u32,
    blob_id: u64,
    size: u64,
    iovs: *const iovec,
    count: u32,
}

#[repr(C)]
struct Callbacks {
    version: c_int,
    write_fence: extern "C" fn(*mut c_void, u32),
    create_gl_context: Option<extern "C" fn(*mut c_void, c_int, *mut c_void) -> *mut c_void>,
    destroy_gl_context: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    make_current: Option<extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int>,
    get_drm_fd: extern "C" fn(*mut c_void) -> c_int,
    write_context_fence: extern "C" fn(*mut c_void, u32, u32, u64),
    get_server_fd: Option<extern "C" fn(*mut c_void, u32) -> c_int>,
    get_egl_display: Option<extern "C" fn(*mut c_void) -> *mut c_void>,
}

struct Cookie {
    path: CString,
    fences: Fences,
}

/// Keep the callback's full identity, including its timeline. The guest fence
/// ID stays in the request header and can be reused on different timelines.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Fence {
    Global(u32),
    Context { ctx: u32, ring: u32, token: u64 },
}

#[derive(Default)]
struct Pending {
    last_token: u32,
    outstanding: HashSet<Fence>,
}

#[derive(Default)]
pub(crate) struct Fences {
    pending: Mutex<Pending>,
    done: Condvar,
}

impl Fences {
    pub fn submit_and_wait(
        &self,
        header: Header,
        deadline: Instant,
        submit: impl FnOnce(Fence) -> Result<(), FenceError>,
    ) -> Result<(), FenceError> {
        let fence = {
            let mut pending = self.pending.lock().map_err(|_| FenceError)?;
            // The global API only accepts 32 bits. Never replace a live token on wrap.
            let token = pending.last_token.wrapping_add(1).max(1);
            pending.last_token = token;
            let fence = if header.flags & RING != 0 {
                Fence::Context { ctx: header.context, ring: header.ring.into(), token: token.into() }
            } else {
                Fence::Global(token)
            };
            if !pending.outstanding.insert(fence) {
                return Err(FenceError);
            }
            fence
        };
        // Register before submission and release the lock for synchronous callbacks.
        submit(fence)?;
        let pending = self.pending.lock().map_err(|_| FenceError)?;
        let (pending, _) = self
            .done
            .wait_timeout_while(pending, deadline.saturating_duration_since(Instant::now()), |state| {
                state.outstanding.contains(&fence)
            })
            .map_err(|_| FenceError)?;
        // Submission itself can block past the deadline and then invoke a callback.
        // Never discard a still-live token on the timeout path.
        if pending.outstanding.contains(&fence) || Instant::now() > deadline {
            return Err(FenceError);
        }
        Ok(())
    }

    pub fn retire(&self, fence: Fence) {
        if let Ok(mut pending) = self.pending.lock()
            && pending.outstanding.remove(&fence)
        {
            self.done.notify_all();
        }
    }

    pub fn reset(&self) {
        // Keep the counter moving across reset so late callbacks cannot match new work.
        if let Ok(mut pending) = self.pending.lock() {
            pending.outstanding.clear();
        }
    }
}

extern "C" fn drm_fd(ptr: *mut c_void) -> c_int {
    // SAFETY: init's cookie is valid until cleanup has joined the callback threads.
    // Open a new DRM file description per context. The renderer owns the returned fd.
    unsafe {
        libc::open((*ptr.cast::<Cookie>()).path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW)
    }
}

extern "C" fn retire(ptr: *mut c_void, token: u32) {
    // SAFETY: same cookie lifetime as drm_fd. The mutex serializes callbacks with submission.
    let cookie = unsafe { &*ptr.cast::<Cookie>() };
    cookie.fences.retire(Fence::Global(token));
}

extern "C" fn retire_context(ptr: *mut c_void, ctx: u32, ring: u32, token: u64) {
    // SAFETY: same cookie lifetime and synchronization as retire.
    let cookie = unsafe { &*ptr.cast::<Cookie>() };
    cookie.fences.retire(Fence::Context { ctx, ring, token });
}

#[test]
fn later_submissions_cannot_clobber_an_outstanding_callback_token() {
    let cookie = Cookie { path: CString::default(), fences: Fences::default() };
    let ptr = (&raw const cookie).cast_mut().cast();
    let header = Header { flags: FENCE, ..Header::default() };
    let fences = &cookie.fences;
    // Leave the first token outstanding, then simulate synchronous retirement
    // of a second submission with the same guest fence ID.
    assert!(fences.submit_and_wait(header, Instant::now(), |_| Ok(())).is_err());
    fences.pending.lock().unwrap().last_token = u32::MAX;
    assert!(fences.submit_and_wait(header, Instant::now(), |_| panic!("reused live token")).is_err());
    fences
        .submit_and_wait(header, Instant::now() + std::time::Duration::from_secs(3), |fence| {
            let Fence::Global(token) = fence else { panic!() };
            assert_eq!(fences.pending.lock().unwrap().outstanding.len(), 2);
            retire(ptr, token);
            Ok(())
        })
        .unwrap();
    assert!(fences.pending.lock().unwrap().outstanding.contains(&Fence::Global(1)));
    retire(ptr, 1);
    assert!(fences.pending.lock().unwrap().outstanding.is_empty());
}

#[test]
fn callback_after_the_submission_deadline_is_a_fault() {
    let cookie = Cookie { path: CString::default(), fences: Fences::default() };
    let ptr = (&raw const cookie).cast_mut().cast();
    let header = Header { flags: FENCE | RING, context: 5, ring: 7, ..Header::default() };
    let expired = Instant::now() - std::time::Duration::from_millis(1);
    let result = cookie.fences.submit_and_wait(header, expired, |fence| {
        let Fence::Context { ctx, ring, token } = fence else { panic!() };
        retire_context(ptr, ctx, ring, token);
        Ok(())
    });
    assert!(matches!(result, Err(FenceError)));
    assert!(cookie.fences.pending.lock().unwrap().outstanding.is_empty());
}

struct Library(NonNull<c_void>);

fn loader_error() -> io::Error {
    // SAFETY: dlerror returns a thread-local NUL-terminated string until the next loader call.
    let error = unsafe { libc::dlerror() };
    if error.is_null() {
        return io::Error::other("could not load libvirglrenderer.so.1");
    }
    // SAFETY: checked above, copy the error immediately.
    io::Error::other(unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned())
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: a successful dlopen, released once, after renderer cleanup.
        unsafe {
            libc::dlclose(self.0.as_ptr());
        }
    }
}

impl Library {
    fn open(name: &CStr) -> io::Result<Self> {
        // SAFETY: NUL-terminated library name, immediate local symbol resolution.
        NonNull::new(unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) })
            .map(Self)
            .ok_or_else(loader_error)
    }

    fn symbol(&self, name: &'static CStr) -> io::Result<*mut c_void> {
        // SAFETY: the name is NUL terminated and this handle is open.
        let ptr = unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) };
        if ptr.is_null() { Err(loader_error()) } else { Ok(ptr) }
    }
}

// One declaration per exported C function, keeping casts next to the ABI types.
macro_rules! api {
    ($($name:ident ($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        pub(crate) struct Api {
            _library: Library,
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+
        }
        impl Api {
            pub fn load() -> io::Result<Self> {
                let library = Library::open(c"libvirglrenderer.so.1").or_else(|primary| {
                    Library::open(c"libvirglrenderer.so").map_err(|other| io::Error::other(format!("{primary}, {other}")))
                })?;
                Ok(Self {
                    $($name: {
                        let name = CStr::from_bytes_with_nul(concat!("virgl_renderer_", stringify!($name), "\0").as_bytes()).unwrap();
                        let symbol = library.symbol(name)?;
                        // SAFETY: POSIX dlsym on the corresponding function from virglrenderer.h.
                        unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(symbol) }
                    },)+
                    _library: library,
                })
            }
        }
    };
}

api! {
    init(*mut c_void, c_int, *mut Callbacks) -> c_int;
    cleanup(*mut c_void);
    reset();
    poll();
    get_cap_set(u32, *mut u32, *mut u32);
    fill_caps(u32, u32, *mut c_void);
    context_create_with_flags(u32, u32, u32, *const c_char) -> c_int;
    context_destroy(u32);
    ctx_attach_resource(c_int, c_int);
    ctx_detach_resource(c_int, c_int);
    resource_create(*mut Texture, *mut iovec, u32) -> c_int;
    resource_unref(u32);
    resource_attach_iov(c_int, *mut iovec, c_int) -> c_int;
    resource_detach_iov(c_int, *mut *mut iovec, *mut c_int);
    resource_create_blob(*const BlobArgs) -> c_int;
    resource_export_blob(u32, *mut u32, *mut c_int) -> c_int;
    resource_get_map_info(u32, *mut u32) -> c_int;
    resource_map(u32, *mut *mut c_void, *mut u64) -> c_int;
    resource_unmap(u32) -> c_int;
    transfer_write_iov(u32, u32, c_int, u32, u32, *mut [u32; 6], u64, *mut iovec, u32) -> c_int;
    transfer_read_iov(u32, u32, u32, u32, u32, *mut [u32; 6], u64, *mut iovec, c_int) -> c_int;
    submit_cmd(*mut c_void, c_int, c_int) -> c_int;
    create_fence(c_int, u32) -> c_int;
    context_create_fence(u32, u32, u32, u64) -> c_int;
}

struct Mapping {
    base: *mut c_void,
    size: usize,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the one complete mapping is owned until renderer cleanup.
        unsafe {
            libc::munmap(self.base, self.size);
        }
    }
}

pub(crate) struct DynamicVirglBackend {
    api: Api,
    _callbacks: Box<Callbacks>,
    cookie: Arc<Cookie>,
    caps: Vec<Capset>,
    mapping: Option<Mapping>,
    iovs: HashMap<u32, Vec<iovec>>,
}

// SAFETY: sole owner of the handle, mapping and all retained iovecs. Their addresses are
// stable on move. Only synchronized Cookie state is accessed concurrently by C callbacks.
unsafe impl Send for DynamicVirglBackend {}

impl Drop for DynamicVirglBackend {
    fn drop(&mut self) {
        // SAFETY: cookie, callbacks, all iovecs and the library remain live during cleanup.
        unsafe {
            (self.api.cleanup)(Arc::as_ptr(&self.cookie).cast_mut().cast());
        }
    }
}

fn status(result: c_int) -> Gpu<()> {
    match result {
        0 => Ok(()),
        e if e.unsigned_abs() == libc::ENOMEM as u32 => Err(NO_MEMORY),
        _ => Err(FAILED),
    }
}

impl DynamicVirglBackend {
    pub fn init(api: Api, mode: Mode, node: &Path) -> io::Result<Self> {
        let cookie = Arc::new(Cookie {
            path: CString::new(node.as_os_str().as_encoded_bytes())?,
            fences: Fences::default(),
        });
        let mut callbacks = Box::new(Callbacks {
            version: 4,
            write_fence: retire,
            write_context_fence: retire_context,
            get_drm_fd: drm_fd,
            create_gl_context: None,
            destroy_gl_context: None,
            make_current: None,
            get_server_fd: None,
            get_egl_display: None,
        });
        // DRM initialization requires asynchronous fence callbacks, and both
        // modes need exportable blobs and EGL for the common GL path.
        let (extra, primary) = match mode {
            Mode::Venus => (VENUS | RENDER_SERVER, VIRTIO_GPU_CAPSET_VENUS),
            _ => (DRM, VIRTIO_GPU_CAPSET_DRM),
        };
        let flags = USE_EGL | THREAD_SYNC | USE_EXTERNAL_BLOB | ASYNC_FENCE_CB | extra;
        // SAFETY: pinned heap storage for both pointers until cleanup. One renderer per process.
        let rc = unsafe { (api.init)(Arc::as_ptr(&cookie).cast_mut().cast(), flags, &raw mut *callbacks) };
        if rc != 0 {
            return Err(io::Error::other(format!("virgl_renderer_init({mode:?}) failed ({rc})")));
        }
        let mut backend =
            Self { api, _callbacks: callbacks, cookie, caps: vec![], mapping: None, iovs: HashMap::new() };
        for id in [primary, VIRTIO_GPU_CAPSET_VIRGL2] {
            let (mut version, mut size) = (0, 0);
            // SAFETY: libvirglrenderer calls its capset-info entry point get_cap_set;
            // the actual payload comes from fill_caps. Version zero is valid for DRM/Venus.
            unsafe {
                (backend.api.get_cap_set)(id, &raw mut version, &raw mut size);
            }
            if size > 0 && size as usize <= MAX_GPU_WORKER_PAYLOAD - HEADER {
                backend.caps.push(Capset { id, version, size });
            } else if id == primary {
                return Err(io::Error::other(format!("renderer lacks {mode:?} capset")));
            }
        }
        Ok(backend)
    }

    fn vectors(&mut self, ram: &GuestRam, backing: &Backing) -> Gpu<Vec<iovec>> {
        if backing.entries.is_empty() {
            return Ok(Vec::new());
        }
        if self.mapping.is_none() {
            // SAFETY: map the sealed, length-checked RAM once. Rust never creates references
            // to concurrently changing guest bytes. Guest command bytes come from the VMM.
            let base = unsafe {
                libc::mmap(
                    null_mut(),
                    ram.size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    ram.file.as_raw_fd(),
                    0,
                )
            };
            if base == libc::MAP_FAILED {
                return Err(NO_MEMORY);
            }
            self.mapping = Some(Mapping { base, size: ram.size });
        }
        let mapping = self.mapping.as_ref().unwrap();
        let mut out = Vec::with_capacity(backing.entries.len());
        for s in &backing.entries {
            if s.offset.checked_add(s.len).is_none_or(|end| end > mapping.size as u64) {
                return Err(INVALID);
            }
            out.push(iovec {
                iov_base: mapping.base.wrapping_byte_add(s.offset as usize),
                iov_len: s.len as usize,
            });
        }
        Ok(out)
    }
}

impl VirglBackend for DynamicVirglBackend {
    fn capsets(&self) -> &[Capset] {
        &self.caps
    }

    fn caps(&self, cap: Capset, version: u32) -> Gpu<Vec<u8>> {
        let size = cap.size as usize;
        let mut data = vec![0u64; size.div_ceil(8)];
        // SAFETY: get_cap_set supplied the maximum size for this version, with u64 alignment.
        unsafe {
            (self.api.fill_caps)(cap.id, version, data.as_mut_ptr().cast());
        }
        Ok(data.into_iter().flat_map(u64::to_ne_bytes).take(size).collect())
    }

    fn create_context(&mut self, ctx: u32, init: u32, name: &[u8]) -> Gpu<()> {
        let mut text = [0; 65];
        text[..name.len()].copy_from_slice(name);
        // SAFETY: name is length-checked by CTX_CREATE, with an extra trailing zero.
        status(unsafe {
            (self.api.context_create_with_flags)(ctx, init, name.len() as u32, text.as_ptr().cast())
        })
    }

    fn destroy_context(&mut self, ctx: u32) {
        // SAFETY: registered context handle.
        unsafe {
            (self.api.context_destroy)(ctx);
        }
    }

    fn context_resource(&mut self, ctx: u32, id: u32, attach: bool) {
        let call = if attach { self.api.ctx_attach_resource } else { self.api.ctx_detach_resource };
        // SAFETY: both handles are live and checked by the engine.
        unsafe {
            call(ctx as c_int, id as c_int);
        }
    }

    fn create_texture(&mut self, mut texture: Texture) -> Gpu<()> {
        // SAFETY: repr(C) virgl_renderer_resource_create_args, no initial iovecs.
        status(unsafe { (self.api.resource_create)(&raw mut texture, null_mut(), 0) })
    }

    fn attach(&mut self, id: u32, ram: &GuestRam, backing: &Backing) -> Gpu<()> {
        let mut iovs = self.vectors(ram, backing)?;
        // SAFETY: vectors and their mmap are retained until detach/unref/reset/cleanup.
        status(unsafe {
            (self.api.resource_attach_iov)(id as c_int, iovs.as_mut_ptr(), iovs.len() as c_int)
        })?;
        self.iovs.insert(id, iovs);
        Ok(())
    }

    fn detach(&mut self, id: u32) {
        // SAFETY: both output pointers are optional, we already own the iovecs.
        unsafe {
            (self.api.resource_detach_iov)(id as c_int, null_mut(), null_mut());
        }
        self.iovs.remove(&id);
    }

    fn create_blob(&mut self, blob: Blob, ram: &GuestRam, backing: &Backing) -> Gpu<()> {
        let iovs = self.vectors(ram, backing)?;
        let args = BlobArgs {
            handle: blob.id,
            ctx_id: blob.ctx,
            blob_mem: blob.mem,
            blob_flags: blob.flags,
            blob_id: blob.blob_id,
            size: blob.size,
            iovs: if iovs.is_empty() { std::ptr::null() } else { iovs.as_ptr() },
            count: iovs.len() as u32,
        };
        // SAFETY: repr(C) descriptor and stable backing as for attach.
        status(unsafe { (self.api.resource_create_blob)(&raw const args) })?;
        if !iovs.is_empty() {
            self.iovs.insert(blob.id, iovs);
        }
        Ok(())
    }

    fn export(&mut self, id: u32) -> Gpu<Export> {
        let (mut kind, mut raw, mut info) = (0, -1, 0);
        // SAFETY: writable output slots, the renderer transfers fd ownership on success.
        status(unsafe { (self.api.resource_export_blob)(id, &raw mut kind, &raw mut raw) })?;
        if raw < 0 {
            return Err(FAILED);
        }
        // SAFETY: newly exported, nonnegative descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if !matches!(kind, 1 | 3) {
            return Err(INVALID);
        } // DMA-BUF or shared memory, never opaque
        // SAFETY: valid output pointer and live resource.
        let rc = unsafe { (self.api.resource_get_map_info)(id, &raw mut info) };
        let map_info = match info & 15 {
            cache @ 1..=3 if rc == 0 => cache,
            _ if kind == 3 => VIRTIO_GPU_MAP_CACHE_CACHED,
            _ => VIRTIO_GPU_MAP_CACHE_WC,
        };
        Ok(Export { fd, map_info })
    }

    fn transfer(&mut self, mut t: Transfer) -> Gpu<()> {
        // SAFETY: six checked u32s form a virgl_box. Null iovec selects the retained backing.
        status(unsafe {
            if t.to_host {
                (self.api.transfer_write_iov)(
                    t.id,
                    t.ctx,
                    t.level as c_int,
                    t.stride,
                    t.layer_stride,
                    &raw mut t.region,
                    t.offset,
                    null_mut(),
                    0,
                )
            } else {
                (self.api.transfer_read_iov)(
                    t.id,
                    t.ctx,
                    t.level,
                    t.stride,
                    t.layer_stride,
                    &raw mut t.region,
                    t.offset,
                    null_mut(),
                    0,
                )
            }
        })
    }

    fn read_pixels(&mut self, view: Scanout, blob: bool, out: &mut [u8]) -> Gpu<()> {
        let Rect { x, y, w, h } = view.rect;
        if !blob {
            let mut region = [x, y, 0, w, h, 1];
            let mut iov = iovec { iov_base: out.as_mut_ptr().cast(), iov_len: out.len() };
            // SAFETY: one writable, tightly packed 32 bpp rectangle with verified dimensions.
            return status(unsafe {
                (self.api.transfer_read_iov)(view.id, 0, 0, w * 4, 0, &raw mut region, 0, &raw mut iov, 1)
            });
        }
        let (mut base, mut size) = (null_mut(), 0);
        // SAFETY: live resource, the mapping is owned by virgl until resource_unmap below.
        status(unsafe { (self.api.resource_map)(view.id, &raw mut base, &raw mut size) })?;
        let valid = !base.is_null()
            && base != libc::MAP_FAILED
            && size <= isize::MAX as u64
            && view.layout.at(x + w, y + h - 1) <= size;
        if valid {
            for (row, offset) in out.chunks_exact_mut(w as usize * 4).zip(view.rows()) {
                // SAFETY: each row lies in the reported mapping and the destination is private.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        base.cast::<u8>().add(offset as usize),
                        row.as_mut_ptr(),
                        row.len(),
                    );
                }
            }
        }
        // SAFETY: release exactly the mapping acquired above, including on validation failure.
        status(unsafe { (self.api.resource_unmap)(view.id) })?;
        if valid { Ok(()) } else { Err(INVALID) }
    }

    fn submit(&mut self, ctx: u32, data: &[u8]) -> Gpu<()> {
        let mut aligned = data.as_chunks::<4>().0.iter().map(|b| u32::from_ne_bytes(*b)).collect::<Vec<_>>();
        // SAFETY: a private, word-aligned, bounded command copy, valid for the duration of submit.
        status(unsafe {
            (self.api.submit_cmd)(aligned.as_mut_ptr().cast(), ctx as c_int, aligned.len() as c_int)
        })
    }

    fn complete(&mut self, header: Header, deadline: Instant) -> Result<(), FenceError> {
        // SAFETY: called by the owning event loop on an initialized renderer.
        unsafe {
            (self.api.poll)();
        }
        if header.flags & FENCE == 0 {
            return Ok(());
        }
        self.cookie.fences.submit_and_wait(header, deadline, |fence| {
            // SAFETY: the initialized renderer owns the callbacks for both fence APIs.
            let rc = unsafe {
                match fence {
                    Fence::Global(token) => (self.api.create_fence)(token as c_int, 0),
                    Fence::Context { ctx, ring, token } => {
                        (self.api.context_create_fence)(ctx, 0, ring, token)
                    }
                }
            };
            if rc == 0 { Ok(()) } else { Err(FenceError) }
        })
    }

    fn unref(&mut self, id: u32) {
        // SAFETY: release the renderer's references before freeing backing storage.
        unsafe {
            (self.api.resource_unref)(id);
        }
        self.iovs.remove(&id);
    }

    fn reset(&mut self) {
        // SAFETY: reset releases all resources and contexts before the iovecs are freed.
        unsafe {
            (self.api.reset)();
        }
        self.cookie.fences.reset();
        self.iovs.clear();
    }
}
