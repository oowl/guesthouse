// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process Ethernet frame bridge (`NetHelperFrameBridge`) connecting a
//! sandboxed `virtio-net-pci` device inside `guesthouse-vmm` to an isolated
//! `BoundNetHelper` process over an anonymous 1-queue SHM ring pair.
//!
//! Performs zero `smoltcp` initialization, zero host `AF_INET`/`AF_INET6` sockets,
//! and zero `/etc/resolv.conf` reads inside the caller process; once [`NetHelperFrameBridge::connect`]
//! completes, the VMM can enter strict `(deny default)` Seatbelt while exchanging raw
//! Ethernet frames over queue 0 TX/RX SHM rings with doorbells and an IRQ pipe.

use super::helper_client::{NetHelperClient, spawn_irq_thread};
use super::helper_proto::NET_HELLO_F_TCP_TX_CSUM;
use super::init_net_shm;
use super::ring::{MAX_ACCEPT_FRAME_LEN, align_arena_len, alloc_arena_slot};
use crate::shm::{
    PipePair, ShmRegion, kick_doorbell_fd, set_cloexec, set_nonblock, shm_read_bytes, shm_write_bytes,
};
use crate::{ClockOffsetHandler, HostCallbacks, NetConfig, RaiseMsixHandler};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_MSIX_NET_RX_BASE, KOSM_BUS_MSIX_NET_TX_BASE, KOSM_NET_DESC_F_WRAPPED, KOSM_NET_MIN_FRAME_LEN,
    KOSM_NET_RING_CTRL_OFF, KOSM_NET_RING_DESC_OFF, KOSM_NET_RING_ENTRIES, KosmNetDesc,
    dekker_clear_sleeping, dekker_mark_sleeping, irq_arm, net_rx_ring_offset, net_tx_ring_offset,
};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const RESET_SYNC_TIMEOUT: Duration = Duration::from_millis(500);

struct TxProducerState {
    arena_head: u32,
}

/// What became of a frame given to [`NetHelperFrameBridge::push_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramePush {
    Sent,
    /// The helper has not caught up. It wakes the caller once there is room again.
    Full,
    /// No Ethernet frame has this length.
    Invalid,
}

/// Raw Ethernet frame bridge talking to an out-of-process `net-helper` over queue 0
/// of an anonymous 16 MiB SHM `NetRingSet`.
pub struct NetHelperFrameBridge {
    shm: Arc<ShmRegion>,
    tx_ring_off: usize,
    tx_ctrl_off: usize,
    tx_desc_base_off: usize,
    tx_arena_off: usize,
    rx_ring_off: usize,
    rx_ctrl_off: usize,
    rx_desc_base_off: usize,
    rx_arena_off: usize,
    arena_size: u32,
    tx_db_wr: OwnedFd,
    rx_db_wr: OwnedFd,
    tx_state: Mutex<TxProducerState>,
    rx_state: Mutex<()>,
    client: Mutex<Option<NetHelperClient>>,
    stop_pipe: Arc<PipePair>,
    irq_worker: Option<JoinHandle<()>>,
    /// The helper's wakes, for a caller that waits for them itself.
    wake_rd: Option<OwnedFd>,
}

