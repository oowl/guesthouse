// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod blobs;
mod fences;
mod renderer;

use crate::backend::*;
use crate::proto::*;
use crate::server::{self, Packet, receive, send};
use crate::virgl_ffi::{Fence, Fences};
use crate::{Config, FrameListener, Mode, Publisher, edid, jail};
use fences::DelayedFences;
use guesthouse_frame_socket::{Format, Frame, FrameSocket, Hello, Message, Release, sized_buffer};
use guesthouse_gpu_worker_proto::{MAX_GPU_WORKER_PAYLOAD, WorkerFrameHeader, WorkerRamSpan};
use renderer::TestRenderer;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{FileExt, PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PAGE: u32 = 4096;
const GPA: u32 = 0x20_000;
const WAIT: Duration = Duration::from_secs(3);
const OK: u32 = VIRTIO_GPU_RESP_OK_NODATA;
const PARAM: u32 = VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER;

fn config(args: &[&str]) -> io::Result<Config> {
    Ok(Config::parse(args.iter().map(Into::into))?.unwrap())
}

fn hello() -> VirglHello {
    VirglHello {
        magic: VIRGL_PROXY_MAGIC,
        version: VIRGL_PROXY_VERSION,
        hostmem_size: u64::from(PAGE) * 4,
        width: 1280,
        height: 720,
        ram_spans: vec![
            WorkerRamSpan { gpa: GPA.into(), mem_offset: PAGE.into(), size: PAGE.into() },
            WorkerRamSpan { gpa: 0x1_0000_0000, mem_offset: 0, size: PAGE.into() },
        ],
    }
}

fn ram() -> OwnedFd {
    sized_buffer("test-virgl-ram", u64::from(PAGE) * 2).unwrap()
}

fn start(
    backend: Box<dyn VirglBackend>,
    publisher: Option<Publisher>,
) -> (UnixStream, JoinHandle<io::Result<()>>) {
    let (client, worker) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    client.set_write_timeout(Some(WAIT)).unwrap();
    let cfg = Config { hostmem: hello().hostmem_size, ..config(&["--sock", "unused"]).unwrap() };
    (client, thread::spawn(move || server::serve(worker, &cfg, backend, publisher)))
}

fn packet(client: &UnixStream, op: u16) -> Packet {
    let p = receive(client).unwrap().unwrap();
    assert_eq!(p.op, op);
    p
}

fn le(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn encode(fields: &[u32]) -> Vec<u8> {
    fields.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn command(kind: u32, fields: &[u32]) -> Vec<u8> {
    let mut data = encode(&[kind, 0, 0, 0, 0, 0]);
    data.extend(encode(fields));
    data
}

fn context_args(init: u32) -> [u32; 18] {
    let mut args = [0; 18];
    args[0] = 4;
    args[1] = init;
    args[2] = u32::from_le_bytes(*b"demo");
    args
}

struct Session {
    socket: UnixStream,
    worker: JoinHandle<io::Result<()>>,
    file: File,
    ready: VirglReady,
}

impl Session {
    fn new(frame: Option<&Path>) -> Self {
        Self::with_backend(Box::<SoftwareVirglBackend>::default(), frame)
    }

    fn with_context(frame: Option<&Path>) -> Self {
        let s = Self::with_backend(Box::<TestRenderer>::default(), frame);
        s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(VIRTIO_GPU_CAPSET_VIRGL2), OK);
        s
    }

    fn with_backend(backend: Box<dyn VirglBackend>, frame: Option<&Path>) -> Self {
        let publisher = frame.map(|p| Publisher::new(jail::bind(p, FrameListener::bind).unwrap()).unwrap());
        let (socket, worker) = start(backend, publisher);
        let file = File::from(ram());
        send(&socket, VIRGL_OP_HELLO, &hello().encode(), Some(file.as_fd())).unwrap();
        let reply = packet(&socket, VIRGL_OP_READY);
        let ready = VirglReady::decode(&reply.data).unwrap();
        assert_eq!((ready.width, ready.height, ready.num_scanouts), (1280, 720, 1));
        Self { socket, worker, file, ready }
    }

    fn issue(&self, queue: u16, cap: u32, request: &[u8]) {
        let mut data = queue.to_le_bytes().to_vec();
        data.extend_from_slice(&cap.to_le_bytes());
        data.extend_from_slice(request);
        send(&self.socket, VIRGL_OP_CMD, &data, None).unwrap();
    }

    fn reply(&self, status: u32) -> Vec<u8> {
        let response = packet(&self.socket, VIRGL_OP_CMD_REPLY);
        assert!(response.fd.is_none());
        assert_eq!(le(&response.data, 0), status, "reply {:x?}", response.data);
        response.data
    }

    fn device_fault(&self) {
        let fault = packet(&self.socket, VIRGL_OP_DEVICE_FAULT);
        assert!(fault.data.is_empty() && fault.fd.is_none());
    }

    fn request(&self, kind: u32, args: &[u32], status: u32) -> Vec<u8> {
        self.issue(0, 2048, &command(kind, args));
        self.reply(status)
    }

    fn ok(&self, kind: u32, args: &[u32]) {
        assert_eq!(self.request(kind, args, OK).len(), HEADER);
    }

    fn context(&self, ctx: u32, kind: u32, args: &[u32], status: u32) {
        let mut req = command(kind, args);
        req[16..20].copy_from_slice(&ctx.to_le_bytes());
        self.issue(0, 2048, &req);
        self.reply(status);
    }

    fn set_features(&self, features: u64) {
        send(&self.socket, VIRGL_OP_SET_FEATURES, &features.to_le_bytes(), None).unwrap();
        let ack = packet(&self.socket, VIRGL_OP_SET_FEATURES_DONE);
        assert!(ack.data.is_empty() && ack.fd.is_none());
    }

    fn reset(&self) {
        send(&self.socket, VIRGL_OP_RESET, &[], None).unwrap();
        let ack = packet(&self.socket, VIRGL_OP_RESET_DONE);
        assert!(ack.data.is_empty() && ack.fd.is_none());
    }

    fn shutdown(self) {
        send(&self.socket, VIRGL_OP_SHUTDOWN, &[], None).unwrap();
        self.worker.join().unwrap().unwrap();
        assert!(receive(&self.socket).unwrap().is_none());
    }

    fn blob(&self, id: u32) {
        self.context(
            5,
            VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
            &[id, BLOB_HOST, MAPPABLE, 0, 0, 0, PAGE, 0],
            OK,
        );
    }

    fn map(&self, id: u32, offset: u32, status: i32) -> File {
        self.issue(0, 32, &command(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[id, 0, offset, 0]));
        let packet = packet(&self.socket, VIRGL_OP_BLOB_MAP);
        let map = VirglBlobMapReq::decode(&packet.data).unwrap();
        assert_eq!((map.offset, map.len, map.prot), (offset.into(), PAGE.into(), 3));
        let file = File::from(packet.fd.unwrap());
        assert_eq!(file.metadata().unwrap().len(), PAGE.into());
        // SAFETY: integer-only queries on the received descriptor.
        unsafe {
            assert_eq!(libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) & 7, 7);
            assert_eq!(libc::fcntl(file.as_raw_fd(), libc::F_GETFD) & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
        send(&self.socket, VIRGL_OP_BLOB_REPLY, &status.to_le_bytes(), None).unwrap();
        if status == 0 {
            let response = self.reply(VIRTIO_GPU_RESP_OK_MAP_INFO);
            assert_eq!(response.len(), 32);
            assert_eq!(le(&response, HEADER), VIRTIO_GPU_MAP_CACHE_CACHED);
        } else {
            self.reply(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        file
    }

    fn unmap(&self, op: u32, id: u32, offset: u32, status: i32) {
        self.issue(0, 24, &command(op, &[id, 0]));
        let p = packet(&self.socket, VIRGL_OP_BLOB_UNMAP);
        assert!(p.fd.is_none());
        assert_eq!(
            VirglBlobUnmapReq::decode(&p.data).unwrap(),
            VirglBlobUnmapReq { offset: offset.into(), len: PAGE.into() }
        );
        send(&self.socket, VIRGL_OP_BLOB_REPLY, &status.to_le_bytes(), None).unwrap();
        self.reply(if status == 0 { OK } else { VIRTIO_GPU_RESP_ERR_UNSPEC });
    }
}

fn viewer(path: &Path) -> FrameSocket {
    let socket = FrameSocket::connect(path).unwrap();
    let formats = vec![Format { fourcc: u32::from_le_bytes(*b"XR24"), modifier: 0 }];
    socket
        .send(
            &Message::Hello(Hello { formats, refresh_millihertz: 60_000, peak_nits: 0, wants_memory: true }),
            &[],
        )
        .unwrap();
    socket
}

fn next(viewer: &FrameSocket) -> guesthouse_frame_socket::Packet {
    let mut poll = libc::pollfd { fd: viewer.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: live socket, one writable pollfd. A broken publisher fails the test without hanging.
    assert_eq!(unsafe { libc::poll(&raw mut poll, 1, WAIT.as_millis() as i32) }, 1);
    viewer.receive().unwrap().unwrap()
}

fn ring(viewer: &FrameSocket) -> Vec<File> {
    let p = next(viewer);
    let Message::Ring(ring) = p.message else { panic!("expected ring") };
    assert_eq!(p.fds.len(), ring.slots as usize);
    assert_eq!(ring.slots, 3);
    p.fds.into_iter().map(File::from).collect()
}

fn frame(viewer: &FrameSocket, files: &[File], expected: &[u8]) -> Frame {
    let Message::Frame(frame) = next(viewer).message else { panic!("expected frame") };
    let slot = &files[frame.slot as usize];
    let desc = frame.descriptor;
    assert!(desc.fits(slot.metadata().unwrap().len()));
    assert_eq!(desc.format.fourcc, u32::from_le_bytes(*b"XR24"));
    let mut pixels = vec![0; (desc.stride * desc.height) as usize];
    slot.read_exact_at(&mut pixels, desc.offset).unwrap();
    assert_eq!(pixels, expected);
    frame
}

#[test]
fn edid_has_preferred_timing_monitor_name_and_checksum() {
    for (width, height) in [(64, 64), (640, 480), (1920, 1080), (2560, 1440), (3840, 2160), (4095, 4095)] {
        let block = edid::block(width, height);
        assert_eq!(block[..8], [0, 255, 255, 255, 255, 255, 255, 0]);
        assert_eq!(block[18..20], [1, 4]);
        assert_eq!(block[126], 0);
        assert_eq!(block.iter().copied().fold(0, u8::wrapping_add), 0);
        assert_eq!(&block[77..87], b"Guesthouse");
        assert_eq!(u32::from(block[56]) | (u32::from(block[58] >> 4) << 8), width);
        assert_eq!(u32::from(block[59]) | (u32::from(block[61] >> 4) << 8), height);
        assert_ne!(u16::from_le_bytes([block[54], block[55]]), 0);
    }
}

#[test]
fn sealed_ram_to_live_viewer_over_both_wire_protocols() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frame.sock");
    let s = Session::new(Some(&path));
    let viewer = viewer(&path);
    assert_eq!(s.ready.num_capsets, 0);
    assert_eq!(s.ready.features, VIRTIO_GPU_F_EDID);
    let display = s.request(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, &[], VIRTIO_GPU_RESP_OK_DISPLAY_INFO);
    assert_eq!(display.len(), HEADER + 16 * 24);
    assert_eq!(display[24..48], encode(&[0, 0, 1280, 720, 1, 0]));
    assert!(display[48..].iter().all(|v| *v == 0));
    let edid = s.request(VIRTIO_GPU_CMD_GET_EDID, &[0, 0], VIRTIO_GPU_RESP_OK_EDID);
    assert_eq!(edid.len(), 1056);
    assert_eq!(le(&edid, HEADER), 128);
    assert_eq!(edid[32..160], edid::block(1280, 720));
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[7, 2, 2, 2]);
    // Split mid-pixel across discontiguous GPAs, whose file offsets run in reverse.
    let pixels = (1..=16).collect::<Vec<u8>>();
    s.file.write_all_at(&pixels[..5], (PAGE + 13).into()).unwrap();
    s.file.write_all_at(&pixels[5..], 73).unwrap();
    s.ok(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, &[7, 2, GPA + 13, 0, 5, 0, 73, 1, 11, 0]);
    s.ok(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D, &[0, 0, 2, 2, 0, 0, 7, 0]);
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT, &[0, 0, 2, 2, 0, 7]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &[0, 0, 2, 2, 7, 0]);
    let slots = ring(&viewer);
    let shown = frame(&viewer, &slots, &pixels);
    let d = shown.descriptor;
    assert_eq!((d.width, d.height, d.stride), (2, 2, 8));
    viewer.send(&Message::Release(Release { generation: shown.generation, slot: shown.slot }), &[]).unwrap();
    s.ok(VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING, &[7, 0]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[7, 0]);
    s.request(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[7, 0], VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
    s.shutdown();
}

#[test]
fn cropped_transfer_and_late_viewer_need_no_second_flush() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frame.sock");
    let s = Session::new(Some(&path));
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[7, 67, 3, 3]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, &[7, 1, GPA, 0, 36, 0]);
    s.file.write_all_at(&[1, 2, 3, 4], (PAGE + 3).into()).unwrap();
    s.file.write_all_at(&[5, 6, 7, 8], (PAGE + 15).into()).unwrap();
    s.ok(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D, &[1, 1, 1, 2, 3, 0, 7, 0]);
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT, &[1, 1, 1, 2, 0, 7]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &[0, 0, 3, 3, 7, 0]);
    let first = viewer(&path);
    let expected = [3, 2, 1, 4, 7, 6, 5, 8];
    frame(&first, &ring(&first), &expected);
    drop(first);
    let second = viewer(&path);
    frame(&second, &ring(&second), &expected);
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT, &[0; 6]);
    s.shutdown();
}

