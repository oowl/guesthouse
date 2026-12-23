// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The wait after a reset until the daemon has let go of guest memory.

use super::*;

const ANSWERS_RESETS: FrameKind = FrameKind::Other(0xf014);
const AT_REST: FrameKind = FrameKind::Other(0xf015);

/// How long a wait for the daemon took, and what came of it.
fn wait_at_rest(device: &GpupvChannelDevice, timeout: Duration) -> (Duration, Result<(), String>) {
    let started = Instant::now();
    let result = device.wait_at_rest(started + timeout, || false);
    (started.elapsed(), result)
}

#[test]
fn a_reset_waits_for_the_daemon_to_answer_that_reset() {
    let mut bridge = Bridge::open(1024, None);
    bridge.daemon.write_all(&frame(ANSWERS_RESETS, 0, 0, &[])).unwrap();
    bridge.device.on_reset();
    assert_reset(&bridge.daemon, 1);
    let short = Duration::from_millis(100);
    let error = wait_at_rest(&bridge.device, short).1.unwrap_err();
    assert!(error.contains("in time"), "{error}");
    // Neither an earlier reset's answer nor the old guest's late replies end the wait.
    bridge.daemon.write_all(&frame(AT_REST, 0, 0, &[])).unwrap();
    bridge.daemon.write_all(&frame(FrameKind::Inband, 0, 0, b"old")).unwrap();
    assert!(wait_at_rest(&bridge.device, short).1.is_err());

    let mut daemon = bridge.daemon.try_clone().unwrap();
    let answer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        daemon.write_all(&frame(AT_REST, 0, 1, &[])).unwrap();
    });
    let (took, result) = wait_at_rest(&bridge.device, TIMEOUT);
    result.unwrap();
    assert!(took >= Duration::from_millis(30) && took < TIMEOUT / 2, "{took:?}");
    answer.join().unwrap();

    // Firmware restarts on its own before anything has opened the channel.
    bridge.device.on_reset();
    assert_reset(&bridge.daemon, 2);
    wait_at_rest(&bridge.device, Duration::ZERO).1.unwrap();

    // The next guest's channel works, and its reset is waited for again.
    bridge.guest = InMemoryVmbusChannel::new(2, 1024);
    bridge.device.on_open(bridge.guest.handle(), &[0; 120]).unwrap();
    assert_event(&bridge.daemon, FrameKind::ChannelOpened, ASKS, &[]);
    bridge.daemon.write_all(&frame(FrameKind::Inband, 0, 0, b"new")).unwrap();
    assert_eq!(bridge.receive().payload, b"new");
    bridge.device.on_reset();
    assert!(wait_at_rest(&bridge.device, short).1.is_err());
}

#[test]
fn a_reset_does_not_wait_long_for_a_daemon_that_cannot_answer() {
    // One from before there were answers, which ignores the flag.
    let bridge = Bridge::open(1024, None);
    bridge.device.on_reset();
    let (took, result) = wait_at_rest(&bridge.device, Duration::from_secs(10));
    assert!(result.unwrap_err().contains("too old"));
    assert!(took < TIMEOUT, "{took:?}");

    let started = Instant::now();
    let result = bridge.device.wait_at_rest(started + TIMEOUT, || true);
    assert!(result.unwrap_err().contains("shutting down"));
    assert!(started.elapsed() < Duration::from_secs(1));

    drop(bridge.daemon);
    let (took, result) = wait_at_rest(&bridge.device, Duration::from_secs(10));
    assert!(result.unwrap_err().contains("ended"));
    assert!(took < Duration::from_secs(1), "{took:?}");

    // A daemon that went while the guest never used its card is no reason not to restart in place.
    let (stream, daemon) = UnixStream::pair().unwrap();
    let config = GpupvChannelConfig::vgpu("vgpu.sock".into());
    let unused = GpupvChannelDevice::from_stream_deferred(stream, config, None).unwrap();
    unused.start_worker().unwrap();
    drop(daemon);
    unused.on_reset();
    wait_at_rest(&unused, Duration::ZERO).1.unwrap();
}
