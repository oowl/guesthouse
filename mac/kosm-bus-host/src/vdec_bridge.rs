// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Service 4 Channel 3 (`VDEC`) isolated SHM bridge (`kosm-vdec-ctl` thread).
//!
//! Owns the 4 MiB anonymous unlinked `vdec_shm_fd` (`BAR4 + 0x01a1_0000`),
//! listens on `<run_dir>/vdec.sock`, and upgrades each connected `guesthouse-vdec`
//! client by sending the 16-byte `KosmVdecShmHello` header + `SCM_RIGHTS` carrying
//! ONLY `[vdec_shm_fd, vdec_kick_rx_fd, vdec_irq_tx_fd]`.
//! Supports clean disconnect detection and crash-restart reconnection.

use crate::HostCallbacks;
use crate::os_poll::Poller;
use crate::shm::{
    Doorbell, PipePair, ShmRegion, UnixStreamListener, bump_private_epoch, drain_pipe_fd, write_wake_byte,
};
use crate::worker::ServiceWorker;
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_VDEC_SIZE, KOSM_BUS_MSIX_STREAM_VDEC, KOSM_BUS_RING_F_GUEST_TO_HOST,
    KOSM_BUS_RING_F_HOST_TO_GUEST, KOSM_BUS_RING_F_IRQ_COALESCE, KOSM_BUS_RING_MAGIC, KOSM_BUS_RING_VERSION,
    KOSM_BUS_SVC_STREAM, KOSM_IRQ_ALWAYS, KOSM_STREAM_CH_VDEC, KOSM_STREAM_RING_DATA_OFFSET,
    KOSM_STREAM_RING_ENTRY_SIZE, KOSM_STREAM_STATE_DIRECT_SHM_OFF, KOSM_STREAM_STATE_GUEST_CONN_OFF,
    KOSM_STREAM_STATE_HOST_CONN_OFF, KOSM_STREAM_VDEC_RX_DATA_SIZE, KOSM_STREAM_VDEC_RX_OFFSET,
    KOSM_STREAM_VDEC_RX_REGION_SIZE, KOSM_STREAM_VDEC_SOCK, KOSM_STREAM_VDEC_TX_DATA_SIZE,
    KOSM_STREAM_VDEC_TX_OFFSET, KOSM_STREAM_VDEC_TX_REGION_SIZE, KOSM_VDEC_SHM_MAGIC, KOSM_VDEC_SHM_NUM_FDS,
    KOSM_VDEC_SHM_VERSION, KosmRingHdr, KosmVdecShmHello, RingGeometry, doorbell_offset,
};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const TAG_STOP: usize = 1;
const TAG_LISTENER: usize = 2;
const TAG_VDEC_IRQ: usize = 3;
const TAG_CLIENT: usize = 4;
const TAG_DOORBELL: usize = 5;

struct ActiveVdecClient {
    sock: OwnedFd,
    /// Host write end of the per-client kick pipe (dropped on disconnect/reconnect so
    /// displaced clients immediately see EOF and cannot steal future doorbells).
    kick_tx: OwnedFd,
    /// Host read end of the per-client IRQ pipe (deregistered and dropped on disconnect/reconnect
    /// so displaced clients immediately get EPIPE and cannot inject MSI-X 13).
    irq_rx: Option<OwnedFd>,
}

pub struct VdecBridge {
    worker: ServiceWorker,
    shm: Arc<ShmRegion>,
    /// Immutable host-internal doorbell exposed via `kick_write_fd()`.
    /// `vdec_ctl_loop` relays wakes exclusively to the currently active client's fresh `kick_tx`.
    doorbell_pipe: Arc<Doorbell>,
    epoch: Arc<AtomicU32>,
}

impl VdecBridge {
    pub(crate) fn prepare(run_dir: &Path, callbacks: Arc<HostCallbacks>) -> io::Result<Self> {
        // SAFETY: `geteuid` is always safe to call.
        let my_uid = unsafe { libc::geteuid() };
        Self::prepare_with_expected_uid(run_dir, callbacks, my_uid)
    }

