// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What reaches the renderer, with a stand-in for it.

use super::*;

/// Check the actual command-to-renderer boundary without requiring an EGL display.
/// The test renderer supports VIRGL contexts and uses memfds for exported host blobs.
#[derive(Default)]
pub(super) struct TestRenderer {
    pub(super) context_live: bool,
    pub(super) attached: bool,
    pub(super) textures: Option<mpsc::Sender<Texture>>,
    pub(super) transfers: Vec<bool>,
    pub(super) submitted: bool,
    pub(super) blobs: SoftwareVirglBackend,
    pub(super) delayed: Option<DelayedFences>,
}

impl VirglBackend for TestRenderer {
    fn capsets(&self) -> &[Capset] {
        &[
            Capset { id: VIRTIO_GPU_CAPSET_DRM, version: 0, size: 4 },
            Capset { id: VIRTIO_GPU_CAPSET_VIRGL2, version: 2, size: 8 },
        ]
    }

    fn caps(&self, cap: Capset, version: u32) -> Gpu<Vec<u8>> {
        assert_eq!((cap.id, version), (VIRTIO_GPU_CAPSET_DRM, 0));
        Ok(vec![10, 20, 30, 40])
    }

    fn create_context(&mut self, ctx: u32, init: u32, name: &[u8]) -> Gpu<()> {
        assert_eq!((ctx, init, name), (5, VIRTIO_GPU_CAPSET_VIRGL2, b"demo".as_slice()));
        assert!(!self.context_live);
        self.context_live = true;
        Ok(())
    }

    fn create_texture(&mut self, t: Texture) -> Gpu<()> {
        if let Some(sent) = &self.textures {
            sent.send(t).unwrap();
        } else {
            assert_eq!((t.id, t.width, t.height, t.bind), (6, 32, 32, 2));
        }
        Ok(())
    }

    fn context_resource(&mut self, ctx: u32, id: u32, attach: bool) {
        assert_eq!((ctx, id), (5, 6));
        assert_ne!(self.attached, attach);
        self.attached = attach;
    }

    fn transfer(&mut self, t: Transfer) -> Gpu<()> {
        if t.id == 8 {
            assert_eq!(t.ctx, 0);
            return Ok(());
        }
        assert!(self.attached);
        assert_eq!((t.ctx, t.id, t.region, t.offset), (5, 6, [1, 2, 0, 3, 4, 1], 40));
        self.transfers.push(t.to_host);
        Ok(())
    }

    fn submit(&mut self, ctx: u32, data: &[u8]) -> Gpu<()> {
        assert_eq!(ctx, 5);
        assert_eq!(data, [1, 2, 3, 4]);
        self.submitted = true;
        Ok(())
    }

    fn destroy_context(&mut self, ctx: u32) {
        assert_eq!(ctx, 5);
        assert!(self.context_live && self.submitted && !self.attached);
        self.context_live = false;
        if self.delayed.is_none() {
            assert_eq!(self.transfers, [true, false]);
        }
    }

    fn complete(&mut self, header: Header, deadline: Instant) -> Result<(), FenceError> {
        if header.flags & RING != 0 {
            assert!(self.context_live);
        }
        if let Some(delayed) = &self.delayed {
            assert_ne!(header.flags & FENCE, 0);
            let deadline = deadline.min(Instant::now() + delayed.timeout);
            return delayed.fences.submit_and_wait(header, deadline, |fence| {
                delayed.submitted.send(fence).unwrap();
                Ok(())
            });
        }
        Ok(())
    }

    fn create_blob(&mut self, blob: Blob, ram: &GuestRam, backing: &Backing) -> Gpu<()> {
        if blob.mem & BLOB_GUEST != 0 {
            assert!(backing.size >= blob.size);
        }
        if blob.mem & BLOB_HOST != 0 {
            assert_eq!(blob.ctx, 5);
        }
        self.blobs.create_blob(blob, ram, backing)
    }

    fn export(&mut self, id: u32) -> Gpu<Export> {
        self.blobs.export(id)
    }

    fn read_pixels(&mut self, view: Scanout, blob: bool, out: &mut [u8]) -> Gpu<()> {
        assert!(blob);
        self.blobs.read_pixels(view, blob, out)
    }

    fn unref(&mut self, id: u32) {
        self.blobs.unref(id);
    }

    fn reset(&mut self) {
        if let Some(delayed) = &mut self.delayed {
            delayed.fences.reset();
            delayed.timeout = WAIT;
        }
        *self = Self { delayed: self.delayed.take(), textures: self.textures.take(), ..Self::default() };
    }
}