impl NetHelperFrameBridge {
    /// Allocates an anonymous 1-queue SHM ring slab (`KOSM_BUS_BAR4_NET_SIZE`),
    /// connects to `helper_socket` via `HELLO` (`num_queues = 1`), and spawns the quiescent
    /// `kosm-net-irq` listener invoking `on_rx_ready` when host->guest frames arrive.
    pub fn connect(
        run_dir: &Path,
        helper_socket: &Path,
        mac: [u8; 6],
        mtu: u32,
        host_loopback: bool,
        on_rx_ready: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        let (mut bridge, irq_rd) = Self::open(run_dir, helper_socket, mac, mtu, host_loopback)?;

        let rx_vec = u32::from(KOSM_BUS_MSIX_NET_RX_BASE);
        let tx_vec = u32::from(KOSM_BUS_MSIX_NET_TX_BASE);
        let callbacks = Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
                if vec == rx_vec || vec == tx_vec {
                    on_rx_ready();
                }
            })),
            clock_offset: ClockOffsetHandler::None,
        });

        bridge.irq_worker = Some(spawn_irq_thread(irq_rd, Arc::clone(&bridge.stop_pipe), 1, callbacks)?);
        Ok(bridge)
    }

    /// [`Self::connect`] without a thread: the caller polls [`Self::wake_fd`] itself. A sandbox that
    /// holds for later threads only can then still be entered after this.
    pub fn connect_unwatched(
        run_dir: &Path,
        helper_socket: &Path,
        mac: [u8; 6],
        mtu: u32,
        host_loopback: bool,
    ) -> io::Result<Self> {
        let (mut bridge, irq_rd) = Self::open(run_dir, helper_socket, mac, mtu, host_loopback)?;
        set_cloexec(irq_rd.as_raw_fd())?;
        set_nonblock(irq_rd.as_raw_fd())?;
        bridge.wake_rd = Some(irq_rd);
        Ok(bridge)
    }

    fn open(
        run_dir: &Path,
        helper_socket: &Path,
        mac: [u8; 6],
        mtu: u32,
        host_loopback: bool,
    ) -> io::Result<(Self, OwnedFd)> {
        let cfg = NetConfig {
            mac,
            num_queues: 1,
            mtu,
            host_loopback,
            host_fwds: Vec::new(),
            guest_fwds: Vec::new(),
        };
        let init = init_net_shm(run_dir, &cfg)?;

        let (irq_rd, irq_wr) = PipePair::new()?.into_fds();
        let (tx_rd, tx_wr) = crate::shm::doorbell_fds()?;
        let (rx_rd, rx_wr) = crate::shm::doorbell_fds()?;

        let hello_fds = [init.shm.as_raw_fd(), irq_wr.as_raw_fd(), tx_rd.as_raw_fd(), rx_rd.as_raw_fd()];

        let client = NetHelperClient::connect_and_hello_with_flags(
            helper_socket,
            1,
            init.mtu,
            init.mac,
            host_loopback,
            NET_HELLO_F_TCP_TX_CSUM,
            &hello_fds,
        )?;

        // Drop VMM copies of helper-owned pipe ends so EOF propagates cleanly on teardown.
        drop(irq_wr);
        drop(tx_rd);
        drop(rx_rd);

        let hdr = init.shm.net_header();
        let tx_ring = net_tx_ring_offset(0).expect("queue 0 tx ring offset") as usize;
        let rx_ring = net_rx_ring_offset(0).expect("queue 0 rx ring offset") as usize;
        let tx_arena_off = hdr.tx_arena_off[0].load(Ordering::Relaxed) as usize;
        let rx_arena_off = hdr.rx_arena_off[0].load(Ordering::Relaxed) as usize;

        let bridge = Self {
            shm: init.shm,
            tx_ring_off: tx_ring,
            tx_ctrl_off: tx_ring + KOSM_NET_RING_CTRL_OFF as usize,
            tx_desc_base_off: tx_ring + KOSM_NET_RING_DESC_OFF as usize,
            tx_arena_off,
            rx_ring_off: rx_ring,
            rx_ctrl_off: rx_ring + KOSM_NET_RING_CTRL_OFF as usize,
            rx_desc_base_off: rx_ring + KOSM_NET_RING_DESC_OFF as usize,
            rx_arena_off,
            arena_size: init.arena_size,
            tx_db_wr: tx_wr,
            rx_db_wr: rx_wr,
            tx_state: Mutex::new(TxProducerState { arena_head: 0 }),
            rx_state: Mutex::new(()),
            client: Mutex::new(Some(client)),
            stop_pipe: Arc::new(PipePair::new()?),
            irq_worker: None,
            wake_rd: None,
        };
        Ok((bridge, irq_rd))
    }

    /// Readable when the helper wants the caller, of a bridge from [`Self::connect_unwatched`].
    pub fn wake_fd(&self) -> Option<RawFd> {
        self.wake_rd.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Takes wakes that have come, of which some may be left for the next poll: the helper must not keep
    /// the caller in here by writing on. `false` once the helper has gone, which no later wake undoes.
    pub fn take_wakes(&self) -> bool {
        let Some(fd) = &self.wake_rd else { return true };
        let mut sink = [0u8; 256];
        // SAFETY: `sink` is writable for `sink.len()` bytes and `fd` is non-blocking.
        unsafe { libc::read(fd.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) != 0 }
    }

    /// Pushes one raw Ethernet frame (14..=65,550 bytes) into queue 0 TX ring and wakes
    /// `net-helper` via TX doorbell queue 0 when needed. Returns `false` if invalid or full.
    pub fn send_frame(&self, eth_frame: &[u8]) -> bool {
        self.push_frame(eth_frame) == FramePush::Sent
    }

    /// [`Self::send_frame`] for a caller that keeps a frame there is no room for yet.
    pub fn push_frame(&self, eth_frame: &[u8]) -> FramePush {
        let len = eth_frame.len();
        if len < KOSM_NET_MIN_FRAME_LEN as usize || len > MAX_ACCEPT_FRAME_LEN {
            return FramePush::Invalid;
        }
        let Some(aligned) = align_arena_len(len) else {
            return FramePush::Invalid;
        };

        let mut tx = self.tx_state.lock().unwrap_or_else(|e| e.into_inner());
        let hdr = self.shm.ring_hdr_at(self.tx_ring_off);
        let ctrl = self.shm.net_ring_ctrl_at(self.tx_ctrl_off);
        let cap = u64::from(KOSM_NET_RING_ENTRIES);
        let mask = cap - 1;

        let (head, data_off, arena_next, wrapped) = loop {
            let head = hdr.head.load(Ordering::Relaxed);
            let tail = hdr.tail.load(Ordering::Acquire);
            if head.wrapping_sub(tail) < cap {
                let arena_tail = ctrl.arena_tail.load(Ordering::Acquire);
                if let Some((data_off, arena_next, wrapped)) =
                    alloc_arena_slot(tx.arena_head, arena_tail, self.arena_size, aligned)
                {
                    break (head, data_off, arena_next, wrapped);
                }
            }

            // Dekker check before reporting ring/arena full so helper wakes us on drain.
            dekker_mark_sleeping(&hdr.prod_sleeping);
            let tail2 = hdr.tail.load(Ordering::Acquire);
            let arena_tail2 = ctrl.arena_tail.load(Ordering::Acquire);
            if head.wrapping_sub(tail2) < cap
                && alloc_arena_slot(tx.arena_head, arena_tail2, self.arena_size, aligned).is_some()
            {
                dekker_clear_sleeping(&hdr.prod_sleeping);
                continue;
            }
            hdr.prod_full.fetch_add(1, Ordering::Relaxed);
            return FramePush::Full;
        };

        let Some(dst_ptr) = self.shm.ptr_at(self.tx_arena_off + data_off as usize, len) else {
            return FramePush::Invalid;
        };
        // SAFETY: `dst_ptr` lies inside our producer-owned unoccupied arena span before `head`
        // is published with `Release` ordering.
        unsafe { shm_write_bytes(dst_ptr, eth_frame) };

        let desc = KosmNetDesc {
            data_off,
            data_len: len as u32,
            arena_next,
            flags: if wrapped { KOSM_NET_DESC_F_WRAPPED } else { 0 },
            ..Default::default()
        };
        let slot = (head & mask) as usize;
        let desc_off = self.tx_desc_base_off + slot * size_of::<KosmNetDesc>();
        let Some(desc_ptr) = self.shm.ptr_at(desc_off, size_of::<KosmNetDesc>()) else {
            return FramePush::Invalid;
        };
        // SAFETY: `desc_ptr` is 8-byte aligned within mapped SHM; we own `slot` before `head` release.
        unsafe { std::ptr::write_volatile(desc_ptr.cast::<KosmNetDesc>(), desc) };

        tx.arena_head = arena_next;
        hdr.head.store(head.wrapping_add(1), Ordering::Release);
        fence(Ordering::SeqCst);
        if hdr.cons_sleeping.load(Ordering::Acquire) != 0 {
            kick_doorbell_fd(self.tx_db_wr.as_raw_fd());
        }
        FramePush::Sent
    }

    /// Re-arms coalesced RX and TX-drain IRQ notifications (`KOSM_IRQ_ARMED` + `SeqCst` fence)
    /// before checking [`Self::has_rx_frames`] and waiting for another interrupt.
    #[inline]
    pub fn arm_rx_irq(&self) {
        irq_arm(&self.shm.ring_hdr_at(self.rx_ring_off).irq_state);
        irq_arm(&self.shm.ring_hdr_at(self.tx_ring_off).irq_state);
    }

    /// Returns `true` if queue 0 RX ring currently has at least one unread frame from `net-helper`.
    #[inline]
    pub fn has_rx_frames(&self) -> bool {
        let hdr = self.shm.ring_hdr_at(self.rx_ring_off);
        hdr.head.load(Ordering::Acquire) != hdr.tail.load(Ordering::Relaxed)
    }

    /// Pops the next raw Ethernet frame from queue 0 RX ring into `dst` (updating consumer
    /// cursors with `Release` ordering and kicking the RX replenish doorbell when needed). `false`
    /// also after a whole ring of descriptors without a frame, so ask [`Self::has_rx_frames`] before a wait.
    pub fn recv_frame(&self, dst: &mut Vec<u8>) -> bool {
        let _rx_guard = self.rx_state.lock().unwrap_or_else(|e| e.into_inner());
        let hdr = self.shm.ring_hdr_at(self.rx_ring_off);
        let ctrl = self.shm.net_ring_ctrl_at(self.rx_ctrl_off);
        let cap = u64::from(KOSM_NET_RING_ENTRIES);
        let mask = cap - 1;

        // The helper may write on while its descriptors are left out, and the caller has to be able to stop.
        for _ in 0..cap {
            let tail = hdr.tail.load(Ordering::Relaxed);
            let head = hdr.head.load(Ordering::Acquire);
            if head == tail {
                return false;
            }
            if head.wrapping_sub(tail) > cap {
                // Helper ring desync: snap tail safely to head and wake producer if sleeping.
                hdr.tail.store(head, Ordering::Release);
                fence(Ordering::SeqCst);
                if hdr.prod_sleeping.load(Ordering::Acquire) != 0 {
                    kick_doorbell_fd(self.rx_db_wr.as_raw_fd());
                }
                return false;
            }

            let slot = (tail & mask) as usize;
            let desc_off = self.rx_desc_base_off + slot * size_of::<KosmNetDesc>();
            let Some(desc_ptr) = self.shm.ptr_at(desc_off, size_of::<KosmNetDesc>()) else {
                return false;
            };
            // SAFETY: `desc_ptr` is aligned and within mapped SHM; volatile copy avoids TOCTOU.
            let desc = unsafe { std::ptr::read_volatile(desc_ptr.cast::<KosmNetDesc>()) };

            let data_off = desc.data_off as usize;
            let data_len = desc.data_len as usize;
            let arena_size = self.arena_size as usize;
            let bounds_ok = data_len >= KOSM_NET_MIN_FRAME_LEN as usize
                && data_len <= MAX_ACCEPT_FRAME_LEN
                && data_off.checked_add(data_len).is_some_and(|end| end <= arena_size)
                && desc.arena_next < self.arena_size;

            if !bounds_ok {
                if desc.arena_next < self.arena_size {
                    ctrl.arena_tail.store(desc.arena_next, Ordering::Release);
                }
                hdr.tail.store(tail.wrapping_add(1), Ordering::Release);
                fence(Ordering::SeqCst);
                if hdr.prod_sleeping.load(Ordering::Acquire) != 0 {
                    kick_doorbell_fd(self.rx_db_wr.as_raw_fd());
                }
                continue;
            }

            let Some(src_ptr) = self.shm.ptr_at(self.rx_arena_off + data_off, data_len) else {
                hdr.tail.store(tail.wrapping_add(1), Ordering::Release);
                continue;
            };

            dst.clear();
            dst.resize(data_len, 0);
            // SAFETY: `src_ptr` covers `data_len` bytes within mapped SHM, validated above.
            unsafe { shm_read_bytes(src_ptr, dst) };

            ctrl.arena_tail.store(desc.arena_next, Ordering::Release);
            hdr.tail.store(tail.wrapping_add(1), Ordering::Release);
            fence(Ordering::SeqCst);
            if hdr.prod_sleeping.load(Ordering::Acquire) != 0 {
                kick_doorbell_fd(self.rx_db_wr.as_raw_fd());
            }
            return true;
        }
        false
    }

    /// Sends `NET_REQ_RESET` over `NetHelperClient`, waits for the helper's ring epoch bump,
    /// and drains/resets local TX and RX ring cursors cleanly.
    pub fn reset(&self) {
        let mut tx = self.tx_state.lock().unwrap_or_else(|e| e.into_inner());
        let _rx_guard = self.rx_state.lock().unwrap_or_else(|e| e.into_inner());

        let tx_hdr = self.shm.ring_hdr_at(self.tx_ring_off);
        let rx_hdr = self.shm.ring_hdr_at(self.rx_ring_off);
        let rx_ctrl = self.shm.net_ring_ctrl_at(self.rx_ctrl_off);
        let prev_tx_epoch = tx_hdr.epoch.load(Ordering::Acquire);
        let prev_rx_epoch = rx_hdr.epoch.load(Ordering::Acquire);

        let sent_ok = self
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .is_some_and(|c| c.send_reset().is_ok());

        if sent_ok {
            let deadline = Instant::now() + RESET_SYNC_TIMEOUT;
            while Instant::now() < deadline {
                let tx_done = tx_hdr.epoch.load(Ordering::Acquire) != prev_tx_epoch;
                let rx_done = rx_hdr.epoch.load(Ordering::Acquire) != prev_rx_epoch;
                if tx_done && rx_done {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
        }

        tx.arena_head = 0;
        let rx_head = rx_hdr.head.load(Ordering::Acquire);
        rx_hdr.tail.store(rx_head, Ordering::Release);
        if rx_head == 0 {
            rx_ctrl.arena_tail.store(0, Ordering::Release);
        }
        irq_arm(&rx_hdr.irq_state);
        irq_arm(&tx_hdr.irq_state);
    }
}

impl Drop for NetHelperFrameBridge {
    fn drop(&mut self) {
        self.shm.net_header().magic.store(0, Ordering::Release);
        if let Ok(mut guard) = self.client.lock() {
            guard.take();
        }
        self.stop_pipe.kick();
        if let Some(handle) = self.irq_worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::helper::{NetHelperConfig, NetHelperServer};
    use super::super::helper_test_support::TempDir;
    use super::*;

    #[test]
    fn a_helper_that_writes_on_with_nothing_but_invalid_descriptors_does_not_keep_the_reader() {
        let dir = TempDir::new("invalid-descriptors");
        let socket_path = dir.path().join("net.sock");
        let net = NetConfig { num_queues: 1, ..NetConfig::default() };
        let mac = net.mac;
        let config = NetHelperConfig { socket_path: socket_path.clone(), net, bridge_interface: None };
        // It has nothing to send, so the ring is the test's.
        let _helper = NetHelperServer::start(config).unwrap();
        let bridge =
            NetHelperFrameBridge::connect(dir.path(), &socket_path, mac, 1500, false, Arc::new(|| ()))
                .unwrap();
        let cap = u64::from(KOSM_NET_RING_ENTRIES);
        let ring = bridge.shm.ring_hdr_at(bridge.rx_ring_off);
        // Nothing has been written to the descriptors, and a frame has a length.
        let fill = || ring.head.store(ring.tail.load(Ordering::Acquire) + cap, Ordering::Release);
        fill();
        thread::scope(|scope| {
            let reader = scope.spawn(|| bridge.recv_frame(&mut Vec::new()));
            let end = Instant::now() + Duration::from_millis(200);
            while !reader.is_finished() && Instant::now() < end {
                fill();
            }
            assert!(!reader.join().unwrap());
        });
        assert_eq!(ring.tail.load(Ordering::Acquire), cap);
        assert!(bridge.has_rx_frames());
    }
}
