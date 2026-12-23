// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Service 4 (`KOSM_BUS_SVC_STREAM`):
//! - Owns `<run_dir>/kosm-stream.shm` (12 MiB at `BAR4 + 0x01e1_0000`) for
//!   Ch 0 (`agent`), Ch 1 (`clipboard`), Ch 2 (`drop`), and Ch 4 (`apps`), plus
//!   `VdecBridge` for isolated Ch 3 (`vdec`, 4 MiB at `BAR4 + 0x01a1_0000`).
//! - Runs the dedicated event-driven `kosm-stream` worker thread (zero
//!   `qemu_main` involvement) bridging `<run_dir>/agent.sock`, `clip.sock`, and
//!   `apps.sock` directly into/out of BAR 4 SHM rings with Dekker wake and
//!   3-state IRQ coalescing.
//! - Monitors `<run_dir>/kosm-stream.wake` (1 byte = channel_id `0..4`) for direct
//!   SHM producers (`drop_shm`), and signals `<run_dir>/kosm-drop-space.wake` when
//!   the guest frees Ch 2 RX space (`prod_sleeping == 1`) or sends Ch 2 TX replies.

use crate::HostCallbacks;
use crate::os_poll::Poller;
use crate::shm::{
    Doorbell, PipePair, ShmRegion, UnixStreamListener, WakeFifo, bump_private_epoch, shm_read_bytes,
    shm_write_bytes,
};
use crate::vdec_bridge::VdecBridge;
use crate::worker::ServiceWorker;
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_STREAM_SIZE, KOSM_BUS_RING_F_GUEST_TO_HOST, KOSM_BUS_RING_F_HOST_TO_GUEST,
    KOSM_BUS_RING_F_IRQ_COALESCE, KOSM_BUS_RING_MAGIC, KOSM_BUS_RING_VERSION, KOSM_BUS_SVC_STREAM,
    KOSM_DROP_SPACE_WAKE_FILE, KOSM_IRQ_ALWAYS, KOSM_IRQ_ARMED, KOSM_IRQ_FIRED, KOSM_STREAM_AGENT_SOCK,
    KOSM_STREAM_APPS_SOCK, KOSM_STREAM_CH_AGENT, KOSM_STREAM_CH_APPS, KOSM_STREAM_CH_CLIPBOARD,
    KOSM_STREAM_CH_COUNT, KOSM_STREAM_CH_DROP, KOSM_STREAM_CH_VDEC, KOSM_STREAM_CLIP_SOCK,
    KOSM_STREAM_NUM_QUEUES, KOSM_STREAM_RING_DATA_OFFSET, KOSM_STREAM_RING_ENTRY_SIZE, KOSM_STREAM_SHM_FILE,
    KOSM_STREAM_STATE_DIRECT_SHM_OFF, KOSM_STREAM_STATE_GUEST_CONN_OFF, KOSM_STREAM_STATE_HOST_CONN_OFF,
    KOSM_STREAM_VDEC_RX_OFFSET, KOSM_STREAM_WAKE_FILE, KosmRingHdr, RingGeometry, STREAM_CHANNEL_LAYOUTS,
    StreamChannelLayout, dekker_clear_sleeping, dekker_mark_sleeping, dekker_try_wake, doorbell_offset,
    irq_try_fire,
};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const MAX_BURST_BYTES: usize = 1024 * 1024; // 1 MiB max burst per channel turn
const STREAM_SCRATCH_BYTES: usize = 64 * 1024; // 64 KiB atomic SHM bounce buffer

// Readiness tag space (non-overlapping ranges)
const TAG_STOP: usize = 1;
const TAG_STREAM_WAKE: usize = 2;
const TAG_LISTENER_BASE: usize = 16; // 16 + ch
const TAG_CLIENT_BASE: usize = 32; // 32 + ch
const TAG_DB_BASE: usize = 64; // 64 + queue_id

struct BridgedChannel {
    ch: u32,
    layout: StreamChannelLayout,
    listener: UnixStreamListener,
    client: Option<OwnedFd>,
    read_paused: bool,
    write_armed: bool,
    // Host-private authoritative cursors and counters (never reloaded from BAR 4 SHM).
    tx_tail: u64,
    rx_head: u64,
    tx_cons_batches: u64,
    tx_cons_irqs: u64,
    rx_prod_kicks: u64,
    rx_prod_full: u64,
    rx_cons_irqs: u64,
}