    #[cfg(test)]
    pub(crate) fn start_with_expected_uid(
        run_dir: &Path,
        callbacks: Arc<HostCallbacks>,
        expected_peer_uid: libc::uid_t,
    ) -> io::Result<Self> {
        let bridge = Self::prepare_with_expected_uid(run_dir, callbacks, expected_peer_uid)?;
        bridge.start_workers()?;
        Ok(bridge)
    }

    fn prepare_with_expected_uid(
        run_dir: &Path,
        callbacks: Arc<HostCallbacks>,
        expected_peer_uid: libc::uid_t,
    ) -> io::Result<Self> {
        let shm = Arc::new(ShmRegion::create_anonymous_unlinked(
            run_dir,
            "kosm-vdec",
            KOSM_BUS_BAR4_VDEC_SIZE as usize,
        )?);
        let doorbell_pipe = Arc::new(Doorbell::new()?);
        let epoch = Arc::new(AtomicU32::new(1));
        let stop_pipe = Arc::new(PipePair::new()?);

        // Zero only the two 512 B header regions, keeping the 3 MiB ring buffers sparse.
        shm.zero_range(KOSM_STREAM_VDEC_TX_OFFSET as usize, size_of::<KosmRingHdr>());
        shm.zero_range(KOSM_STREAM_VDEC_RX_OFFSET as usize, size_of::<KosmRingHdr>());
        init_vdec_rings(&shm);

        let listener = UnixStreamListener::bind_with_expected_uid(
            run_dir.join(KOSM_STREAM_VDEC_SOCK),
            expected_peer_uid,
        )?;

        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        kq.add_read(listener.as_raw_fd(), TAG_LISTENER)?;
        kq.add_read(doorbell_pipe.read_fd(), TAG_DOORBELL)?;

        let worker_shm = Arc::clone(&shm);
        let worker_db = Arc::clone(&doorbell_pipe);
        let worker_epoch = Arc::clone(&epoch);
        let worker_stop = Arc::clone(&stop_pipe);
        let worker = ServiceWorker::new("kosm-vdec-ctl", stop_pipe, move || {
            vdec_ctl_loop(kq, listener, worker_db, worker_epoch, worker_stop, worker_shm, callbacks);
        });

        Ok(Self { shm, doorbell_pipe, epoch, worker })
    }

    pub(crate) fn start_workers(&self) -> io::Result<()> {
        self.worker.start()
    }

    #[inline]
    pub fn shm(&self) -> &Arc<ShmRegion> {
        &self.shm
    }

    #[inline]
    pub fn shm_fd(&self) -> RawFd {
        self.shm.as_raw_fd()
    }

    /// VDEC doorbell descriptor (kicked by Doorbell Page 4 queues 6 & 7).
    #[inline]
    pub fn kick_write_fd(&self) -> RawFd {
        self.doorbell_pipe.write_fd()
    }

    #[inline]
    pub fn kick_doorbell(&self) {
        self.doorbell_pipe.kick();
    }

    pub fn reset(&self) {
        let tx = self.shm.ring_hdr_at(KOSM_STREAM_VDEC_TX_OFFSET as usize);
        let rx = self.shm.ring_hdr_at(KOSM_STREAM_VDEC_RX_OFFSET as usize);
        tx.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Release);
        rx.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Release);
        let next_epoch = bump_private_epoch(&self.epoch);
        tx.epoch.store(next_epoch, Ordering::Release);
        rx.epoch.store(next_epoch, Ordering::Release);
        self.doorbell_pipe.kick();
    }
}

