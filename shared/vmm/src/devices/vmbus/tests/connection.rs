// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Finding the bus, connecting to it and starting over.

use super::*;

#[test]
fn supported_versions_and_invalid_hypercalls() {
    let g = Guest::new();
    for version in [0x30000, 0x40000, 0x40001, 0x50000, 0x50001, 0x50002, 0x50003] {
        g.connect(version);
        g.post(&message(16, &[]));
        g.reply(17);
    }
    for version in [0x20004, 0x30001, 0x40002, 0x50004, 0x60000] {
        g.post(&contact(version, 2));
        assert_eq!(g.reply(15)[8], 0);
    }
    for version in [0x50000, 0x50003] {
        for sint in [0, 1, 15, 16, 255] {
            assert_eq!(g.post_on(4, &contact(version, sint)), HV_STATUS_INVALID_PARAMETER);
        }
    }
    assert_eq!(g.hypercall(0x5e, 0), HV_STATUS_INVALID_HYPERCALL_CODE);
    assert_eq!(g.hypercall(0x1005c, POST), HV_STATUS_INVALID_HYPERCALL_INPUT);
    assert_eq!(g.hypercall(0x5c, POST + 3), HV_STATUS_INVALID_ALIGNMENT);
    assert_eq!(g.hypercall(0x5d, SIGNAL + 4), HV_STATUS_INVALID_ALIGNMENT);
    assert_eq!(g.hypercall(0x5c, 1 << 35), HV_STATUS_INVALID_PARAMETER);
    assert_eq!(g.post_on(17, &contact(0x50003, 0)), HV_STATUS_INVALID_CONNECTION_ID);
    assert_eq!(g.post_on(1, &[0; 241]), HV_STATUS_INVALID_PARAMETER);
    assert_eq!(g.post_on(4, &[14, 0, 0, 0]), HV_STATUS_INVALID_PARAMETER);
    assert_eq!(g.hypercall(0x1005d, 1), HV_STATUS_INVALID_CONNECTION_ID);
    g.mem.set_smm_dma_exclusions(false, Some((POST, 8192)));
    assert_eq!(g.hypercall(0x5c, POST), HV_STATUS_INVALID_PARAMETER);
    assert_eq!(g.hypercall(0x5d, SIGNAL), HV_STATUS_INVALID_PARAMETER);
    g.no_replies();
}

/// Windows 11 26300 asks for 6.0, then for 5.3, both on connection 1 and
/// with the SINT selector left zero. Linux asks on connection 4 for SINT 2.
#[test]
fn windows_negotiates_on_connection_1_without_a_sint() {
    for (connection, sint) in [(1, 0), (4, 2)] {
        let g = Guest::new();
        assert_eq!(g.post_on(connection, &contact(0x60000, sint)), HV_STATUS_SUCCESS);
        assert_eq!(g.reply(15)[8], 0);
        assert_eq!(g.post_on(connection, &contact(VMBUS_VERSION_WIN10_V5_3, sint)), HV_STATUS_SUCCESS);
        assert_eq!(g.reply(15), message(15, &[1, connection]));
        assert_eq!(g.post_on(connection, &message(3, &[])), HV_STATUS_SUCCESS);
        g.reply(1);
        g.reply(4);
        g.no_replies();
    }
}

#[test]
fn warm_contact_and_unload_discard_stale_replies_even_when_full() {
    for unload in [false, true] {
        let g = Guest::new();
        let channel = g.opened(VMBUS_VERSION_WIN10_V5_3);
        g.synic.slot_busy.store(true, Ordering::Release);
        for _ in 0..MAX_PENDING / 2 {
            g.post(&message(3, &[]));
        }
        assert_eq!(g.bridge.bus.lock().unwrap().pending.len(), MAX_PENDING);
        assert_eq!(g.post_on(1, &contact(0x60000, 2)), HV_STATUS_INSUFFICIENT_BUFFERS);
        assert_eq!(g.post_on(4, &contact(VMBUS_VERSION_WIN10_V5_3, 0)), HV_STATUS_INVALID_PARAMETER);
        assert!(channel.is_open());
        assert_eq!(g.bridge.bus.lock().unwrap().pending.len(), MAX_PENDING);
        if unload {
            g.post(&message(16, &[]));
        } else {
            g.post(&contact(VMBUS_VERSION_WIN10, 0));
        }
        assert!(!channel.is_open());
        assert_eq!(g.bridge.bus.lock().unwrap().pending.len(), 1);
        g.no_replies();
        g.eom();
        if unload {
            assert_eq!(g.reply(17), message(17, &[]));
            assert_eq!(g.post_on(1, &message(3, &[])), HV_STATUS_INVALID_CONNECTION_ID);
        } else {
            assert_eq!(g.reply(15), message(15, &[1, 1]));
            g.post(&message(3, &[]));
            g.reply(1);
            g.reply(4);
        }
        g.no_replies();
    }
}