pub struct StreamService {
    worker: ServiceWorker,
    shm: Arc<ShmRegion>,
    vdec: VdecBridge,
    /// Per-channel host-private monotonic epoch counters (never reloaded from SHM).
    epochs: Arc<[AtomicU32; KOSM_STREAM_CH_COUNT as usize]>,
    /// Per-queue doorbell pipes for shared stream queues (`0..10`, None for VDEC queues 6..7
    /// which route to `vdec.kick_write_fd()`).
    doorbells: Arc<[Option<Doorbell>; KOSM_STREAM_NUM_QUEUES as usize]>,
}

impl StreamService {
    pub(crate) fn prepare(run_dir: &Path, callbacks: Arc<HostCallbacks>) -> io::Result<Self> {
        let shm = Arc::new(ShmRegion::create_file_backed(
            run_dir.join(KOSM_STREAM_SHM_FILE),
            KOSM_BUS_BAR4_STREAM_SIZE as usize,
        )?);
        let stream_wake = WakeFifo::create(run_dir.join(KOSM_STREAM_WAKE_FILE))?;
        let drop_space_wake = WakeFifo::create(run_dir.join(KOSM_DROP_SPACE_WAKE_FILE))?;
        let stop_pipe = Arc::new(PipePair::new()?);

        // Zero only the 512 B ring headers; leave the multi-MiB byte buffers sparse.
        for layout in &STREAM_CHANNEL_LAYOUTS {
            if layout.isolated_vdec_slice {
                continue;
            }
            shm.zero_range(layout.tx_offset as usize, size_of::<KosmRingHdr>());
            shm.zero_range(layout.rx_offset as usize, size_of::<KosmRingHdr>());
            init_stream_channel_rings(&shm, layout);
        }

        let vdec = VdecBridge::prepare(run_dir, Arc::clone(&callbacks))?;

        let mut db_arr: [Option<Doorbell>; KOSM_STREAM_NUM_QUEUES as usize] =
            [const { None }; KOSM_STREAM_NUM_QUEUES as usize];
        for layout in &STREAM_CHANNEL_LAYOUTS {
            if layout.isolated_vdec_slice {
                continue;
            }
            db_arr[layout.tx_queue as usize] = Some(Doorbell::new()?);
            db_arr[layout.rx_queue as usize] = Some(Doorbell::new()?);
        }
        let doorbells = Arc::new(db_arr);

        let bridged_specs: [(u32, &str); 3] = [
            (KOSM_STREAM_CH_AGENT, KOSM_STREAM_AGENT_SOCK),
            (KOSM_STREAM_CH_CLIPBOARD, KOSM_STREAM_CLIP_SOCK),
            (KOSM_STREAM_CH_APPS, KOSM_STREAM_APPS_SOCK),
        ];

        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        kq.add_read(stream_wake.as_raw_fd(), TAG_STREAM_WAKE)?;

        for (q, pipe_opt) in doorbells.iter().enumerate() {
            if let Some(pipe) = pipe_opt {
                kq.add_read(pipe.read_fd(), TAG_DB_BASE + q)?;
            }
        }

        let mut bridged = Vec::with_capacity(bridged_specs.len());
        for (ch, sock_name) in bridged_specs {
            let listener = UnixStreamListener::bind(run_dir.join(sock_name))?;
            kq.add_read(listener.as_raw_fd(), TAG_LISTENER_BASE + ch as usize)?;
            bridged.push(BridgedChannel {
                ch,
                layout: STREAM_CHANNEL_LAYOUTS[ch as usize],
                listener,
                client: None,
                read_paused: false,
                write_armed: false,
                tx_tail: 0,
                rx_head: 0,
                tx_cons_batches: 0,
                tx_cons_irqs: 0,
                rx_prod_kicks: 0,
                rx_prod_full: 0,
                rx_cons_irqs: 0,
            });
        }

        let epochs = Arc::new([const { AtomicU32::new(1) }; KOSM_STREAM_CH_COUNT as usize]);
        let worker_shm = Arc::clone(&shm);
        let worker_vdec_shm = Arc::clone(vdec.shm());
        let worker_epochs = Arc::clone(&epochs);
        let worker_dbs = Arc::clone(&doorbells);
        let worker_stop = Arc::clone(&stop_pipe);

        let worker = ServiceWorker::new("kosm-stream", stop_pipe, move || {
            stream_worker_loop(
                kq,
                bridged,
                stream_wake,
                drop_space_wake,
                worker_epochs,
                worker_dbs,
                worker_stop,
                worker_shm,
                worker_vdec_shm,
                callbacks,
            );
        });

        Ok(Self { shm, vdec, epochs, doorbells, worker })
    }