impl Drop for VdecBridge {
    fn drop(&mut self) {
        let tx = self.shm.ring_hdr_at(KOSM_STREAM_VDEC_TX_OFFSET as usize);
        let rx = self.shm.ring_hdr_at(KOSM_STREAM_VDEC_RX_OFFSET as usize);
        tx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, 0, Ordering::Release);
        rx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, 0, Ordering::Release);
        tx.magic.store(0, Ordering::Release);
        rx.magic.store(0, Ordering::Release);
    }
}

fn init_vdec_rings(shm: &ShmRegion) {
    let tx_q = KOSM_STREAM_CH_VDEC * 2;
    let rx_q = KOSM_STREAM_CH_VDEC * 2 + 1;

    init_one_vdec_ring(
        shm.ring_hdr_at(KOSM_STREAM_VDEC_TX_OFFSET as usize),
        RingGeometry {
            magic: KOSM_BUS_RING_MAGIC,
            version: KOSM_BUS_RING_VERSION,
            service_id: KOSM_BUS_SVC_STREAM,
            queue_id: tx_q,
            capacity: KOSM_STREAM_VDEC_TX_DATA_SIZE,
            entry_size: KOSM_STREAM_RING_ENTRY_SIZE,
            desc_offset: 0,
            data_offset: KOSM_STREAM_RING_DATA_OFFSET,
            data_size: KOSM_STREAM_VDEC_TX_DATA_SIZE,
            flags: KOSM_BUS_RING_F_IRQ_COALESCE | KOSM_BUS_RING_F_GUEST_TO_HOST,
            msix_vector: u32::from(KOSM_BUS_MSIX_STREAM_VDEC),
            doorbell_offset: doorbell_offset(KOSM_BUS_SVC_STREAM, tx_q).expect("vdec tx doorbell offset"),
            region_size: u64::from(KOSM_STREAM_VDEC_TX_REGION_SIZE),
        },
    );

    init_one_vdec_ring(
        shm.ring_hdr_at(KOSM_STREAM_VDEC_RX_OFFSET as usize),
        RingGeometry {
            magic: KOSM_BUS_RING_MAGIC,
            version: KOSM_BUS_RING_VERSION,
            service_id: KOSM_BUS_SVC_STREAM,
            queue_id: rx_q,
            capacity: KOSM_STREAM_VDEC_RX_DATA_SIZE,
            entry_size: KOSM_STREAM_RING_ENTRY_SIZE,
            desc_offset: 0,
            data_offset: KOSM_STREAM_RING_DATA_OFFSET,
            data_size: KOSM_STREAM_VDEC_RX_DATA_SIZE,
            flags: KOSM_BUS_RING_F_IRQ_COALESCE | KOSM_BUS_RING_F_HOST_TO_GUEST,
            msix_vector: u32::from(KOSM_BUS_MSIX_STREAM_VDEC),
            doorbell_offset: doorbell_offset(KOSM_BUS_SVC_STREAM, rx_q).expect("vdec rx doorbell offset"),
            region_size: u64::from(KOSM_STREAM_VDEC_RX_REGION_SIZE),
        },
    );
}

fn init_one_vdec_ring(hdr: &KosmRingHdr, geom: RingGeometry) {
    debug_assert_eq!(geom.validate_byte_stream_in_slice(KOSM_BUS_BAR4_VDEC_SIZE), Ok(()));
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

    hdr.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, 0, Ordering::Relaxed);
    hdr.svc_state_store_u32(KOSM_STREAM_STATE_GUEST_CONN_OFF, 0, Ordering::Relaxed);
    hdr.svc_state_store_u32(KOSM_STREAM_STATE_DIRECT_SHM_OFF, 1, Ordering::Relaxed);

    hdr.publish_geometry(&geom);
}

fn set_vdec_host_conn(shm: &ShmRegion, epoch: &AtomicU32, connected: bool, callbacks: &HostCallbacks) {
    let val = u32::from(connected);
    let tx = shm.ring_hdr_at(KOSM_STREAM_VDEC_TX_OFFSET as usize);
    let rx = shm.ring_hdr_at(KOSM_STREAM_VDEC_RX_OFFSET as usize);
    tx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, val, Ordering::Release);
    rx.svc_state_store_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, val, Ordering::Release);
    let next_epoch = bump_private_epoch(epoch);
    tx.epoch.store(next_epoch, Ordering::Release);
    rx.epoch.store(next_epoch, Ordering::Release);
    callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_STREAM_VDEC));
}