#[test]
fn texture_quota_counts_depth_arrays_samples_and_mipmaps_before_renderer_allocation() {
    let (sent, received) = mpsc::channel();
    let renderer = TestRenderer { textures: Some(sent), ..TestRenderer::default() };
    let s = Session::with_backend(Box::new(renderer), None);
    let create = VIRTIO_GPU_CMD_RESOURCE_CREATE_3D;
    let oom = VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY;
    let mut volume = [11, 3, 1, 2, 8192, 8192, 16, 1, 0, 0, 1, 0];
    let mut layers = [12, 7, 1, 2, 8192, 8192, 1, 4, 0, 4, 1, 0];
    let buffer = |id| [id, 0, 1, 0, 256 << 20, 1, 1, 1, 0, 0, 0, 0];
    // Both resources occupy 4 GiB. One extra mip of the volume costs 512 MiB.
    s.ok(create, &volume);
    s.ok(create, &layers);
    s.request(create, &buffer(13), oom);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[11, 0]);
    volume[8] = 1;
    s.request(create, &volume, oom);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[12, 0]);
    s.ok(create, &volume);
    layers[7] = 3;
    s.ok(create, &layers);
    // Buffer widths are bytes, so two buffers fit in the remaining 512 MiB.
    s.ok(create, &buffer(13));
    s.ok(create, &buffer(14));
    s.request(create, &buffer(15), oom);
    s.reset();
    // The full product exceeds u64. Rejection must leave the budget intact.
    s.request(create, &[16, 3, 10, 2, 16384, 16384, 16384, 16384, 0, 32, 1, 0], oom);
    s.ok(create, &volume);
    s.ok(create, &layers);
    s.shutdown();
    let created: Vec<_> = received.into_iter().map(|t| t.id).collect();
    assert_eq!(created, [11, 12, 11, 12, 13, 14, 11, 12]);
}

#[test]
fn capsets_context_lifecycle_and_3d_dispatch() {
    let s = Session::with_backend(Box::<TestRenderer>::default(), None);
    assert_eq!(s.ready.num_capsets, 2);
    assert_ne!(s.ready.features & VIRTIO_GPU_F_VIRGL, 0);
    assert_ne!(s.ready.features & VIRTIO_GPU_F_CONTEXT_INIT, 0);
    let info = s.request(VIRTIO_GPU_CMD_GET_CAPSET_INFO, &[1, 0], VIRTIO_GPU_RESP_OK_CAPSET_INFO);
    assert_eq!(info[24..], encode(&[2, 2, 8, 0]));
    let caps = s.request(VIRTIO_GPU_CMD_GET_CAPSET, &[6, 0], VIRTIO_GPU_RESP_OK_CAPSET);
    assert_eq!(caps[24..], [10, 20, 30, 40]);
    s.request(VIRTIO_GPU_CMD_GET_CAPSET, &[6, 1], PARAM);
    let ctx = |op, args: &[u32], status| s.context(5, op, args, status);
    let mut name = context_args(VIRTIO_GPU_CAPSET_VIRGL2);
    name[0] = 65;
    ctx(VIRTIO_GPU_CMD_CTX_CREATE, &name, PARAM);
    name[0] = 4;
    ctx(VIRTIO_GPU_CMD_CTX_CREATE, &name, OK);
    ctx(VIRTIO_GPU_CMD_CTX_CREATE, &name, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
    let mut texture = [6, 2, 1, 2, 32, 32, 1, 1, 0, 0, 1, 0];
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_3D, &texture);
    texture[0] = 7;
    texture[8] = 32;
    s.request(VIRTIO_GPU_CMD_RESOURCE_CREATE_3D, &texture, PARAM);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, &[6, 1, GPA, 0, PAGE, 0]);
    let mut transfer = [1, 2, 0, 3, 4, 1, 40, 0, 6, 0, 128, 0];
    ctx(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D, &transfer, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
    ctx(VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE, &[6, 0], OK);
    ctx(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D, &transfer, OK);
    ctx(VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D, &transfer, OK);
    transfer[10] = u32::MAX;
    ctx(VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D, &transfer, PARAM);
    ctx(VIRTIO_GPU_CMD_SUBMIT_3D, &[5, 0, 0], PARAM);
    ctx(VIRTIO_GPU_CMD_SUBMIT_3D, &[4, 0, 0x04030201], OK);
    ctx(VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE, &[6, 0], OK);
    ctx(VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE, &[6, 0], OK);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[6, 0]);
    ctx(VIRTIO_GPU_CMD_CTX_DESTROY, &[], OK);
    ctx(VIRTIO_GPU_CMD_SUBMIT_3D, &[4, 0, 0], VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
    s.shutdown();
}
