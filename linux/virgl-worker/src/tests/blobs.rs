// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Resources in memory that the guest and the host share.

use super::*;

#[test]
fn blob_map_overlap_unmap_and_failed_transactions_are_atomic() {
    let s = Session::with_context(None);
    s.blob(10);
    s.blob(11);
    s.issue(0, 24, &command(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[10, 0, 0, 0]));
    s.reply(PARAM);
    s.map(10, PAGE, -libc::ENOMEM);
    let first = s.map(10, PAGE, 0);
    first.write_all_at(b"shared", 0).unwrap();
    for (id, offset) in [(10, 0), (11, PAGE), (11, 1), (11, 4 * PAGE)] {
        s.request(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[id, 0, offset, 0], PARAM);
    }
    s.request(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[11, 0, u32::MAX - PAGE + 1, u32::MAX], PARAM);
    s.unmap(VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB, 10, PAGE, -libc::EBUSY);
    s.request(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[11, 0, PAGE, 0], PARAM);
    s.map(11, 2 * PAGE, 0); // adjacent is fine
    s.unmap(VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB, 10, PAGE, 0);
    let remapped = s.map(10, 0, 0);
    let mut bytes = [0; 6];
    remapped.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"shared");
    s.unmap(VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB, 10, 0, 0);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[10, 0]);
    s.unmap(VIRTIO_GPU_CMD_RESOURCE_UNREF, 11, 2 * PAGE, 0);
    s.shutdown();
}

#[test]
fn mapped_blob_scanout_obeys_stride_and_slot_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("view");
    let s = Session::with_context(Some(&path));
    let view = viewer(&path);
    s.blob(9);
    let mapped = s.map(9, 0, 0);
    let mut bind = [0, 0, 1, 2, 0, 9, 1, 2, 1, 0, 16, 0, 0, 0, 4, 0, 0, 0];
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &bind);
    bind[14] = PAGE - 16;
    s.request(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &bind, PARAM);
    let draw = |v| {
        mapped.write_all_at(&[v; 4], 4).unwrap();
        mapped.write_all_at(&[v + 1; 4], 20).unwrap();
        s.ok(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &[0, 0, 1, 2, 9, 0]);
    };
    draw(1);
    let slots = ring(&view);
    let first = frame(&view, &slots, &[1, 1, 1, 1, 2, 2, 2, 2]);
    for value in 2..=3 {
        draw(value);
        let next = value + 1;
        frame(&view, &slots, &[value, value, value, value, next, next, next, next]);
    }
    draw(4);
    draw(5);
    let mut held = [0; 4];
    slots[first.slot as usize].read_exact_at(&mut held, 0).unwrap();
    assert_eq!(held, [1; 4]);
    view.send(&Message::Release(Release { generation: first.generation, slot: first.slot }), &[]).unwrap();
    let current = frame(&view, &slots, &[5, 5, 5, 5, 6, 6, 6, 6]);
    assert_eq!(current.slot, first.slot);
    s.reset();
    s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(0), OK);
    s.blob(9);
    s.map(9, 0, 0);
    s.shutdown();
}

#[test]
fn blob_mem_flags_page_boundaries_and_guest_scanout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frame");
    let s = Session::with_context(Some(&path));
    let view = viewer(&path);
    let create = VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB;
    for (mem, flags, size) in
        [(0, 1, PAGE), (4, 1, PAGE), (2, 8, PAGE), (2, 4, PAGE), (2, 1, 0), (2, 1, PAGE - 1)]
    {
        s.context(5, create, &[7, mem, flags, 0, 0, 0, size, 0], PARAM);
    }
    for scan in [s.ready.num_scanouts, 15, 16, u32::MAX] {
        let mut blob = [0; 18];
        blob[4] = scan;
        s.request(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &blob, VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
    }
    s.context(5, create, &[7, BLOB_HOST, 0, 0, 0, 0, PAGE * 5, 0], VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY);
    s.context(5, create, &[7, BLOB_HOST, 0, 0, 0, 0, PAGE, 0], OK);
    s.request(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[7, 0, 0, 0], PARAM);
    s.file.write_all_at(&[40, 30, 20, 10], PAGE.into()).unwrap();
    s.ok(create, &[8, BLOB_GUEST, 0, 1, 0, 0, PAGE, 0, GPA, 0, PAGE, 0]);
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &[0, 0, 1, 1, 0, 8, 1, 1, 3, 0, 4, 0, 0, 0, 0, 0, 0, 0]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &[0, 0, 1, 1, 8, 0]);
    frame(&view, &ring(&view), &[10, 20, 30, 40]);
    s.shutdown();
}