    pub(crate) fn start_workers(&self) -> io::Result<()> {
        self.vdec.start_workers()?;
        self.worker.start()
    }

    #[inline]
    pub fn stream_shm_fd(&self) -> RawFd {
        self.shm.as_raw_fd()
    }

    #[inline]
    pub fn vdec_shm_fd(&self) -> RawFd {
        self.vdec.shm_fd()
    }

    /// Returns the write-end FD for Service 4 doorbell `queue_id` (`0..10`).
    pub fn doorbell_write_fd(&self, queue_id: u32) -> Option<RawFd> {
        let q = queue_id as usize;
        if q >= KOSM_STREAM_NUM_QUEUES as usize {
            return None;
        }
        if queue_id == KOSM_STREAM_CH_VDEC * 2 || queue_id == KOSM_STREAM_CH_VDEC * 2 + 1 {
            return Some(self.vdec.kick_write_fd());
        }
        self.doorbells[q].as_ref().map(Doorbell::write_fd)
    }

    /// Non-blocking doorbell kick for Service 4 `queue_id` (`0..10`).
    pub fn kick_doorbell(&self, queue_id: u32) {
        let q = queue_id as usize;
        if q >= KOSM_STREAM_NUM_QUEUES as usize {
            return;
        }
        if queue_id == KOSM_STREAM_CH_VDEC * 2 || queue_id == KOSM_STREAM_CH_VDEC * 2 + 1 {
            self.vdec.kick_doorbell();
            return;
        }
        if let Some(ref pipe) = self.doorbells[q] {
            pipe.kick();
        }
    }

    pub fn reset(&self) {
        for layout in &STREAM_CHANNEL_LAYOUTS {
            if layout.isolated_vdec_slice {
                continue;
            }
            let tx = self.shm.ring_hdr_at(layout.tx_offset as usize);
            let rx = self.shm.ring_hdr_at(layout.rx_offset as usize);
            tx.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Release);
            rx.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Release);
            let next_epoch = bump_private_epoch(&self.epochs[layout.channel_id as usize]);
            tx.epoch.store(next_epoch, Ordering::Release);
            rx.epoch.store(next_epoch, Ordering::Release);
        }
        self.vdec.reset();
    }
}

impl Drop for StreamService {
    fn drop(&mut self) {
        for layout in &STREAM_CHANNEL_LAYOUTS {
            if layout.isolated_vdec_slice {
                continue;
            }
            let tx = self.shm.ring_hdr_at(layout.tx_offset as usize);
            let rx = self.shm.ring_hdr_at(layout.rx_offset as usize);
            tx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, 0, Ordering::Release);
            rx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, 0, Ordering::Release);
            tx.magic.store(0, Ordering::Release);
            rx.magic.store(0, Ordering::Release);
        }
    }
}

