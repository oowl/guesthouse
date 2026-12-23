// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Replies that wait for a fence.

use super::*;

pub(super) struct DelayedFences {
    pub(super) fences: Arc<Fences>,
    pub(super) submitted: mpsc::Sender<Fence>,
    pub(super) timeout: Duration,
}

fn delayed_session(timeout: Duration) -> (Session, Arc<Fences>, mpsc::Receiver<Fence>) {
    let fences = Arc::<Fences>::default();
    let (submitted, received) = mpsc::channel();
    let delayed = Some(DelayedFences { fences: Arc::clone(&fences), submitted, timeout });
    let renderer = TestRenderer { delayed, ..TestRenderer::default() };
    (Session::with_backend(Box::new(renderer), None), fences, received)
}

fn assert_no_reply(s: &Session) {
    let mut poll = libc::pollfd { fd: s.socket.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: the session keeps this socket alive for the duration of poll.
    assert_eq!(unsafe { libc::poll(&raw mut poll, 1, 20) }, 0);
}

#[test]
fn delayed_fence_replies_only_after_the_matching_timeline_retires() {
    let (s, fences, received) = delayed_session(WAIT);
    s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(0), OK);
    let submit = encode(&[VIRTIO_GPU_CMD_SUBMIT_3D, FENCE | RING, 6, 0xffaa_0011, 5, 7, 4, 0, 0x04030201]);
    s.issue(0, 24, &submit);
    let fence = received.recv_timeout(WAIT).unwrap();
    let Fence::Context { ctx: 5, ring: 7, token } = fence else { panic!("unexpected fence {fence:?}") };
    fences.retire(Fence::Global(token as u32));
    fences.retire(Fence::Context { ctx: 5, ring: 6, token });
    fences.retire(Fence::Context { ctx: 5, ring: 7, token: token + (1 << 32) });
    assert_no_reply(&s);
    fences.retire(fence);
    assert_eq!(s.reply(OK)[4..], submit[4..HEADER]);
    // The renderer context must stay live long enough to submit its final fence.
    let destroy = encode(&[VIRTIO_GPU_CMD_CTX_DESTROY, FENCE | RING, 7, 0xffaa_0011, 5, 7]);
    s.issue(0, 24, &destroy);
    let last = received.recv_timeout(WAIT).unwrap();
    assert_ne!(last, fence);
    fences.retire(last);
    assert_eq!(s.reply(OK)[4..], destroy[4..]);
    s.context(5, VIRTIO_GPU_CMD_SUBMIT_3D, &[0, 0], VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID);
    s.shutdown();
}

#[test]
fn timed_out_fence_reports_device_fault_until_reset() {
    let (s, fences, received) = delayed_session(Duration::from_millis(20));
    s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(0), OK);
    // Data-bearing commands must also wait for hardware completion.
    let req = encode(&[VIRTIO_GPU_CMD_GET_EDID, FENCE, 0x1100, 0xffaa_0011, 0, 0, 0, 0]);
    s.issue(0, 160, &req);
    let late = received.recv_timeout(WAIT).unwrap();
    assert!(matches!(late, Fence::Global(_)));
    s.device_fault();
    s.issue(0, 160, &req);
    s.device_fault();
    s.issue(0, 2048, &command(VIRTIO_GPU_CMD_GET_DISPLAY_INFO, &[]));
    s.device_fault();
    s.issue(1, 0, &command(VIRTIO_GPU_CMD_MOVE_CURSOR, &[0; 8]));
    s.device_fault();
    assert!(received.try_recv().is_err());
    s.reset();
    // Both the engine and renderer must have released the old context.
    s.context(5, VIRTIO_GPU_CMD_CTX_CREATE, &context_args(0), OK);
    s.issue(0, 160, &req);
    let next = received.recv_timeout(WAIT).unwrap();
    assert_ne!(next, late);
    fences.retire(late);
    assert_no_reply(&s);
    fences.retire(next);
    assert_eq!(s.reply(VIRTIO_GPU_RESP_OK_EDID)[4..HEADER], req[4..HEADER]);
    s.shutdown();
}

#[test]
fn cursor_fence_timeout_with_no_response_buffer_reports_fault_and_allows_shutdown() {
    let (s, _fences, received) = delayed_session(Duration::ZERO);
    let req = encode(&[VIRTIO_GPU_CMD_MOVE_CURSOR, FENCE, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    s.issue(1, 0, &req);
    received.recv_timeout(WAIT).unwrap();
    s.device_fault();
    s.shutdown();
}