#[test]
fn software_refuses_uuids_and_capsets_and_preserves_fences() {
    let s = Session::new(None);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[19, 3, 10, 10]);
    s.request(VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID, &[19, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_GET_CAPSET_INFO, &[0, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_GET_CAPSET, &[VIRTIO_GPU_CAPSET_DRM, 0], PARAM);
    let mut encoded = encode(&[VIRTIO_GPU_CMD_GET_EDID, FENCE, 6, 0xffaa_0011, 0, 0, 0, 0]);
    s.issue(0, 160, &encoded);
    let reply = s.reply(VIRTIO_GPU_RESP_OK_EDID);
    assert_eq!(reply[4..24], encoded[4..24]);
    encoded[24] = 16;
    s.issue(0, 24, &encoded);
    let reply = s.reply(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
    assert_eq!(reply[4..24], encoded[4..24]);
    s.reset();
    s.request(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[19, 0], VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[19, 3, 10, 10]);
    s.request(VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID, &[19, 0], PARAM);
    s.shutdown();
}

#[test]
fn completed_errors_preserve_fence_identity() {
    let s = Session::new(None);
    let create = VIRTIO_GPU_CMD_RESOURCE_CREATE_2D;
    s.ok(create, &[7, 2, 1, 1]);
    s.issue(0, 24, &encode(&[create, FENCE, 43, 0, 0, 0, 7, 2, 1, 1]));
    let reply = s.reply(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
    assert_eq!(reply[4..], encode(&[FENCE, 43, 0, 0, 0]));
    s.shutdown();

    let s = Session::with_context(None);
    let req = encode(&[VIRTIO_GPU_CMD_GET_EDID, FENCE | RING, 44, 0xffaa_0011, 5, 7, 0, 0]);
    // The response buffer can hold only an error header.
    s.issue(0, 24, &req);
    assert_eq!(s.reply(PARAM)[4..], req[4..HEADER]);
    // The command feature is missing, but the fence timeline is still valid.
    s.set_features(s.ready.features & !VIRTIO_GPU_F_EDID);
    s.issue(0, 160, &req);
    assert_eq!(s.reply(PARAM)[4..], req[4..HEADER]);
    s.shutdown();
}

#[test]
fn negotiated_features_are_masked_and_reset_restores_ready() {
    let s = Session::new(None);
    s.set_features(u64::MAX);
    s.request(VIRTIO_GPU_CMD_GET_CAPSET_INFO, &[0, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB, &[1, BLOB_HOST, 0, 0, 0, 0, PAGE, 0], PARAM);
    s.set_features(0);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[7, 1, 1, 1]);
    s.request(VIRTIO_GPU_CMD_GET_EDID, &[0, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID, &[7, 0], PARAM);
    let blob = [9, BLOB_GUEST, 0, 0, 0, 0, PAGE, 0];
    s.request(VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB, &blob, PARAM);
    s.request(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[9, 0, 0, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB, &[9, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_SET_SCANOUT_BLOB, &[0; 18], PARAM);
    s.set_features(VIRTIO_GPU_F_RESOURCE_UUID);
    s.request(VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID, &[7, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_GET_EDID, &[0, 0], PARAM);
    s.reset();
    s.request(VIRTIO_GPU_CMD_GET_EDID, &[0, 0], VIRTIO_GPU_RESP_OK_EDID);
    s.request(VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB, &blob, PARAM);
    s.shutdown();
}

#[test]
fn set_features_requires_exactly_one_u64() {
    for len in [0, 4, 7, 9] {
        let s = Session::new(None);
        send(&s.socket, VIRGL_OP_SET_FEATURES, &vec![0; len], None).unwrap();
        assert_eq!(s.worker.join().unwrap().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn virgl_commands_and_host_blobs_require_negotiation_and_a_live_context() {
    let s = Session::with_context(None);
    assert_eq!(s.ready.features & VIRTIO_GPU_F_RESOURCE_UUID, 0);
    assert_ne!(s.ready.features & VIRTIO_GPU_F_RESOURCE_BLOB, 0);
    let create = VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB;
    let host = [10, BLOB_HOST, MAPPABLE, 0, 0, 0, PAGE, 0];
    let mixed = [11, BLOB_HOST | BLOB_GUEST, 0, 1, 0, 0, PAGE, 0, GPA, 0, PAGE, 0];
    s.set_features(s.ready.features & !VIRTIO_GPU_F_VIRGL);
    s.request(VIRTIO_GPU_CMD_GET_CAPSET_INFO, &[0, 0], PARAM);
    s.request(VIRTIO_GPU_CMD_GET_CAPSET, &[VIRTIO_GPU_CAPSET_DRM, 0], PARAM);
    s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(0), PARAM);
    s.context(5, VIRTIO_GPU_CMD_CTX_DESTROY, &[], PARAM);
    for op in [VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE, VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE] {
        s.context(5, op, &[6, 0], PARAM);
    }
    s.request(VIRTIO_GPU_CMD_RESOURCE_CREATE_3D, &[6, 2, 1, 2, 32, 32, 1, 1, 0, 0, 1, 0], PARAM);
    for op in [VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D, VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D] {
        s.context(5, op, &[1, 2, 0, 3, 4, 1, 40, 0, 6, 0, 128, 0], PARAM);
    }
    s.context(5, VIRTIO_GPU_CMD_SUBMIT_3D, &[0, 0], PARAM);
    for ctx in [0, 5] {
        s.context(ctx, create, &host, PARAM);
        s.context(ctx, create, &mixed, PARAM);
    }
    s.set_features(s.ready.features);
    for ctx in [0, 42] {
        s.context(ctx, create, &host, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
        s.context(ctx, create, &mixed, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
    }
    s.context(5, create, &host, OK);
    s.context(5, create, &mixed, OK);
    s.request(VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID, &[10, 0], PARAM);
    s.shutdown();
}

#[test]
fn context_init_and_ring_index_are_checked_before_dispatch() {
    let s = Session::with_backend(Box::<TestRenderer>::default(), None);
    let create = |init, status| s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(init), status);
    let submit = |ctx, ring, status| {
        let req = encode(&[VIRTIO_GPU_CMD_SUBMIT_3D, FENCE | RING, 17, 0xabcd, ctx, ring, 0, 0]);
        s.issue(0, 24, &req);
        let reply = s.reply(status);
        assert_eq!(reply[4..], req[4..HEADER]);
    };
    s.set_features(VIRTIO_GPU_F_VIRGL);
    create(VIRTIO_GPU_CAPSET_VIRGL2, PARAM);
    create(2 << 8, PARAM);
    create(0, OK);
    submit(5, 0, PARAM);
    s.issue(0, 24, &encode(&[VIRTIO_GPU_CMD_SUBMIT_3D, RING, 0, 0, 5, 0, 0, 0]));
    s.reply(PARAM);
    s.reset();
    create((MAX_RINGS + 1) << 8, PARAM);
    create(1 << 16, PARAM);
    create((2 << 8) | VIRTIO_GPU_CAPSET_VIRGL2, OK);
    submit(0, 0, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
    submit(5, 1, OK);
    submit(5, 2, PARAM);
    s.reset();
    create(VIRTIO_GPU_CAPSET_VIRGL2, OK);
    submit(5, MAX_RINGS - 1, OK);
    submit(5, MAX_RINGS, PARAM);
    s.shutdown();
}

#[test]
fn cursorq_tracks_shape_hotspot_and_visibility_including_zero_response_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("view");
    let s = Session::new(Some(&path));
    let view = viewer(&path);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[3, 1, 64, 64]);
    let update = command(VIRTIO_GPU_CMD_UPDATE_CURSOR, &[0, 23, 10, 0, 3, 2, 1, 0]);
    s.issue(0, 24, &update);
    s.reply(PARAM);
    s.issue(1, 24, &update);
    s.reply(OK);
    view.send(&Message::CursorWanted, &[]).unwrap();
    let p = next(&view);
    let Message::CursorShape(shape) = p.message else { panic!("expected cursor shape") };
    assert!(shape.fits());
    assert_eq!(p.fds.len(), 1);
    assert_eq!((shape.hot_x, shape.hot_y), (2, 1));
    let Message::CursorMove(pos) = next(&view).message else { panic!("position") };
    assert!(pos.visible);
    assert_eq!((pos.x, pos.y), (21, 9));
    s.issue(1, 0, &command(VIRTIO_GPU_CMD_MOVE_CURSOR, &[0, 1, 6, 0, 0, 0, 0, 0]));
    assert!(packet(&s.socket, VIRGL_OP_CMD_REPLY).data.is_empty());
    let Message::CursorMove(pos) = next(&view).message else { panic!("move") };
    assert_eq!((pos.x, pos.y), (-1, 5));
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[3, 0]);
    let Message::CursorMove(pos) = next(&view).message else { panic!("hide") };
    assert!(!pos.visible);
    s.shutdown();
}

#[test]
fn rejects_bad_resource_ids_dimensions_formats_and_scanouts() {
    let s = Session::new(None);
    let create = VIRTIO_GPU_CMD_RESOURCE_CREATE_2D;
    s.request(create, &[0, 2, 1, 1], VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
    for args in [[1, 1, 0, 4], [1, 1, 5, 16_385], [1, 1, 16_384, 16_384], [1, 7, 1, 1], [1, 1, u32::MAX, 1]] {
        s.request(create, &args, PARAM);
    }
    for format in [1, 2, 3, 4, 67, 68, 121, 134] {
        s.ok(create, &[format, format, 2, 2]);
        s.request(create, &[format, format, 2, 2], VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
    }
    for scan in [s.ready.num_scanouts, 15, 16, u32::MAX] {
        let bad = VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID;
        s.request(VIRTIO_GPU_CMD_SET_SCANOUT, &[0, 0, 2, 2, scan, 1], bad);
        s.request(VIRTIO_GPU_CMD_GET_EDID, &[scan, 0], bad);
        for op in [VIRTIO_GPU_CMD_UPDATE_CURSOR, VIRTIO_GPU_CMD_MOVE_CURSOR] {
            s.issue(1, 24, &command(op, &[scan, 0, 0, 0, 0, 0, 0, 0]));
            s.reply(bad);
        }
    }
    s.request(VIRTIO_GPU_CMD_SET_SCANOUT, &[u32::MAX, 0, 2, 2, 0, 1], PARAM);
    s.request(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &[0, 1, 2, 2, 1, 0], PARAM);
    s.shutdown();
}

#[test]
fn rejects_bad_scatter_gather_and_transfer_ranges() {
    let s = Session::new(None);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[1, 1, 3, 3]);
    let attach = VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING;
    for args in [
        [1, 1, GPA, 0, 0, 0],
        [1, 1, GPA + PAGE - 1, 0, 2, 0],
        [1, 1, u32::MAX, u32::MAX, 1, 0],
        [1, 2, GPA, 0, 4, 0],
        [1, 1, 0, 0, 1, 0],
    ] {
        s.request(attach, &args, PARAM);
    }
    let mut too_many = vec![1, MAX_ENTRIES as u32 + 1];
    too_many.extend([GPA, 0, 4, 0].repeat(MAX_ENTRIES + 1));
    s.request(attach, &too_many, PARAM);
    s.ok(attach, &[1, 1, GPA, 0, 32, 0]);
    s.request(attach, &[1, 1, GPA, 0, 32, 0], PARAM);
    for args in [
        [0, 0, 3, 3, 0, 0, 1, 0],
        [0, 0, 1, 1, u32::MAX, u32::MAX, 1, 0],
        [2, 0, 2, 1, 0, 0, 1, 0],
        [0, 2, 1, 2, 0, 0, 1, 0],
    ] {
        s.request(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D, &args, PARAM);
    }
    s.ok(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D, &[0, 0, 2, 3, 0, 0, 1, 0]);
    s.shutdown();
}

#[test]
fn malformed_commands_and_response_limits_do_not_mutate_resources() {
    let s = Session::new(None);
    let create = command(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[9, 1, 1, 1]);
    for len in 0..create.len() {
        s.issue(0, 24, &create[..len]);
        s.reply(PARAM);
    }
    s.issue(0, 23, &create);
    assert!(packet(&s.socket, VIRGL_OP_CMD_REPLY).data.is_empty());
    s.issue(0, u32::MAX, &create);
    s.reply(PARAM);
    s.issue(2, 24, &create);
    s.reply(PARAM);
    s.request(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[9, 1, 1, 1, 0], PARAM);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[9, 1, 1, 1]);
    s.issue(0, 24, &command(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, &[]));
    s.reply(PARAM);
    s.request(u32::MAX, &[], VIRTIO_GPU_RESP_ERR_UNSPEC);
    s.shutdown();
}

#[test]
fn rejects_unsealed_missing_and_out_of_bounds_ram() {
    let (client, worker) = start(Box::<SoftwareVirglBackend>::default(), None);
    send(&client, VIRGL_OP_HELLO, &hello().encode(), None).unwrap();
    assert!(worker.join().unwrap().is_err());
    let (client, worker) = start(Box::<SoftwareVirglBackend>::default(), None);
    let plain = tempfile::tempfile().unwrap();
    plain.set_len(u64::from(PAGE) * 2).unwrap();
    send(&client, VIRGL_OP_HELLO, &hello().encode(), Some(plain.as_fd())).unwrap();
    assert!(worker.join().unwrap().is_err());
    for bad in [
        WorkerRamSpan { gpa: GPA.into(), mem_offset: 0, size: 1 },
        WorkerRamSpan { gpa: u64::MAX, mem_offset: 0, size: 1 },
        WorkerRamSpan { gpa: 0, mem_offset: u64::MAX, size: 1 },
        WorkerRamSpan { gpa: 0, mem_offset: 0, size: 0 },
        WorkerRamSpan { gpa: 0, mem_offset: 8192, size: 1 },
    ] {
        let mut spans = hello().ram_spans;
        spans.push(bad);
        assert!(GuestRam::new(ram(), spans).is_err());
    }
}

#[test]
fn transport_handles_fragmentation_and_refuses_oversized_or_extra_control_data() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let bytes = WorkerFrameHeader::new(VIRGL_OP_CMD, 0, 3).to_bytes();
    client.write_all(&bytes[..1]).unwrap();
    client.write_all(&bytes[1..]).unwrap();
    client.write_all(b"abc").unwrap();
    assert_eq!(packet(&server, VIRGL_OP_CMD).data, b"abc");
    for header in
        [WorkerFrameHeader::new(1, 0, MAX_GPU_WORKER_PAYLOAD as u32 + 1), WorkerFrameHeader::new(1, 1, 0)]
    {
        client.write_all(&header.to_bytes()).unwrap();
        assert_eq!(receive(&server).err().unwrap().kind(), io::ErrorKind::InvalidData);
    }
    let s = Session::new(None);
    send(&s.socket, VIRGL_OP_RESET, &[], Some(s.file.as_fd())).unwrap();
    assert!(s.worker.join().unwrap().is_err());
}

#[test]
fn invalid_nested_blob_reply_closes_channel() {
    let s = Session::with_context(None);
    s.blob(1);
    s.issue(0, 32, &command(VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB, &[1, 0, 0, 0]));
    packet(&s.socket, VIRGL_OP_BLOB_MAP);
    send(&s.socket, VIRGL_OP_BLOB_REPLY, &[0], None).unwrap();
    assert!(s.worker.join().unwrap().is_err());
}

#[test]
fn socket_publication_is_private_and_never_replaces_files_or_links() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker");
    let listener = jail::bind(&path, |p| UnixListener::bind(p)).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(jail::bind(&path, FrameListener::bind).is_err());
    let _client = UnixStream::connect(&path).unwrap();
    jail::verify_peer(listener.accept().unwrap().0.as_fd()).unwrap();
    let file = dir.path().join("keep");
    let link = dir.path().join("link");
    fs::write(&file, b"kept").unwrap();
    symlink(&file, &link).unwrap();
    for destination in [&file, &link] {
        assert!(jail::bind(destination, FrameListener::bind).is_err());
    }
    assert!(link.is_symlink());
    assert_eq!(fs::read(file).unwrap(), b"kept");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
fn cli_defaults_modes_paths_and_limits() {
    let cfg = config(&["--sock", "vg"]).unwrap();
    assert_eq!(cfg.mode, Mode::Auto);
    assert_eq!(cfg.hostmem, 8 << 30);
    assert!(!cfg.detached);
    let cfg = config(&[
        "--socket",
        "vg",
        "--mode",
        "venus",
        "--render-node",
        "/dev/dri/renderD129",
        "--detached",
        "--frame-sock",
        "frames",
        "--cache-dir",
        "cache",
        "--width",
        "2560",
        "--height",
        "1440",
        "--hostmem-mb",
        "64",
        "--require-sandbox",
        "0",
    ])
    .unwrap();
    assert_eq!(cfg.mode, Mode::Venus);
    assert_eq!(cfg.node.as_deref(), Some(Path::new("/dev/dri/renderD129")));
    assert_eq!(cfg.frame_sock.as_deref(), Some(Path::new("frames")));
    assert_eq!(cfg.cache.as_deref(), Some(Path::new("cache")));
    assert!(cfg.detached && !cfg.require_sandbox);
    assert_eq!((cfg.width, cfg.height, cfg.hostmem), (Some(2560), Some(1440), 64 << 20));
    assert!(config(&["--sock", "vg", "--mode", "software", "--no-pdeathsig"]).unwrap().detached);
    assert!(config(&[]).is_err());
    for (name, value) in [
        ("--mode", "native"),
        ("--mode", "venus"),
        ("--mode", "invalid"),
        ("--height", "0"),
        ("--height", "63"),
        ("--width", "1"),
        ("--width", "4096"),
        ("--hostmem-mb", "18446744073709551615"),
        ("--require-sandbox", "2"),
        ("--frame-sock", "vg"),
        ("--other", "x"),
    ] {
        assert!(config(&["--sock", "vg", name, value]).is_err());
    }
}

#[test]
fn rejects_extra_and_truncated_scm_rights() {
    for count in [2, 12] {
        let (client, worker) = UnixStream::pair().unwrap();
        let file = ram();
        let mut data = WorkerFrameHeader::new(VIRGL_OP_HELLO, 0, 0).to_bytes();
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        let mut control = [0usize; 16];
        // SAFETY: the aligned buffer holds a single rights message for up to 12 descriptors.
        // Each is a borrowed copy of the same live memfd.
        unsafe {
            let bytes = count * size_of::<i32>();
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(bytes as u32) as usize;
            let c = libc::CMSG_FIRSTHDR(&raw const msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(bytes as u32) as usize;
            for i in 0..count {
                libc::CMSG_DATA(c).cast::<i32>().add(i).write_unaligned(file.as_raw_fd());
            }
            assert_eq!(libc::sendmsg(client.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL), 8);
        }
        assert_eq!(receive(&worker).err().unwrap().kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn handshake_uses_display_defaults_and_explicit_cli_overrides() {
    for (args, expected) in [
        (vec!["--sock", "vg"], (1920, 1080)),
        (vec!["--sock", "vg", "--width", "1440", "--height", "900"], (1440, 900)),
        (vec!["--sock", "vg", "--width", "64", "--height", "4095"], (64, 4095)),
    ] {
        let cfg = Config { hostmem: hello().hostmem_size, ..config(&args).unwrap() };
        let (client, worker) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(WAIT)).unwrap();
        let handle =
            thread::spawn(move || server::serve(worker, &cfg, Box::<SoftwareVirglBackend>::default(), None));
        let unspecified = VirglHello { width: 0, height: 0, ..hello() };
        send(&client, VIRGL_OP_HELLO, &unspecified.encode(), Some(ram().as_fd())).unwrap();
        let ready = VirglReady::decode(&packet(&client, VIRGL_OP_READY).data).unwrap();
        assert_eq!((ready.width, ready.height), expected);
        drop(client);
        handle.join().unwrap().unwrap();
    }
}

#[test]
fn handshake_rejects_mismatched_apertures_and_out_of_range_displays() {
    let reject = |hello: VirglHello| {
        let (client, worker) = start(Box::<SoftwareVirglBackend>::default(), None);
        send(&client, VIRGL_OP_HELLO, &hello.encode(), Some(ram().as_fd())).unwrap();
        let err = worker.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        err.to_string()
    };
    for pages in [3, 5] {
        let msg = reject(VirglHello { hostmem_size: u64::from(PAGE) * pages, ..hello() });
        assert_eq!(msg, "mismatched hostmem aperture size");
    }
    for (width, height) in [(0, 64), (64, 63), (63, 64), (4096, 64), (64, 4096)] {
        reject(VirglHello { width, height, ..hello() });
    }
}

#[test]
fn active_resource_limit_recovers_on_unref() {
    let s = Session::new(None);
    for id in 1..=MAX_RESOURCES as u32 {
        s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[id, 1, 1, 1]);
    }
    let next = [MAX_RESOURCES as u32 + 1, 1, 1, 1];
    s.request(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &next, VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_UNREF, &[1, 0]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &next);
    s.shutdown();
}