fn init_stream_channel_rings(shm: &ShmRegion, layout: &StreamChannelLayout) {
    let is_drop = layout.channel_id == KOSM_STREAM_CH_DROP;
    let direct_shm = u32::from(is_drop);
    // Ch 2 (`drop`) has no persistent Unix socket client; `guest_files.rs` maps BAR 4
    // on demand, so `host_connected` stays 1 for the lifetime of the stream service.
    let initial_host_conn = u32::from(is_drop);

    init_one_stream_ring(
        shm.ring_hdr_at(layout.tx_offset as usize),
        RingGeometry {
            magic: KOSM_BUS_RING_MAGIC,
            version: KOSM_BUS_RING_VERSION,
            service_id: KOSM_BUS_SVC_STREAM,
            queue_id: layout.tx_queue,
            capacity: layout.tx_data_size,
            entry_size: KOSM_STREAM_RING_ENTRY_SIZE,
            desc_offset: 0,
            data_offset: KOSM_STREAM_RING_DATA_OFFSET,
            data_size: layout.tx_data_size,
            flags: KOSM_BUS_RING_F_IRQ_COALESCE | KOSM_BUS_RING_F_GUEST_TO_HOST,
            msix_vector: u32::from(layout.msix_vector),
            doorbell_offset: doorbell_offset(KOSM_BUS_SVC_STREAM, layout.tx_queue)
                .expect("stream tx doorbell offset"),
            region_size: u64::from(layout.tx_region_size),
        },
        initial_host_conn,
        direct_shm,
    );

    init_one_stream_ring(
        shm.ring_hdr_at(layout.rx_offset as usize),
        RingGeometry {
            magic: KOSM_BUS_RING_MAGIC,
            version: KOSM_BUS_RING_VERSION,
            service_id: KOSM_BUS_SVC_STREAM,
            queue_id: layout.rx_queue,
            capacity: layout.rx_data_size,
            entry_size: KOSM_STREAM_RING_ENTRY_SIZE,
            desc_offset: 0,
            data_offset: KOSM_STREAM_RING_DATA_OFFSET,
            data_size: layout.rx_data_size,
            flags: KOSM_BUS_RING_F_IRQ_COALESCE | KOSM_BUS_RING_F_HOST_TO_GUEST,
            msix_vector: u32::from(layout.msix_vector),
            doorbell_offset: doorbell_offset(KOSM_BUS_SVC_STREAM, layout.rx_queue)
                .expect("stream rx doorbell offset"),
            region_size: u64::from(layout.rx_region_size),
        },
        initial_host_conn,
        direct_shm,
    );
}

fn init_one_stream_ring(hdr: &KosmRingHdr, geom: RingGeometry, initial_host_conn: u32, direct_shm: u32) {
    debug_assert_eq!(geom.validate_byte_stream_in_slice(KOSM_BUS_BAR4_STREAM_SIZE), Ok(()));
    hdr.head.store(0, Ordering::Relaxed);
    hdr.prod_sleeping.store(0, Ordering::Relaxed);
    hdr.prod_epoch.store(0, Ordering::Relaxed);
    hdr.prod_kicks.store(0, Ordering::Relaxed);
    hdr.prod_full.store(0, Ordering::Relaxed);

    hdr.tail.store(0, Ordering::Relaxed);
    hdr.cons_sleeping.store(1, Ordering::Relaxed);
    hdr.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Relaxed);
    hdr.epoch.store(1, Ordering::Relaxed);
    hdr.cons_flags.store(0, Ordering::Relaxed);
    hdr.cons_irqs.store(0, Ordering::Relaxed);
    hdr.cons_batches.store(0, Ordering::Relaxed);

    hdr.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, initial_host_conn, Ordering::Relaxed);
    hdr.svc_state_store_u32(KOSM_STREAM_STATE_GUEST_CONN_OFF, 0, Ordering::Relaxed);
    hdr.svc_state_store_u32(KOSM_STREAM_STATE_DIRECT_SHM_OFF, direct_shm, Ordering::Relaxed);

    hdr.publish_geometry(&geom);
}

