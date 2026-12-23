// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The VMM serializes commands. Only a successful nested VMM reply commits a BAR change.

use crate::backend::*;
use crate::edid;
use crate::proto::*;
use crate::scanout::Publisher;
use crate::server;
use guesthouse_gpu_worker_proto::MAX_GPU_WORKER_PAYLOAD;
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const MAX_2D_TOTAL: u64 = 512 << 20;
const MAX_TEXTURE_TOTAL: u64 = 8 << 30;
const MAX_BLOB: u64 = 8 << 30;
const MAX_CONTEXTS: usize = 256;
// Include command execution in the budget and leave time for the five-second VMM round trip.
const FENCE_TIMEOUT: Duration = Duration::from_secs(3);

enum Storage {
    Pixels(Layout, Vec<u8>),
    Texture { texture: Texture, bytes: u64 },
    // Guest-only blobs need the full guest iovec at renderer creation.
    DeferredBlob(Blob),
    Blob { args: Blob, mapped: Option<u64> },
}

struct Context {
    resources: HashSet<u32>,
    num_rings: u32,
}

struct Resource {
    storage: Storage,
    backing: Backing,
}

impl Resource {
    fn layout(&self) -> Gpu<Layout> {
        match self.storage {
            Storage::Pixels(layout, _) => Ok(layout),
            Storage::Texture { texture: t, .. } if t.target == 2 || t.target == 5 => {
                Layout::packed(t.width, t.height, t.format)
            }
            _ => Err(INVALID),
        }
    }

    fn pixels(&self, backend: &mut dyn VirglBackend, ram: &GuestRam, view: Scanout) -> Gpu<Vec<u8>> {
        let row_len = view.rect.w as usize * 4;
        let mut out = buffer(row_len * view.rect.h as usize)?;
        match &self.storage {
            Storage::Pixels(_, src) if backend.capsets().is_empty() => {
                for (row, offset) in out.chunks_exact_mut(row_len).zip(view.rows()) {
                    row.copy_from_slice(&src[offset as usize..offset as usize + row_len]);
                }
            }
            Storage::DeferredBlob(_) => return Err(INVALID),
            Storage::Blob { args, .. } if args.mem == BLOB_GUEST => {
                for (row, offset) in out.chunks_exact_mut(row_len).zip(view.rows()) {
                    self.backing.read(&ram.file, offset, row)?;
                }
            }
            _ => backend.read_pixels(view, matches!(self.storage, Storage::Blob { .. }), &mut out)?,
        }
        Ok(out)
    }
}

pub(crate) enum DispatchResult {
    Reply(Vec<u8>),
    DeviceFault,
}

pub(crate) struct Engine {
    // Drop the renderer first so its retained backing pointers cannot outlive RAM.
    backend: Box<dyn VirglBackend>,
    ram: GuestRam,
    ready: VirglReady,
    negotiated_features: u64,
    reset_required: bool,
    hostmem: u64,
    page: u64,
    resources: HashMap<u32, Resource>,
    contexts: HashMap<u32, Context>,
    views: [Option<Scanout>; VIRTIO_GPU_MAX_SCANOUTS as usize],
    publisher: Option<Publisher>,
    pixel_bytes: u64,
    texture_bytes: u64,
    blob_bytes: u64,
    cursor: u32,
}

impl Engine {
    pub fn new(
        hello: &VirglHello,
        ram: GuestRam,
        backend: Box<dyn VirglBackend>,
        publisher: Option<Publisher>,
    ) -> Self {
        // UUIDs require cross-device export. Software mode has no blob
        // cursor or 2D transfer path, so expose only its ordinary 2D resources.
        let mut features = VIRTIO_GPU_F_EDID;
        if !backend.capsets().is_empty() {
            features |= VIRTIO_GPU_F_VIRGL | VIRTIO_GPU_F_CONTEXT_INIT | VIRTIO_GPU_F_RESOURCE_BLOB;
        }
        let ready = VirglReady {
            features,
            num_scanouts: 1,
            num_capsets: backend.capsets().len() as u32,
            width: hello.width,
            height: hello.height,
        };
        Self {
            backend,
            ram,
            ready,
            negotiated_features: ready.features,
            reset_required: false,
            hostmem: hello.hostmem_size,
            page: server::page_size(),
            resources: HashMap::new(),
            contexts: HashMap::new(),
            views: [None; VIRTIO_GPU_MAX_SCANOUTS as usize],
            publisher,
            pixel_bytes: 0,
            texture_bytes: 0,
            blob_bytes: 0,
            cursor: 0,
        }
    }