fn teardown_active_client(kq: &Poller, active_client: &mut Option<ActiveVdecClient>) -> bool {
    if let Some(old) = active_client.take() {
        kq.delete_read(old.sock.as_raw_fd());
        if let Some(ref irq_rx) = old.irq_rx {
            kq.delete_read(irq_rx.as_raw_fd());
        }
        // Dropping `old` closes `sock`, `kick_tx` (EOF on old client's kick_rx),
        // and `irq_rx` (EPIPE on old client's irq_tx).
        drop(old);
        true
    } else {
        false
    }
}

/// Sends the 16-byte `KosmVdecShmHello` payload with `SCM_RIGHTS` carrying ONLY
/// `[vdec_shm_fd, vdec_kick_rx_fd, vdec_irq_tx_fd]`.
fn send_vdec_hello(sock_fd: RawFd, fds: [RawFd; KOSM_VDEC_SHM_NUM_FDS]) -> io::Result<()> {
    let hello = KosmVdecShmHello {
        magic: KOSM_VDEC_SHM_MAGIC,
        version: KOSM_VDEC_SHM_VERSION,
        slice_size: KOSM_BUS_BAR4_VDEC_SIZE,
    };

    let mut iov = libc::iovec {
        iov_base: (&hello as *const KosmVdecShmHello).cast_mut().cast(),
        iov_len: size_of::<KosmVdecShmHello>(),
    };

    let fd_bytes = (fds.len() * size_of::<libc::c_int>()) as libc::c_uint;
    // SAFETY: `CMSG_SPACE` and `CMSG_LEN` are pure arithmetic helpers.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    // SAFETY: pure length computation for `fd_bytes`.
    let cmsg_len = unsafe { libc::CMSG_LEN(fd_bytes) } as libc::socklen_t;

    #[repr(C, align(8))]
    struct CmsgBuf([u8; 64]);
    assert!(cmsg_space <= size_of::<CmsgBuf>());
    let mut ctrl = CmsgBuf([0u8; 64]);

    // SAFETY: zero-initializing `msghdr` before populating valid pointers/lengths.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    // SAFETY: `msg_control` is 8-byte aligned and at least `CMSG_SPACE(fd_bytes)` bytes long.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    if cmsg.is_null() {
        return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
    }
    // SAFETY: `cmsg` points into `ctrl.0` with sufficient aligned storage for 3 `c_int` FDs.
    unsafe {
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = cmsg_len as _;
        let data = libc::CMSG_DATA(cmsg);
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), data, fd_bytes as usize);
    }

    loop {
        // SAFETY: `msg` references live `hello` and `ctrl` buffers on the stack.
        let n = unsafe { libc::sendmsg(sock_fd, &msg, crate::shm::SEND_FLAGS) };
        if n == size_of::<KosmVdecShmHello>() as isize {
            return Ok(());
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short sendmsg while sending kosm_vdec_shm_hello",
        ));
    }
}

fn check_client_disconnected(fd: RawFd) -> bool {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `buf` is writable for `buf.len()` bytes; `fd` is non-blocking.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            // Drain any stray bytes on the control socket without disconnecting.
            continue;
        }
        if n == 0 {
            return true;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return false,
            _ => return true,
        }
    }
}