#[allow(clippy::too_many_arguments)]
fn stream_worker_loop(
    kq: Poller,
    mut bridged: Vec<BridgedChannel>,
    stream_wake: WakeFifo,
    drop_space_wake: WakeFifo,
    epochs: Arc<[AtomicU32; KOSM_STREAM_CH_COUNT as usize]>,
    doorbells: Arc<[Option<Doorbell>; KOSM_STREAM_NUM_QUEUES as usize]>,
    stop_pipe: Arc<PipePair>,
    shm: Arc<ShmRegion>,
    vdec_shm: Arc<ShmRegion>,
    callbacks: Arc<HostCallbacks>,
) {
    let mut events = [crate::os_poll::Event::default(); 32];
    let mut scratch = vec![0u8; STREAM_SCRATCH_BYTES];
    let mut wake_cons_irqs = [0u64; KOSM_STREAM_CH_COUNT as usize];

    while let Ok(n) = kq.wait(&mut events, None) {
        let mut should_stop = false;

        for ev in &events[..n] {
            let tag = ev.tag;
            if tag == TAG_STOP {
                stop_pipe.drain();
                should_stop = true;
                break;
            }
            if tag == TAG_STREAM_WAKE {
                handle_stream_wake(&stream_wake, &shm, &vdec_shm, &mut wake_cons_irqs, &callbacks);
                continue;
            }
            if (TAG_LISTENER_BASE..TAG_CLIENT_BASE).contains(&tag) {
                let ch = (tag - TAG_LISTENER_BASE) as u32;
                if let Some(bc) = bridged.iter_mut().find(|b| b.ch == ch) {
                    accept_bridged_clients(&kq, bc, &epochs, &shm, &mut scratch, &callbacks);
                }
                continue;
            }
            if (TAG_CLIENT_BASE..TAG_DB_BASE).contains(&tag) {
                let ch = (tag - TAG_CLIENT_BASE) as u32;
                if let Some(bc) = bridged.iter_mut().find(|b| b.ch == ch) {
                    let is_current =
                        bc.client.as_ref().is_some_and(|c| c.as_raw_fd() as libc::uintptr_t == ev.ident);
                    if !is_current {
                        continue;
                    }
                    if !ev.writable {
                        pump_rx(&kq, bc, &epochs, &shm, &mut scratch, &callbacks);
                    } else {
                        pump_tx(&kq, bc, &epochs, &shm, &mut scratch, &callbacks);
                    }
                }
                continue;
            }
            if tag >= TAG_DB_BASE && tag < TAG_DB_BASE + KOSM_STREAM_NUM_QUEUES as usize {
                let q = (tag - TAG_DB_BASE) as u32;
                if let Some(ref pipe) = doorbells[q as usize] {
                    pipe.drain();
                }
                handle_stream_doorbell(
                    &kq,
                    q,
                    &mut bridged,
                    &epochs,
                    &drop_space_wake,
                    &shm,
                    &mut scratch,
                    &callbacks,
                );
            }
        }

        if should_stop {
            break;
        }
    }

    for bc in &mut bridged {
        if let Some(fd) = bc.client.take() {
            kq.delete_read(fd.as_raw_fd());
            if bc.write_armed {
                kq.delete_write(fd.as_raw_fd());
                bc.write_armed = false;
            }
            drop(fd);
        }
    }
}

