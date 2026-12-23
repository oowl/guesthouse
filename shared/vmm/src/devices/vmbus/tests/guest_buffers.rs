// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The guest's buffers: how they are described and what may be in them.

use super::*;

#[test]
fn smram_exclusions_apply_at_creation_and_after_mapping() {
    let g = Guest::new();
    g.connect(0x40000);
    g.mem.set_smm_dma_exclusions(true, Some((TX, 4096)));
    g.post(&header(&PFNS, 6));
    assert_ne!(le32(&g.reply(10), 16), 0);
    g.post(&header(&[0xa0, 22, 23, 24], 4));
    assert_ne!(le32(&g.reply(10), 16), 0);
    g.mem.set_smm_dma_exclusions(true, None);
    g.establish();
    g.post(&open(3, 0));
    assert_eq!(le32(&g.reply(6), 16), 0);
    let channel = g.device.handle.lock().unwrap().clone().unwrap();
    g.tx(0, &packet(6, &[], b"data", 0, 0));
    g.mem.set_smm_dma_exclusions(true, Some((PFNS[1] << 12, 4096)));
    g.mem.drain_inflight_dma();
    assert_eq!(channel.try_recv_packet(), Err(VmmError::Denied));
    assert_eq!(g.mem.read_u32_le(TX + 4), Some(0));
    g.mem.set_smm_dma_exclusions(true, Some((PFNS[4] << 12, 4096)));
    assert_eq!(channel.send_completion(b"x", 99), Err(VmmError::Denied));
    assert_eq!(g.mem.read_u32_le(RX), Some(0));
    assert!(channel.try_recv_packet().unwrap().is_some());
    g.mem.set_smm_dma_exclusions(true, Some((RX, 4096)));
    assert!(!channel.can_send(1));
    assert_eq!(channel.send_completion(b"x", 99), Err(VmmError::Denied));
    g.mem.set_smm_dma_exclusions(false, None);
    assert!(channel.send_completion(b"x", 99).unwrap());
}

#[test]
fn aliased_gpadl_payload_and_control_accesses_preserve_whole_words() {
    let mem = Arc::new(GuestMemory::new_shm(0, 1 << 20).unwrap());
    let mut lists = Gpadls::default();
    assert!(lists.header(&mem, &header(&PFNS, PFNS.len())).unwrap());
    let mut alias = header(&[PFNS[4]], 1);
    alias[12..16].copy_from_slice(&(HANDLE + 1).to_le_bytes());
    assert!(lists.header(&mem, &alias).unwrap());
    let data = lists.get(1, HANDLE).unwrap();
    let control = lists.get(1, HANDLE + 1).unwrap();
    let offset = 4 * gpadl::PAGE;
    data.write_at(offset, &[0xaa; 4]).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for _ in 0..4096 {
                control.store(0, 0x5555_5555).unwrap();
                assert!(matches!(control.load(0).unwrap(), 0x5555_5555 | 0xaaaa_aaaa));
            }
        });
        start.wait();
        for _ in 0..4096 {
            data.write_at(offset, &[0xaa; 4]).unwrap();
            let mut word = [0; 4];
            data.read_at(offset, &mut word).unwrap();
            assert!(word == [0x55; 4] || word == [0xaa; 4]);
            mem.write_u32_le(PFNS[4] << 12, 0xaaaa_aaaa).unwrap();
            assert!(matches!(mem.read_u32_le(PFNS[4] << 12), Some(0x5555_5555 | 0xaaaa_aaaa)));
        }
    });
}