    pub fn ready(&self) -> VirglReady {
        self.ready
    }

    pub fn set_features(&mut self, features: u64) {
        self.negotiated_features = features;
    }

    pub fn wait(&mut self, stream: &UnixStream) -> io::Result<()> {
        // While faulted, wait only for the VMM. A viewer must not trigger renderer work.
        if self.reset_required {
            return Ok(());
        }
        while let Some(publisher) = &mut self.publisher {
            let readable = publisher.wait(stream)?;
            // A late viewer has no guest command to reply to. Retry on the next flush.
            let _ = self.present();
            if readable {
                break;
            }
        }
        Ok(())
    }

    fn present(&mut self) -> Gpu<()> {
        let Some(publisher) = &mut self.publisher else { return Ok(()) };
        let Some(view) = publisher.pending() else { return Ok(()) };
        let res = self.resources.get(&view.id).ok_or(BAD_RESOURCE)?;
        let pixels = res.pixels(&mut *self.backend, &self.ram, view)?;
        publisher.send_frame(view, pixels);
        Ok(())
    }

    pub fn reset(&mut self) {
        // RESET is a one-way invalidation of the whole BAR, followed by RESET_DONE.
        // The VMM restores the aperture after RESET_DONE.
        self.backend.reset();
        self.negotiated_features = self.ready.features;
        self.reset_required = false;
        self.resources.clear();
        self.contexts.clear();
        self.views.fill(None);
        self.pixel_bytes = 0;
        self.texture_bytes = 0;
        self.blob_bytes = 0;
        self.cursor = 0;
        if let Some(p) = &mut self.publisher {
            p.reset();
        }
    }