fn handle_stream_wake(
    wake_fifo: &WakeFifo,
    shm: &ShmRegion,
    vdec_shm: &ShmRegion,
    wake_cons_irqs: &mut [u64; KOSM_STREAM_CH_COUNT as usize],
    callbacks: &HostCallbacks,
) {
    let mut ch_mask = 0u8;
    let mut buf = [0u8; 64];
    loop {
        let n = wake_fifo.read_some(&mut buf);
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if u32::from(b) < KOSM_STREAM_CH_COUNT {
                ch_mask |= 1u8 << b;
            }
        }
    }

    for ch in 0..KOSM_STREAM_CH_COUNT {
        if (ch_mask & (1u8 << ch)) == 0 {
            continue;
        }
        let layout = &STREAM_CHANNEL_LAYOUTS[ch as usize];
        let rx_hdr = if layout.isolated_vdec_slice {
            vdec_shm.ring_hdr_at(KOSM_STREAM_VDEC_RX_OFFSET as usize)
        } else {
            shm.ring_hdr_at(layout.rx_offset as usize)
        };
        // Complete ARMED -> FIRED if the direct-SHM producer did not already perform the CAS.
        // When `guest_files.rs` already won the ARMED -> FIRED CAS before writing the wake
        // byte, `irq_state` is already FIRED and we still raise the channel's MSI-X vector.
        let _ = rx_hdr.irq_state.compare_exchange(
            KOSM_IRQ_ARMED,
            KOSM_IRQ_FIRED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        wake_cons_irqs[ch as usize] = wake_cons_irqs[ch as usize].wrapping_add(1);
        rx_hdr.cons_irqs.store(wake_cons_irqs[ch as usize], Ordering::Relaxed);
        callbacks.raise_msix(u32::from(layout.msix_vector));
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_stream_doorbell(
    kq: &Poller,
    queue_id: u32,
    bridged: &mut [BridgedChannel],
    epochs: &[AtomicU32; KOSM_STREAM_CH_COUNT as usize],
    drop_space_wake: &WakeFifo,
    shm: &ShmRegion,
    scratch: &mut [u8],
    callbacks: &HostCallbacks,
) {
    let ch = queue_id / 2;
    let is_rx = (queue_id & 1) == 1;

    if ch == KOSM_STREAM_CH_DROP {
        let layout = &STREAM_CHANNEL_LAYOUTS[KOSM_STREAM_CH_DROP as usize];
        if is_rx {
            let rx_hdr = shm.ring_hdr_at(layout.rx_offset as usize);
            if dekker_try_wake(&rx_hdr.prod_sleeping) {
                drop_space_wake.write_byte(queue_id as u8);
            }
        } else {
            let tx_hdr = shm.ring_hdr_at(layout.tx_offset as usize);
            if dekker_try_wake(&tx_hdr.cons_sleeping) {
                drop_space_wake.write_byte(queue_id as u8);
            }
        }
        return;
    }

    if let Some(bc) = bridged.iter_mut().find(|b| b.ch == ch) {
        if is_rx {
            // Guest drained RX ring bytes -> resume socket reads if paused on ring-full.
            if let Some(ref client) = bc.client {
                if bc.read_paused {
                    bc.read_paused = false;
                    let rx_hdr = shm.ring_hdr_at(bc.layout.rx_offset as usize);
                    dekker_clear_sleeping(&rx_hdr.prod_sleeping);
                    let _ = kq.add_read(client.as_raw_fd(), TAG_CLIENT_BASE + bc.ch as usize);
                }
                pump_rx(kq, bc, epochs, shm, scratch, callbacks);
            }
        } else {
            // Guest produced TX ring bytes -> drain into host Unix socket.
            pump_tx(kq, bc, epochs, shm, scratch, callbacks);
        }
    }
}

fn set_bridged_host_conn(
    shm: &ShmRegion,
    epochs: &[AtomicU32; KOSM_STREAM_CH_COUNT as usize],
    layout: &StreamChannelLayout,
    connected: bool,
    callbacks: &HostCallbacks,
) {
    let val = u32::from(connected);
    let tx = shm.ring_hdr_at(layout.tx_offset as usize);
    let rx = shm.ring_hdr_at(layout.rx_offset as usize);
    tx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, val, Ordering::Release);
    rx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, val, Ordering::Release);
    let next_epoch = bump_private_epoch(&epochs[layout.channel_id as usize]);
    tx.epoch.store(next_epoch, Ordering::Release);
    rx.epoch.store(next_epoch, Ordering::Release);
    callbacks.raise_msix(u32::from(layout.msix_vector));
}

fn disconnect_client(
    kq: &Poller,
    bc: &mut BridgedChannel,
    epochs: &[AtomicU32; KOSM_STREAM_CH_COUNT as usize],
    shm: &ShmRegion,
    callbacks: &HostCallbacks,
) {
    if let Some(old) = bc.client.take() {
        kq.delete_read(old.as_raw_fd());
        if bc.write_armed {
            kq.delete_write(old.as_raw_fd());
            bc.write_armed = false;
        }
        bc.read_paused = false;
        drop(old);
        set_bridged_host_conn(shm, epochs, &bc.layout, false, callbacks);
    }
}

fn accept_bridged_clients(
    kq: &Poller,
    bc: &mut BridgedChannel,
    epochs: &[AtomicU32; KOSM_STREAM_CH_COUNT as usize],
    shm: &ShmRegion,
    scratch: &mut [u8],
    callbacks: &HostCallbacks,
) {
    while let Ok(Some(client_fd)) = bc.listener.accept_nonblocking() {
        disconnect_client(kq, bc, epochs, shm, callbacks);
        if kq.add_read(client_fd.as_raw_fd(), TAG_CLIENT_BASE + bc.ch as usize).is_ok() {
            bc.client = Some(client_fd);
            bc.read_paused = false;
            bc.write_armed = false;
            set_bridged_host_conn(shm, epochs, &bc.layout, true, callbacks);
            // Immediately flush any guest TX bytes queued before the host client connected,
            // and pull any bytes already written by the client on connect.
            pump_tx(kq, bc, epochs, shm, scratch, callbacks);
            if bc.client.is_some() {
                pump_rx(kq, bc, epochs, shm, scratch, callbacks);
            }
        }
    }
}