#[test]
fn guest_blob_can_defer_backing_until_attach_and_rejects_unbacked_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frame");
    let s = Session::with_context(Some(&path));
    let view = viewer(&path);
    let blob = [8, BLOB_GUEST, 0, 0, 0, 0, PAGE, 0];
    let bind = [0, 0, 1, 1, 0, 8, 1, 1, 1, 0, 4, 0, 0, 0, 0, 0, 0, 0];
    let transfer = [0, 0, 0, 1, 1, 1, 0, 0, 8, 0, 4, 0];
    let flush = [0, 0, 1, 1, 8, 0];
    let unbacked = || {
        s.request(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &bind, PARAM);
        s.request(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &flush, PARAM);
        s.request(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D, &transfer, PARAM);
        s.request(VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D, &transfer, PARAM);
        s.request(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, &[8, 1, GPA, 0, PAGE - 1, 0], PARAM);
    };
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB, &blob);
    unbacked();
    s.file.write_all_at(&[7, 8, 9, 10], PAGE.into()).unwrap();
    s.ok(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, &[8, 1, GPA, 0, PAGE, 0]);
    s.ok(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D, &transfer);
    s.ok(VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D, &transfer);
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &bind);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &flush);
    frame(&view, &ring(&view), &[7, 8, 9, 10]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING, &[8, 0]);
    unbacked();
    s.ok(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, &[8, 1, GPA, 0, PAGE, 0]);
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &bind);
    s.shutdown();
}

#[test]
fn mixed_blob_keeps_the_host_allocation_while_shadow_backing_is_deferred() {
    let s = Session::with_context(None);
    let mixed = [8, BLOB_HOST | BLOB_GUEST, MAPPABLE, 0, 0, 0, PAGE, 0];
    let create = VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB;
    s.context(5, create, &mixed, OK);
    // The host object is already usable and charged before the first attach.
    s.context(5, create, &[9, BLOB_HOST, 0, 0, 0, 0, 4 * PAGE, 0], VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY);
    let file = s.map(8, 0, 0);
    file.write_all_at(b"host", 0).unwrap();
    s.unmap(VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB, 8, 0, 0);
    let attach = VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING;
    s.request(attach, &[8, 1, GPA, 0, PAGE - 1, 0], PARAM);
    s.ok(attach, &[8, 1, GPA, 0, PAGE, 0]);
    s.ok(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D, &[0, 0, 0, 1, 1, 1, 0, 0, 8, 0, 4, 0]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING, &[8, 0]);
    let mut bytes = [0; 4];
    s.map(8, 0, 0).read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"host");
    s.unmap(VIRTIO_GPU_CMD_RESOURCE_UNREF, 8, 0, 0);
    s.context(5, create, &[9, BLOB_HOST, 0, 0, 0, 0, 4 * PAGE, 0], OK);
    s.shutdown();
}

#[test]
fn live_host_blob_quota_recovers_on_unref_and_reset() {
    let create = VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB;
    let oom = VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY;
    let s = Session::with_context(None);
    let host = |id, size, status| s.context(5, create, &[id, BLOB_HOST, 0, 0, 0, 0, size, 0], status);
    host(1, 3 * PAGE, OK);
    host(2, 3 * PAGE, oom);
    let mixed = [3, BLOB_HOST | BLOB_GUEST, 0, 1, 0, 0, PAGE, 0, GPA, 0, PAGE, 0];
    s.context(5, create, &mixed, OK);
    host(2, PAGE, oom);
    // Guest-only pages on a hardware renderer do not consume the host aperture.
    s.ok(create, &[4, BLOB_GUEST, 0, 1, 0, 0, PAGE, 0, GPA, 0, PAGE, 0]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[1, 0]);
    host(2, 3 * PAGE, OK);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[3, 0]);
    host(3, PAGE, OK);
    s.reset();
    s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(0), OK);
    host(1, 4 * PAGE, OK);
    s.shutdown();
}

#[test]
fn software_does_not_negotiate_guest_blobs_even_with_backing() {
    let s = Session::new(None);
    assert_eq!(s.ready.features & VIRTIO_GPU_F_RESOURCE_BLOB, 0);
    s.set_features(u64::MAX);
    s.request(
        VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
        &[1, BLOB_GUEST, 0, 1, 0, 0, PAGE, 0, GPA, 0, PAGE, 0],
        PARAM,
    );
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[1, 1, 1, 1]);
    s.shutdown();
}