#[test]
fn eom_retries_busy_slot_in_fifo_order_and_bounds_outstanding_replies() {
    let g = Guest::new();
    assert_eq!(g.bridge.register_device(Arc::new(Device::default())), Ok(2));
    g.synic.single_slot.store(true, Ordering::Release);
    g.post(&contact(0x50003, 2));
    g.reply(15);
    g.post(&message(3, &[]));
    g.no_replies();
    g.bridge.on_synic_msr(SynicMsrUpdate { msr: HV_X64_MSR_SINT0, ..Default::default() });
    g.no_replies();
    for id in 1..=2 {
        g.eom();
        assert_eq!(le32(&g.reply(1), 184), id);
        g.no_replies();
    }
    g.eom();
    g.reply(4);
    for _ in 0..85 {
        g.post(&message(3, &[]));
    }
    assert_eq!(g.post_on(1, &message(3, &[])), HV_STATUS_INSUFFICIENT_BUFFERS);
    assert_eq!(g.bridge.bus.lock().unwrap().pending.len(), 255);
    g.synic.single_slot.store(false, Ordering::Release);
    g.eom();
    for _ in 0..85 {
        assert_eq!(le32(&g.reply(1), 184), 1);
        assert_eq!(le32(&g.reply(1), 184), 2);
        g.reply(4);
    }
    g.no_replies();
}