fn vdec_ctl_loop(
    kq: Poller,
    listener: UnixStreamListener,
    doorbell_pipe: Arc<Doorbell>,
    epoch: Arc<AtomicU32>,
    stop_pipe: Arc<PipePair>,
    shm: Arc<ShmRegion>,
    callbacks: Arc<HostCallbacks>,
) {
    let mut events = [crate::os_poll::Event::default(); 8];
    let mut active_client: Option<ActiveVdecClient> = None;
    let rx_hdr = shm.ring_hdr_at(KOSM_STREAM_VDEC_RX_OFFSET as usize);
    let mut cons_irqs = 0u64;

    while let Ok(n) = kq.wait(&mut events, None) {
        let mut should_stop = false;
        let mut irq_ready = false;
        let mut doorbell_ready = false;

        for ev in &events[..n] {
            match ev.tag {
                TAG_STOP => {
                    stop_pipe.drain();
                    should_stop = true;
                }
                TAG_DOORBELL => {
                    if doorbell_pipe.drain() {
                        doorbell_ready = true;
                    }
                }
                TAG_VDEC_IRQ => {
                    let is_current = active_client.as_ref().is_some_and(|c| {
                        c.irq_rx.as_ref().is_some_and(|fd| fd.as_raw_fd() as libc::uintptr_t == ev.ident)
                    });
                    if is_current && let Some(ref mut client) = active_client {
                        let fd = client.irq_rx.as_ref().expect("checked").as_raw_fd();
                        let (any, eof) = drain_pipe_fd(fd);
                        if any {
                            irq_ready = true;
                        }
                        if eof || ev.eof {
                            kq.delete_read(fd);
                            client.irq_rx = None;
                        }
                    }
                }
                TAG_LISTENER => {
                    while let Ok(Some(client_fd)) = listener.accept_nonblocking() {
                        // Allocate fresh per-client kick/irq pipes before revoking any active client.
                        let (Ok(new_kick), Ok(new_irq)) = (PipePair::new(), PipePair::new()) else {
                            drop(client_fd);
                            continue;
                        };
                        let (kick_rx, kick_tx) = new_kick.into_fds();
                        let (irq_rx, irq_tx) = new_irq.into_fds();

                        if teardown_active_client(&kq, &mut active_client) {
                            set_vdec_host_conn(&shm, &epoch, false, &callbacks);
                        }

                        let fds = [shm.as_raw_fd(), kick_rx.as_raw_fd(), irq_tx.as_raw_fd()];
                        let sent = send_vdec_hello(client_fd.as_raw_fd(), fds);
                        // Drop host copies of client-owned ends immediately after SCM_RIGHTS send.
                        drop(kick_rx);
                        drop(irq_tx);

                        if sent.is_ok()
                            && kq.add_read(client_fd.as_raw_fd(), TAG_CLIENT).is_ok()
                            && kq.add_read(irq_rx.as_raw_fd(), TAG_VDEC_IRQ).is_ok()
                        {
                            active_client =
                                Some(ActiveVdecClient { sock: client_fd, kick_tx, irq_rx: Some(irq_rx) });
                            set_vdec_host_conn(&shm, &epoch, true, &callbacks);
                        } else {
                            kq.delete_read(client_fd.as_raw_fd());
                        }
                    }
                }
                TAG_CLIENT => {
                    let is_current = active_client
                        .as_ref()
                        .is_some_and(|c| c.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                    if is_current {
                        let fd = active_client.as_ref().expect("checked").sock.as_raw_fd();
                        if check_client_disconnected(fd) || ev.eof {
                            teardown_active_client(&kq, &mut active_client);
                            set_vdec_host_conn(&shm, &epoch, false, &callbacks);
                        }
                    }
                }
                _ => {}
            }
        }

        if should_stop {
            break;
        }
        if doorbell_ready && let Some(ref client) = active_client {
            write_wake_byte(client.kick_tx.as_raw_fd(), 1);
        }
        if irq_ready {
            cons_irqs = cons_irqs.wrapping_add(1);
            rx_hdr.cons_irqs.store(cons_irqs, Ordering::Relaxed);
            callbacks.raise_msix(u32::from(KOSM_BUS_MSIX_STREAM_VDEC));
        }
    }

    teardown_active_client(&kq, &mut active_client);
}