    pub fn dispatch(
        &mut self,
        stream: &UnixStream,
        queue: u16,
        cap: usize,
        request: &[u8],
    ) -> io::Result<DispatchResult> {
        if self.reset_required {
            return Ok(DispatchResult::DeviceFault);
        }
        // Linux cursorq descriptors have no writable tail.
        if cap < HEADER && queue != 1 {
            return Ok(DispatchResult::Reply(vec![]));
        }
        let error = |hdr: Header, status| {
            let data = if cap >= HEADER { hdr.reply(status, &[]) } else { vec![] };
            Ok(DispatchResult::Reply(data))
        };
        let Ok((hdr, body)) = Header::decode(request) else {
            return error(Header::default(), VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        };
        // Completed errors echo the decoded fence even when rejecting the
        // timeline itself. No renderer work was submitted for these errors.
        let missing = hdr.required_features() & !self.negotiated_features;
        if missing & VIRTIO_GPU_F_CONTEXT_INIT != 0 {
            return error(hdr, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        if hdr.flags & RING != 0 {
            let Some(ctx) = self.contexts.get(&hdr.context) else {
                return error(hdr, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
            };
            if u32::from(hdr.ring) >= ctx.num_rings {
                return error(hdr, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            }
        }
        let cursor = matches!(hdr.command, VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR);
        if queue != u16::from(cursor)
            || cap > MAX_GPU_WORKER_PAYLOAD
            || hdr.flags & !(FENCE | RING) != 0
            || missing != 0
        {
            return error(hdr, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let deadline = Instant::now() + FENCE_TIMEOUT;
        let result = if cursor {
            self.cursor(hdr, body).map(|()| hdr.reply(VIRTIO_GPU_RESP_OK_NODATA, &[]))
        } else {
            self.control(stream, hdr, body, cap)
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(Error::Guest(status)) => return error(hdr, status),
            Err(Error::Transport(err)) => return Err(err),
        };
        // This includes data-bearing replies (e.g. MAP_BLOB) as well as OK_NODATA.
        if (hdr.flags & FENCE != 0 || hdr.command == VIRTIO_GPU_CMD_SUBMIT_3D)
            && self.backend.complete(hdr, deadline).is_err()
        {
            self.reset_required = true;
            return Ok(DispatchResult::DeviceFault);
        }
        // A context fence needs a live renderer timeline through retirement.
        if hdr.command == VIRTIO_GPU_CMD_CTX_DESTROY {
            self.backend.destroy_context(hdr.context);
        }
        if reply.len() > cap {
            return error(hdr, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        Ok(DispatchResult::Reply(reply))
    }

    fn control(&mut self, stream: &UnixStream, hdr: Header, body: &[u8], cap: usize) -> Gpu<Vec<u8>> {
        let ctx = hdr.context;
        match hdr.command {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                words::<0>(body)?;
                let mut reply = hdr.reply(
                    VIRTIO_GPU_RESP_OK_DISPLAY_INFO,
                    &[0, 0, self.ready.width, self.ready.height, 1, 0],
                );
                reply.resize(HEADER + VIRTIO_GPU_MAX_SCANOUTS as usize * 24, 0);
                return Ok(reply);
            }
            VIRTIO_GPU_CMD_GET_EDID => {
                let [scanout, _] = words(body)?;
                if scanout >= self.ready.num_scanouts {
                    return Err(BAD_SCANOUT);
                }
                let mut reply = hdr.reply(VIRTIO_GPU_RESP_OK_EDID, &[128, 0]);
                reply.extend_from_slice(&edid::block(self.ready.width, self.ready.height));
                if cap >= reply.len() {
                    reply.resize(cap.min(HEADER + 8 + 1024), 0);
                }
                return Ok(reply);
            }
            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                let [index, _] = words(body)?;
                let fields = self
                    .backend
                    .capsets()
                    .get(index as usize)
                    .map_or([0; 4], |c| [c.id, c.version, c.size, 0]);
                return Ok(hdr.reply(VIRTIO_GPU_RESP_OK_CAPSET_INFO, &fields));
            }
            VIRTIO_GPU_CMD_GET_CAPSET => {
                let [id, version] = words(body)?;
                let set = self
                    .backend
                    .capsets()
                    .iter()
                    .find(|c| c.id == id && version <= c.version)
                    .ok_or(INVALID)?;
                if HEADER + set.size as usize > cap {
                    return Err(INVALID);
                }
                let mut reply = hdr.reply(VIRTIO_GPU_RESP_OK_CAPSET, &[]);
                reply.extend(self.backend.caps(*set, version)?);
                return Ok(reply);
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                let [id, format, width, height] = words(body)?;
                self.new_id(id)?;
                let layout = Layout::packed(width, height, format)?;
                let bytes = u64::from(layout.stride) * u64::from(height);
                if self.pixel_bytes + bytes > MAX_2D_TOTAL {
                    return Err(NO_MEMORY);
                }
                let pixels = if self.backend.capsets().is_empty() {
                    buffer(bytes as usize)?
                } else {
                    self.backend.create_texture(Texture {
                        id,
                        target: 2,
                        format,
                        bind: 1 << 1, // VIRGL_RES_BIND_RENDER_TARGET
                        width,
                        height,
                        depth: 1,
                        array_size: 1,
                        last_level: 0,
                        samples: 0,
                        flags: 1,
                    })?;
                    Vec::new()
                };
                self.insert(id, Storage::Pixels(layout, pixels), Backing::default());
                self.pixel_bytes += bytes;
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                let [id, _] = words(body)?;
                self.unref(stream, id)?;
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                let (args, bytes) = body.split_first_chunk::<8>().ok_or(INVALID)?;
                let [id, count] = words(args)?;
                let res = self.resources.get_mut(&id).ok_or(BAD_RESOURCE)?;
                if res.backing.size != 0 || count == 0 {
                    return Err(INVALID);
                }
                let backing = self.ram.entries(count, bytes)?;
                if let Storage::DeferredBlob(args) | Storage::Blob { args, .. } = res.storage
                    && args.mem & BLOB_GUEST != 0
                    && backing.size < args.size
                {
                    return Err(INVALID);
                }
                if let Storage::DeferredBlob(args) = res.storage {
                    self.backend.create_blob(args, &self.ram, &backing)?;
                    res.storage = Storage::Blob { args, mapped: None };
                } else {
                    self.backend.attach(id, &self.ram, &backing)?;
                }
                res.backing = backing;
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                let [id, _] = words(body)?;
                let res = self.resources.get_mut(&id).ok_or(BAD_RESOURCE)?;
                if res.backing.size == 0 {
                    return Err(INVALID);
                }
                self.backend.detach(id);
                res.backing = Backing::default();
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                let [x, y, w, h, lo, hi, id, _] = words(body)?;
                self.transfer_2d(id, Rect { x, y, w, h }, pair(lo, hi))?;
            }
            VIRTIO_GPU_CMD_SET_SCANOUT | VIRTIO_GPU_CMD_SET_SCANOUT_BLOB => {
                self.bind_scanout(hdr.command, body)?;
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                let [x, y, w, h, id, _] = words(body)?;
                self.flush(id, Rect { x, y, w, h })?;
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB => self.create_blob(ctx, body)?,
            VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB => {
                let [id, _, lo, hi] = words(body)?;
                if cap < HEADER + 8 {
                    return Err(INVALID);
                }
                let info = self.map(stream, id, pair(lo, hi))?;
                return Ok(hdr.reply(VIRTIO_GPU_RESP_OK_MAP_INFO, &[info, 0]));
            }
            VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB => {
                let [id, _] = words(body)?;
                self.unmap(stream, id)?;
            }
            VIRTIO_GPU_CMD_CTX_CREATE => {
                let (args, name) = body.split_first_chunk::<8>().ok_or(INVALID)?;
                let [len, init] = words(args)?;
                if name.len() != 64
                    || len > 64
                    || init != 0 && self.negotiated_features & VIRTIO_GPU_F_CONTEXT_INIT == 0
                {
                    return Err(INVALID);
                }
                if ctx == 0 || self.contexts.contains_key(&ctx) {
                    return Err(BAD_CONTEXT);
                }
                if self.contexts.len() >= MAX_CONTEXTS {
                    return Err(NO_MEMORY);
                }
                let capset = match init & CONTEXT_INIT_CAPSET_ID_MASK {
                    0 => VIRTIO_GPU_CAPSET_VIRGL2,
                    id => id,
                };
                // Standard CTX_CREATE carries only a capset. Allow an optional
                // smaller ring count in bits 8..15, keeping the full range by default.
                let num_rings = match init >> 8 {
                    0 => MAX_RINGS,
                    n @ 1..=MAX_RINGS => n,
                    _ => return Err(INVALID),
                };
                if !self.backend.capsets().iter().any(|c| c.id == capset) {
                    return Err(INVALID);
                }
                self.backend.create_context(ctx, capset, &name[..len as usize])?;
                self.contexts.insert(ctx, Context { resources: HashSet::new(), num_rings });
            }
            VIRTIO_GPU_CMD_CTX_DESTROY => {
                words::<0>(body)?;
                self.contexts.remove(&ctx).ok_or(BAD_CONTEXT)?;
            }
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE | VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE => {
                let [id, _] = words(body)?;
                if matches!(self.resource(id)?.storage, Storage::DeferredBlob(_)) {
                    return Err(INVALID);
                }
                let resources = &mut self.contexts.get_mut(&ctx).ok_or(BAD_CONTEXT)?.resources;
                let attach = hdr.command == VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE;
                if attach {
                    resources.insert(id);
                } else if !resources.remove(&id) {
                    return Err(BAD_RESOURCE);
                }
                self.backend.context_resource(ctx, id, attach);
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D => self.create_3d(body)?,
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D | VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D => {
                self.transfer_3d(hdr, body)?;
            }
            VIRTIO_GPU_CMD_SUBMIT_3D => {
                let (args, data) = body.split_first_chunk::<8>().ok_or(INVALID)?;
                let [size, _] = words(args)?;
                if !self.contexts.contains_key(&ctx) {
                    return Err(BAD_CONTEXT);
                }
                if size as usize != data.len() || !size.is_multiple_of(4) {
                    return Err(INVALID);
                }
                if size > 0 {
                    self.backend.submit(ctx, data)?;
                }
            }
            _ => return Err(FAILED),
        }
        Ok(hdr.reply(VIRTIO_GPU_RESP_OK_NODATA, &[]))
    }

    fn new_id(&self, id: u32) -> Gpu<()> {
        if id == 0 || self.resources.contains_key(&id) {
            return Err(BAD_RESOURCE);
        }
        if self.resources.len() >= MAX_RESOURCES {
            return Err(NO_MEMORY);
        }
        Ok(())
    }

    fn resource(&self, id: u32) -> Gpu<&Resource> {
        self.resources.get(&id).ok_or(BAD_RESOURCE)
    }

    fn insert(&mut self, id: u32, storage: Storage, backing: Backing) {
        self.resources.insert(id, Resource { storage, backing });
    }

    fn unref(&mut self, stream: &UnixStream, id: u32) -> Gpu<()> {
        if matches!(self.resource(id)?.storage, Storage::Blob { mapped: Some(_), .. }) {
            self.unmap(stream, id)?;
        }
        let res = self.resources.remove(&id).ok_or(BAD_RESOURCE)?;
        match res.storage {
            Storage::Pixels(layout, _) => {
                self.pixel_bytes -= u64::from(layout.stride) * u64::from(layout.height);
            }
            Storage::Blob { args, .. } | Storage::DeferredBlob(args) => {
                self.blob_bytes -= Self::blob_charge(args);
            }
            Storage::Texture { bytes, .. } => self.texture_bytes -= bytes,
        }
        for (&ctx, context) in &mut self.contexts {
            if context.resources.remove(&id) {
                self.backend.context_resource(ctx, id, false);
            }
        }
        for view in &mut self.views {
            if view.is_some_and(|s| s.id == id) {
                *view = None;
            }
        }
        if let Some(p) = &mut self.publisher {
            p.forget(id);
        }
        if self.cursor == id {
            self.cursor = 0;
            if let Some(p) = &mut self.publisher {
                p.hide_cursor();
            }
        }
        if !matches!(res.storage, Storage::DeferredBlob(_)) {
            self.backend.unref(id);
        }
        Ok(())
    }

    fn transfer_2d(&mut self, id: u32, rect: Rect, offset: u64) -> Gpu<()> {
        let res = self.resources.get_mut(&id).ok_or(BAD_RESOURCE)?;
        let Storage::Pixels(layout, dst) = &mut res.storage else { return Err(INVALID) };
        rect.check(layout.width, layout.height)?;
        let len = rect.w as usize * 4;
        // The guest offset already points at the first pixel of the rectangle.
        let bytes = u64::from(rect.h - 1) * u64::from(layout.stride) + len as u64;
        if offset.checked_add(bytes).is_none_or(|end| end > res.backing.size) {
            return Err(INVALID);
        }
        if dst.is_empty() {
            return self.backend.transfer(Transfer {
                id,
                ctx: 0,
                region: [rect.x, rect.y, 0, rect.w, rect.h, 1],
                offset,
                level: 0,
                stride: layout.stride,
                layer_stride: 0,
                to_host: true,
            });
        }
        for row in 0..rect.h {
            let start = layout.at(rect.x, rect.y + row) as usize;
            let source = offset + u64::from(row) * u64::from(layout.stride);
            res.backing.read(&self.ram.file, source, &mut dst[start..start + len])?;
        }
        Ok(())
    }

    fn bind_scanout(&mut self, command: u32, body: &[u8]) -> Gpu<()> {
        let (header, extra) = body.split_first_chunk::<24>().ok_or(INVALID)?;
        let [x, y, w, h, scan, id] = words(header)?;
        let rect = Rect { x, y, w, h };
        let blob = command == VIRTIO_GPU_CMD_SET_SCANOUT_BLOB;
        if scan >= self.ready.num_scanouts {
            return Err(BAD_SCANOUT);
        }
        if extra.len() != if blob { 48 } else { 0 } {
            return Err(INVALID);
        }
        let view = if id == 0 {
            None
        } else {
            let resource = self.resource(id)?;
            let layout = if blob {
                let [width, height, format, _, stride, _, _, _, offset, _, _, _] = words(extra)?;
                let Storage::Blob { args, .. } = resource.storage else { return Err(INVALID) };
                if args.mem == BLOB_GUEST && resource.backing.size == 0 {
                    return Err(INVALID);
                }
                let layout = Layout { width, height, format, stride, offset };
                layout.check(args.size)?;
                layout
            } else {
                resource.layout()?
            };
            rect.check(layout.width, layout.height)?;
            Some(Scanout { id, rect, layout })
        };
        let slot = &mut self.views[scan as usize];
        if let (Some(old), Some(p)) = (*slot, &mut self.publisher) {
            p.forget(old.id);
        }
        *slot = view;
        Ok(())
    }

    fn flush(&mut self, id: u32, damage: Rect) -> Gpu<()> {
        let resource = self.resource(id)?;
        match resource.storage {
            Storage::Texture { texture: t, .. } => damage.check(t.width, t.height)?,
            Storage::Pixels(layout, _) => damage.check(layout.width, layout.height)?,
            Storage::DeferredBlob(_) => return Err(INVALID),
            Storage::Blob { args, .. } if args.mem == BLOB_GUEST && resource.backing.size == 0 => {
                return Err(INVALID);
            }
            Storage::Blob { .. } => damage.check(MAX_DIMENSION, MAX_DIMENSION)?,
        }
        let views = self.views.iter().flatten().filter(|v| v.id == id);
        for view in views {
            damage.check(view.layout.width, view.layout.height)?;
            if damage.intersects(view.rect) {
                if let Some(p) = &mut self.publisher {
                    p.flush(*view);
                }
                self.present()?;
                break;
            }
        }
        Ok(())
    }

    fn blob_charge(args: Blob) -> u64 {
        if args.mem & BLOB_HOST != 0 { args.size } else { 0 }
    }

    fn create_blob(&mut self, ctx: u32, body: &[u8]) -> Gpu<()> {
        let (args, bytes) = body.split_first_chunk::<32>().ok_or(INVALID)?;
        let [id, mem, flags, count, lo, hi, size_lo, size_hi] = words(args)?;
        self.new_id(id)?;
        let size = pair(size_lo, size_hi);
        if !(1..=3).contains(&mem)
            || flags & !(MAPPABLE | SHAREABLE | CROSS_DEVICE) != 0
            || flags & CROSS_DEVICE != 0 && flags & SHAREABLE == 0
            || size == 0
            || !size.is_multiple_of(self.page)
            || mem == BLOB_HOST && count != 0
            || mem & BLOB_HOST != 0 && self.negotiated_features & VIRTIO_GPU_F_VIRGL == 0
        {
            return Err(INVALID);
        }
        if (ctx != 0 || mem & BLOB_HOST != 0) && !self.contexts.contains_key(&ctx) {
            return Err(BAD_CONTEXT);
        }
        let backing = self.ram.entries(count, bytes)?;
        if count != 0 && mem & BLOB_GUEST != 0 && backing.size < size {
            return Err(INVALID);
        }
        let args = Blob { id, ctx, mem, flags, blob_id: pair(lo, hi), size };
        let charge = Self::blob_charge(args);
        if size > MAX_BLOB || self.blob_bytes.checked_add(charge).is_none_or(|total| total > self.hostmem) {
            return Err(NO_MEMORY);
        }
        let storage = if mem == BLOB_GUEST && count == 0 {
            Storage::DeferredBlob(args)
        } else {
            // HOST3D_GUEST may defer just its shadow. Allocate the host
            // object now, then attach the guest iovecs to that same object.
            let host = if count == 0 { Blob { mem: BLOB_HOST, ..args } } else { args };
            self.backend.create_blob(host, &self.ram, &backing)?;
            Storage::Blob { args, mapped: None }
        };
        self.insert(id, storage, backing);
        self.blob_bytes += charge;
        Ok(())
    }

    fn map(&mut self, stream: &UnixStream, id: u32, offset: u64) -> Gpu<u32> {
        let Storage::Blob { args, mapped: None } = self.resource(id)?.storage else { return Err(INVALID) };
        let end = offset.checked_add(args.size).ok_or(INVALID)?;
        if args.flags & MAPPABLE == 0
            || args.mem & BLOB_HOST == 0
            || !offset.is_multiple_of(self.page)
            || end > self.hostmem
        {
            return Err(INVALID);
        }
        for res in self.resources.values() {
            if let Storage::Blob { args: other, mapped: Some(start) } = res.storage
                && offset < start + other.size
                && start < end
            {
                return Err(INVALID);
            }
        }
        let export = self.backend.export(id)?;
        let req =
            VirglBlobMapReq { offset, len: args.size, prot: (libc::PROT_READ | libc::PROT_WRITE) as u32 };
        server::bar_request(stream, VIRGL_OP_BLOB_MAP, &req.encode(), Some(export.fd.as_fd()))?;
        self.resources.get_mut(&id).ok_or(BAD_RESOURCE)?.storage =
            Storage::Blob { args, mapped: Some(offset) };
        Ok(export.map_info)
    }

    fn unmap(&mut self, stream: &UnixStream, id: u32) -> Gpu<()> {
        let resource = self.resources.get_mut(&id).ok_or(BAD_RESOURCE)?;
        let Storage::Blob { args, mapped: Some(offset) } = resource.storage else { return Err(INVALID) };
        let req = VirglBlobUnmapReq { offset, len: args.size };
        server::bar_request(stream, VIRGL_OP_BLOB_UNMAP, &req.encode(), None)?;
        resource.storage = Storage::Blob { args, mapped: None };
        Ok(())
    }

    fn texture_charge(t: Texture) -> Gpu<u64> {
        // PIPE_BUFFER widths are already bytes. Packed scanout formats
        // have four bytes per texel. Estimate other formats as RGBA32F.
        let bpp = if t.target == 0 {
            1
        } else if channels(t.format).is_ok() {
            4
        } else {
            16
        };
        let per_texel = bpp * u64::from(t.samples.max(1)) * u64::from(t.array_size);
        let mut total = 0u64;
        for level in 0..=t.last_level {
            // Only spatial dimensions shrink. Their validated product
            // fits in 42 bits, including the 1D buffer case.
            let mip = |n: u32| u64::from((n >> level).max(1));
            let texels = mip(t.width) * mip(t.height) * mip(t.depth);
            let bytes = texels.checked_mul(per_texel).ok_or(NO_MEMORY)?;
            total = total.checked_add(bytes).ok_or(NO_MEMORY)?;
        }
        Ok(total)
    }

    fn create_3d(&mut self, body: &[u8]) -> Gpu<()> {
        let [id, target, format, bind, width, height, depth, array_size, last_level, samples, flags, _] =
            words(body)?;
        self.new_id(id)?;
        // PIPE_BUFFER widths are byte counts. Texture dimensions and mip levels
        // are bounded separately. The renderer validates format-specific binds.
        let max_width = if target == 0 { MAX_PIXELS_BYTES as u32 } else { MAX_DIMENSION };
        if target > 8
            || !(1..=max_width).contains(&width)
            || format == 0
            || [height, depth, array_size].iter().any(|v| !(1..=MAX_DIMENSION).contains(v))
            || flags & !1 != 0
            || last_level > width.max(height).max(depth).ilog2()
            || !matches!(samples, 0 | 1 | 2 | 4 | 8 | 16 | 32)
            || target == 0 && (height != 1 || depth != 1 || array_size != 1 || last_level != 0)
        {
            return Err(INVALID);
        }
        let t = Texture {
            id,
            target,
            format,
            bind,
            width,
            height,
            depth,
            array_size,
            last_level,
            samples,
            flags,
        };
        let bytes = Self::texture_charge(t)?;
        if bytes > MAX_TEXTURE_TOTAL - self.texture_bytes {
            return Err(NO_MEMORY);
        }
        self.backend.create_texture(t)?;
        self.insert(id, Storage::Texture { texture: t, bytes }, Backing::default());
        self.texture_bytes += bytes;
        Ok(())
    }

    fn transfer_3d(&mut self, hdr: Header, body: &[u8]) -> Gpu<()> {
        let [x, y, z, w, h, d, lo, hi, id, level, stride, layer_stride] = words(body)?;
        let ctx = hdr.context;
        if ctx != 0 && !self.contexts.get(&ctx).ok_or(BAD_CONTEXT)?.resources.contains(&id) {
            return Err(BAD_RESOURCE);
        }
        let res = self.resource(id)?;
        let offset = pair(lo, hi);
        if level > 31 || w == 0 || h == 0 || d == 0 || offset >= res.backing.size {
            return Err(INVALID);
        }
        let (width, height, depth, pixel_size) = match res.storage {
            Storage::Texture { texture: t, .. } if level <= t.last_level => {
                let depth = (t.depth >> level).max(t.array_size);
                let bpp = if t.target == 0 {
                    1
                } else if channels(t.format).is_ok() {
                    4
                } else {
                    0
                };
                ((t.width >> level).max(1), (t.height >> level).max(1), depth, bpp)
            }
            Storage::Pixels(layout, _) if level == 0 => (layout.width, layout.height, 1, 4),
            Storage::Blob { .. } => (MAX_PIXELS_BYTES as u32, MAX_DIMENSION, MAX_DIMENSION, 0),
            _ => return Err(INVALID),
        };
        Rect { x, y, w, h }.check(width, height)?;
        if z.checked_add(d).is_none_or(|end| end > depth) {
            return Err(INVALID);
        }
        // Compressed and other pipe formats have block-specific pitch rules
        // checked by virglrenderer. For known formats check every byte here too.
        if pixel_size != 0 {
            let row = u64::from(w) * pixel_size;
            let pitch = if stride == 0 { row } else { u64::from(stride) };
            let plane = pitch * u64::from(h - 1) + row;
            let layer = if layer_stride == 0 { pitch * u64::from(h) } else { u64::from(layer_stride) };
            let required =
                layer.checked_mul(u64::from(d - 1)).and_then(|v| v.checked_add(plane)).ok_or(INVALID)?;
            if pitch < row || (d > 1 && layer < plane) || required > res.backing.size - offset {
                return Err(INVALID);
            }
        }
        self.backend.transfer(Transfer {
            id,
            ctx,
            region: [x, y, z, w, h, d],
            offset,
            level,
            stride,
            layer_stride,
            to_host: hdr.command == VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D,
        })
    }

    fn cursor(&mut self, hdr: Header, body: &[u8]) -> Gpu<()> {
        let [scan, x, y, _, id, hot_x, hot_y, _] = words(body)?;
        if scan >= self.ready.num_scanouts {
            return Err(BAD_SCANOUT);
        }
        if hdr.command == VIRTIO_GPU_CMD_UPDATE_CURSOR {
            if id == 0 {
                if let Some(p) = &mut self.publisher {
                    p.hide_cursor();
                }
                self.cursor = 0;
                return Ok(());
            } else {
                let res = self.resources.get(&id).ok_or(BAD_RESOURCE)?;
                let layout = res.layout()?;
                let (w, h) = (layout.width, layout.height);
                if w > 256 || h > 256 || hot_x >= w || hot_y >= h {
                    return Err(INVALID);
                }
                if let Some(p) = &mut self.publisher {
                    let view = Scanout { id, layout, rect: Rect { x: 0, y: 0, w, h } };
                    let pixels = res.pixels(&mut *self.backend, &self.ram, view)?;
                    p.cursor_shape(view, pixels, hot_x, hot_y)?;
                }
            }
            self.cursor = id;
        }
        if let Some(p) = &mut self.publisher {
            p.move_cursor(x, y, hdr.command == VIRTIO_GPU_CMD_UPDATE_CURSOR);
        }
        Ok(())
    }
}