// Exercise the same guest sequence against the one-slot mock and the real
// KVM SIMP implementation with just its VM ioctls replaced.
#[cfg(target_os = "linux")]
pub(crate) fn check_resampled_offers(
    mem: Arc<GuestMemory>,
    synic: Arc<dyn SynicBackend>,
    irqfd: RawFd,
    mut consume: impl FnMut(bool) -> Vec<u8>,
) {
    use crate::os::{EventPoller, PollEvent};
    use std::time::Duration;

    let resamplefd = synic.eom_resample_fds().into_iter().find(|&(vp, _)| vp == 1).unwrap().1;
    let bridge = VmbusBridge::new(mem.clone(), synic, 7, 0, 0).unwrap();
    for id in 1..=3 {
        assert_eq!(bridge.register_device(Arc::new(Device::default())), Ok(id));
    }
    bridge.start_workers().unwrap();
    let poller = EventPoller::new().unwrap();
    poller.register(irqfd, 1, true, false).unwrap();
    let post = |msg: &[u8]| {
        let mut data = message(4, &[1, msg.len() as u32]);
        data.extend(msg);
        mem.write_bytes(0x5000, &data).unwrap();
        let call = HypercallInfo {
            input: u64::from(HVCALL_POST_MESSAGE),
            params: [0x5000, 0],
            ..Default::default()
        };
        assert_eq!(bridge.on_hypercall(call), u64::from(HV_STATUS_SUCCESS));
    };
    let mut receive = |remaining: usize| {
        let mut events = [PollEvent::default()];
        assert_eq!(poller.wait(&mut events, Some(Duration::from_secs(2))).unwrap(), 1);
        let mut count = [0; 8];
        // SAFETY: the backend owns the irqfd and count holds eight bytes.
        assert_eq!(unsafe { libc::read(irqfd, count.as_mut_ptr().cast(), 8) }, 8);
        assert_eq!(u64::from_ne_bytes(count), 1);
        // Wait until the producer has also tried the next message and set PENDING.
        let bus = bridge.bus.lock().unwrap();
        assert_eq!(bus.pending.len(), remaining);
        let reply = consume(remaining != 0);
        drop(bus);
        if remaining != 0 {
            let eom = 1u64.to_ne_bytes();
            // SAFETY: simulate KVM acknowledging SINT 2 via its live resamplefd.
            assert_eq!(unsafe { libc::write(resamplefd, eom.as_ptr().cast(), 8) }, 8);
        }
        reply
    };

    post(&contact(0x50003, 2));
    assert_eq!(receive(0), message(15, &[1, 4]));
    post(&message(3, &[]));
    for id in 1..=3 {
        let offer = receive(4 - id);
        assert_eq!((le32(&offer, 0), le32(&offer, 184)), (1, id as u32));
    }
    assert_eq!(receive(0), message(4, &[]));
    bridge.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn resamplefd_alone_delivers_three_offers_and_terminator_into_one_slot() {
    let synic = Arc::new(Synic {
        single_slot: AtomicBool::new(true),
        message_irq: Some((synic::new_eventfd().unwrap(), synic::new_eventfd().unwrap())),
        ..Default::default()
    });
    let mem = Arc::new(GuestMemory::new_shm(0, 1 << 20).unwrap());
    let irqfd = synic.message_irq.as_ref().unwrap().0.as_raw_fd();
    check_resampled_offers(mem, synic.clone(), irqfd, |_| {
        assert!(synic.slot_busy.swap(false, Ordering::AcqRel));
        let mut replies = synic.replies.lock().unwrap();
        assert_eq!(replies.len(), 1);
        replies.pop_front().unwrap()
    });
}

#[test]
fn signal_fallback_rescind_release_reset_and_unload() {
    let g = Guest::new();
    g.bridge.start_workers().unwrap();
    g.bridge.start_workers().unwrap();
    for close in [2, 13, 16, 0] {
        let handle = g.opened(0x50001);
        assert!(g.synic.eventfd.lock().unwrap().is_none());
        assert_eq!(g.hypercall(0x1005d, (17 << 32) | 1), 0);
        g.mem.write_u64_le(SIGNAL, 1).unwrap();
        assert_eq!(g.hypercall(0x5d, SIGNAL), 0);
        assert_eq!(g.hypercall(0x1005d, (2048 << 32) | 1), HV_STATUS_INVALID_PARAMETER);
        assert_eq!(g.hypercall(0x1005d, 2), HV_STATUS_INVALID_CONNECTION_ID);
        match close {
            0 => g.bridge.reset(),
            16 => {
                g.post(&message(16, &[]));
                g.reply(17);
            }
            _ => g.post(&message(close, &[1])),
        }
        assert!(!handle.is_open());
        assert_eq!(g.hypercall(0x1005d, 1), HV_STATUS_INVALID_CONNECTION_ID);
        assert!(g.bridge.bus.lock().unwrap().gpadls.get(1, HANDLE).is_none());
    }
    assert_eq!(*g.device.notifications.lock().unwrap(), 8);
    assert_eq!(*g.device.closes.lock().unwrap(), 4);
    g.bridge.shutdown();
    g.bridge.shutdown();
    assert!(g.bridge.bus.lock().unwrap().worker.is_none());
}

/// The guest of the next boot knows nothing of the last one. It negotiates again, on another
/// connection if it is another system, and uses the same handles for new pages.
#[test]
fn a_restarted_guest_negotiates_from_scratch() {
    let g = Guest::new();
    let mut channel = g.opened(VMBUS_VERSION_WIN10_V5_3);
    for boot in 0..2 {
        // An offer the old guest never took must not reach the new one.
        g.synic.slot_busy.store(true, Ordering::Release);
        g.post(&message(3, &[]));
        assert!(!g.bridge.bus.lock().unwrap().pending.is_empty());
        g.bridge.reset();
        g.synic.slot_busy.store(false, Ordering::Release);
        g.eom();
        g.no_replies();
        assert!(!channel.is_open());
        for connection in [1, 4] {
            assert_eq!(g.post_on(connection, &message(3, &[])), HV_STATUS_INVALID_CONNECTION_ID);
        }

        // As Windows asks, see windows_negotiates_on_connection_1_without_a_sint.
        g.post(&contact(VMBUS_VERSION_WIN10_V5_3, 0));
        assert_eq!(g.reply(15), message(15, &[1, 1]));
        g.post(&message(3, &[]));
        g.reply(1);
        g.reply(4);
        g.post(&open(3, 0));
        assert_ne!(le32(&g.reply(6), 16), 0, "boot {boot}: the old GPADL survived");
        g.establish();
        g.post(&open(3, 0));
        assert_eq!(g.reply(6), message(6, &[1, 99, 0]));
        channel = g.device.handle.lock().unwrap().clone().unwrap();
        assert!(channel.is_open());
    }
}