/// Drains guest TX bytes from BAR 4 SHM via atomic copies into `scratch`, then writes
/// them into the connected Unix socket.
fn pump_tx(
    kq: &Poller,
    bc: &mut BridgedChannel,
    epochs: &[AtomicU32; KOSM_STREAM_CH_COUNT as usize],
    shm: &ShmRegion,
    scratch: &mut [u8],
    callbacks: &HostCallbacks,
) {
    let tx_hdr = shm.ring_hdr_at(bc.layout.tx_offset as usize);
    let Some(client_fd) = bc.client.as_ref().map(AsRawFd::as_raw_fd) else {
        dekker_mark_sleeping(&tx_hdr.cons_sleeping);
        return;
    };

    let cap = bc.layout.tx_data_size as usize;
    let mask = (cap - 1) as u64;
    let data_base_off = bc.layout.tx_offset as usize + KOSM_STREAM_RING_DATA_OFFSET as usize;
    let Some(data_base) = shm.ptr_at(data_base_off, cap) else {
        return;
    };

    let mut sent_total = 0usize;
    loop {
        dekker_clear_sleeping(&tx_hdr.cons_sleeping);
        // Use host-private TX tail cursor instead of reloading `tx_hdr.tail` from SHM.
        let tail = bc.tx_tail;
        let head = tx_hdr.head.load(Ordering::Acquire);
        let avail = head.wrapping_sub(tail);

        if avail == 0 {
            dekker_mark_sleeping(&tx_hdr.cons_sleeping);
            if tx_hdr.head.load(Ordering::Acquire) != tail {
                continue;
            }
            if bc.write_armed {
                kq.delete_write(client_fd);
                bc.write_armed = false;
            }
            break;
        }
        if avail > cap as u64 {
            // Reject out-of-bounds untrusted guest ring indices without panicking.
            dekker_mark_sleeping(&tx_hdr.cons_sleeping);
            if bc.write_armed {
                kq.delete_write(client_fd);
                bc.write_armed = false;
            }
            break;
        }

        if sent_total >= MAX_BURST_BYTES {
            // Yield to other channels while keeping TX active for the next event loop iteration.
            if !bc.write_armed && kq.add_write(client_fd, TAG_CLIENT_BASE + bc.ch as usize).is_ok() {
                bc.write_armed = true;
            }
            break;
        }

        let to_send = (avail as usize).min(scratch.len()).min(MAX_BURST_BYTES - sent_total);
        let pos = (tail & mask) as usize;
        let first = to_send.min(cap - pos);
        let second = to_send - first;

        // SAFETY: `pos + first <= cap` and `second <= cap` inside `data_base[0..cap]`.
        unsafe {
            shm_read_bytes(data_base.add(pos), &mut scratch[..first]);
            if second > 0 {
                shm_read_bytes(data_base, &mut scratch[first..to_send]);
            }
        }

        // SAFETY: `scratch[..to_send]` is private readable memory and `client_fd` is valid.
        let n = unsafe { libc::send(client_fd, scratch.as_ptr().cast(), to_send, crate::shm::SEND_FLAGS) };
        if n > 0 {
            let written = n as usize;
            bc.tx_tail = tail.wrapping_add(written as u64);
            tx_hdr.tail.store(bc.tx_tail, Ordering::Release);
            bc.tx_cons_batches = bc.tx_cons_batches.wrapping_add(1);
            tx_hdr.cons_batches.store(bc.tx_cons_batches, Ordering::Relaxed);
            sent_total += written;

            if dekker_try_wake(&tx_hdr.prod_sleeping) && irq_try_fire(&tx_hdr.irq_state) {
                bc.tx_cons_irqs = bc.tx_cons_irqs.wrapping_add(1);
                tx_hdr.cons_irqs.store(bc.tx_cons_irqs, Ordering::Relaxed);
                callbacks.raise_msix(u32::from(bc.layout.msix_vector));
            }
            continue;
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    if !bc.write_armed && kq.add_write(client_fd, TAG_CLIENT_BASE + bc.ch as usize).is_ok() {
                        bc.write_armed = true;
                    }
                    break;
                }
                _ => {
                    disconnect_client(kq, bc, epochs, shm, callbacks);
                    break;
                }
            }
        }
        // `write` returned 0: disarm EVFILT_WRITE to avoid a stuck-armed write event loop.
        if bc.write_armed {
            kq.delete_write(client_fd);
            bc.write_armed = false;
        }
        break;
    }
}