#[test]
fn gpadl_malformed_fragments_and_multiple_ranges() {
    let g = Guest::new();
    g.connect(0x30000);
    let mut no_ranges = header(&PFNS, 6);
    no_ranges[18] = 0;
    for msg in [
        no_ranges,
        header(&[u64::MAX], 1),
        header(&[0x1_0000], 1),
        message(8, &[1, HANDLE, 0x10010, u32::MAX, 0, 4, 0]),
        message(8, &[1, HANDLE, 0x10010, 4096, 4096, 4, 0]),
        message(8, &[1, HANDLE, 0x10010, 0, 0, 4, 0]),
    ] {
        g.post(&msg);
        assert_eq!(g.reply(10), message(10, &[1, HANDLE, 1]));
    }
    g.post(&header(&PFNS, 5));
    g.no_replies();
    g.post(&message(9, &[0, HANDLE]));
    assert_ne!(le32(&g.reply(10), 16), 0);
    assert_eq!(g.post_on(1, &message(9, &[1, HANDLE, 2, 0])), HV_STATUS_INVALID_PARAMETER);

    let mut msg = message(8, &[1, HANDLE, 0x20040, 3 * 4096, 0]);
    for page in &PFNS[..3] {
        msg.extend(page.to_le_bytes());
    }
    g.post(&msg);
    g.no_replies();
    let mut body = message(9, &[0, HANDLE, 3 * 4096, 0]);
    for page in &PFNS[3..] {
        body.extend(page.to_le_bytes());
    }
    g.post(&body);
    assert_eq!(le32(&g.reply(10), 16), 0);
    for msg in [open(0, 0), open(1, 0), open(5, 0), open(u32::MAX, 0), open(3, u32::MAX)] {
        g.post(&msg);
        assert_ne!(le32(&g.reply(6), 16), 0);
    }
    g.post(&open(3, 0));
    assert_eq!(le32(&g.reply(6), 16), 0);
    g.post(&open(3, 0));
    assert_ne!(le32(&g.reply(6), 16), 0);
    g.post(&message(11, &[1, HANDLE]));
    g.reply(12);
    assert_eq!(*g.device.closes.lock().unwrap(), 1);
    assert!(!g.device.handle.lock().unwrap().as_ref().unwrap().is_open());
}

/// Windows sends each message of a list at 240 bytes. What follows the last
/// entry is whatever its buffer held before, and must not fail the list.
#[test]
fn gpadl_messages_padded_to_full_size_like_windows() {
    let pad = |mut msg: Vec<u8>| {
        msg.resize(240, 0xee);
        msg
    };
    // The whole list in the header message.
    let g = Guest::new();
    g.connect(0x30000);
    g.post(&pad(header(&PFNS, PFNS.len())));
    assert_eq!(g.reply(10), message(10, &[1, HANDLE, 0]));
    g.post(&open(3, 0));
    assert_eq!(le32(&g.reply(6), 16), 0);

    // A full header, a full body, and a last body with one entry.
    let g = Guest::new();
    g.connect(0x30000);
    let pages: Vec<u64> = PFNS.iter().copied().cycle().take(26 + 28 + 1).collect();
    g.post(&pad(header(&pages, 26)));
    g.no_replies();
    for part in [&pages[26..54], &pages[54..]] {
        let mut body = message(9, &[0, HANDLE]);
        for page in part {
            body.extend(page.to_le_bytes());
        }
        g.post(&pad(body));
    }
    assert_eq!(g.reply(10), message(10, &[1, HANDLE, 0]));
    g.no_replies();
}

#[test]
fn gpa_direct_validates_every_page_in_a_multi_page_range() {
    let g = Guest::new();
    let channel = g.opened(0x50003);
    let mut extra = Vec::new();
    for field in [0u32, 1, 200, 4090] {
        extra.extend(field.to_le_bytes());
    }
    extra.extend(33u64.to_le_bytes());
    g.tx(0, &packet(9, &extra, b"metadata", 1, 0));
    assert!(matches!(channel.try_recv_packet(), Err(VmmError::BadArgument(_))));
    extra.extend(55u64.to_le_bytes());
    g.tx(0, &packet(9, &extra, b"metadata", 1, 0));
    g.mem.set_smm_dma_exclusions(false, Some((55 << 12, 4096)));
    assert!(matches!(channel.try_recv_packet(), Err(VmmError::BadArgument(_))));
    assert_eq!(g.mem.read_u32_le(TX + 4), Some(0));
    g.mem.set_smm_dma_exclusions(false, None);
    let received = channel.try_recv_packet().unwrap().unwrap();
    assert_eq!(
        received.ranges,
        [GpaRange { base: (33 << 12) + 4090, len: 6 }, GpaRange { base: 55 << 12, len: 194 },]
    );
    assert_eq!(received.payload, b"metadata");
}