/// Reads bytes from the connected Unix socket into `scratch`, then atomically copies
/// them into the BAR 4 SHM RX ring.
fn pump_rx(
    kq: &Poller,
    bc: &mut BridgedChannel,
    epochs: &[AtomicU32; KOSM_STREAM_CH_COUNT as usize],
    shm: &ShmRegion,
    scratch: &mut [u8],
    callbacks: &HostCallbacks,
) {
    let Some(client_fd) = bc.client.as_ref().map(AsRawFd::as_raw_fd) else {
        return;
    };

    let rx_hdr = shm.ring_hdr_at(bc.layout.rx_offset as usize);
    let cap = bc.layout.rx_data_size as usize;
    let mask = (cap - 1) as u64;
    let data_base_off = bc.layout.rx_offset as usize + KOSM_STREAM_RING_DATA_OFFSET as usize;
    let Some(data_base) = shm.ptr_at(data_base_off, cap) else {
        return;
    };

    let mut recv_total = 0usize;
    let mut closed = false;

    loop {
        if recv_total >= MAX_BURST_BYTES {
            break;
        }

        dekker_clear_sleeping(&rx_hdr.prod_sleeping);
        // Use host-private RX head cursor instead of reloading `rx_hdr.head` from SHM.
        let head = bc.rx_head;
        let tail = rx_hdr.tail.load(Ordering::Acquire);
        let used = head.wrapping_sub(tail);
        if used > cap as u64 {
            // Corrupt untrusted guest tail: pause reads safely without underflowing.
            if !bc.read_paused {
                kq.disable_read(client_fd, TAG_CLIENT_BASE + bc.ch as usize);
                bc.read_paused = true;
            }
            break;
        }

        let free = cap - used as usize;
        if free == 0 {
            dekker_mark_sleeping(&rx_hdr.prod_sleeping);
            let tail2 = rx_hdr.tail.load(Ordering::Acquire);
            if head.wrapping_sub(tail2) < cap as u64 {
                continue;
            }
            bc.rx_prod_full = bc.rx_prod_full.wrapping_add(1);
            rx_hdr.prod_full.store(bc.rx_prod_full, Ordering::Relaxed);
            if !bc.read_paused {
                kq.disable_read(client_fd, TAG_CLIENT_BASE + bc.ch as usize);
                bc.read_paused = true;
            }
            break;
        }

        let to_read = free.min(scratch.len()).min(MAX_BURST_BYTES - recv_total);
        // SAFETY: `scratch[..to_read]` is private writable memory and `client_fd` is valid.
        let n = unsafe { libc::read(client_fd, scratch.as_mut_ptr().cast(), to_read) };
        if n > 0 {
            let read_bytes = n as usize;
            let pos = (head & mask) as usize;
            let first = read_bytes.min(cap - pos);
            let second = read_bytes - first;
            // SAFETY: `pos + first <= cap` and `second <= cap` inside `data_base[0..cap]`.
            unsafe {
                shm_write_bytes(data_base.add(pos), &scratch[..first]);
                if second > 0 {
                    shm_write_bytes(data_base, &scratch[first..read_bytes]);
                }
            }
            bc.rx_head = head.wrapping_add(read_bytes as u64);
            rx_hdr.head.store(bc.rx_head, Ordering::Release);
            bc.rx_prod_kicks = bc.rx_prod_kicks.wrapping_add(1);
            rx_hdr.prod_kicks.store(bc.rx_prod_kicks, Ordering::Relaxed);
            recv_total += read_bytes;
            continue;
        }
        if n == 0 {
            closed = true;
            break;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => break,
            _ => {
                closed = true;
                break;
            }
        }
    }

    if recv_total > 0 && irq_try_fire(&rx_hdr.irq_state) {
        bc.rx_cons_irqs = bc.rx_cons_irqs.wrapping_add(1);
        rx_hdr.cons_irqs.store(bc.rx_cons_irqs, Ordering::Relaxed);
        callbacks.raise_msix(u32::from(bc.layout.msix_vector));
    }

    if closed {
        disconnect_client(kq, bc, epochs, shm, callbacks);
    }
}
