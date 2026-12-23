// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! TCP transparent proxy, wire-validated DNS-over-TCP proxy, `hostfwd` TCP accept,
//! `guestfwd` Unix bridge, and zero-copy pumping.

use super::NetEngine;
use super::dns_tcp::DnsTcpFilter;
use super::smol::{ip_addr_to_smol, new_smoltcp_tcp_socket};
use super::sockets::{TcpTarget, configure_tcp_stream_fd, open_tcp_client};
use super::tags::{TAG_TCP_CONN, make_tag};
use crate::net::dhcp_dns::{GUEST_IPV4, GW_IPV4};
use crate::shm::verify_peer_uid;
use smoltcp::iface::{PollIngressSingleResult, SocketHandle, SocketSet};
use smoltcp::socket::tcp::{self, State as TcpState};
use smoltcp::wire::{IpAddress, IpEndpoint};
use std::io;
use std::mem::size_of;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// 1 MiB RX + 1 MiB TX per active TCP socket for the first 16 connections
/// (unlocks 6-10+ Gbit/s single-stream throughput over BAR 4 SHM).
const TCP_BUF_LARGE: usize = 1024 * 1024;
const TCP_BUF_MEDIUM: usize = 256 * 1024;
const TCP_BUF_SMALL: usize = 64 * 1024;
const TCP_BUF_DNS: usize = 16 * 1024;
const TCP_BUF_LARGE_THRESHOLD: usize = 16;
const TCP_BUF_MEDIUM_THRESHOLD: usize = 64;

/// Aggregate smoltcp RX+TX buffer memory budget across all active TCP connections (64 MiB).
const MAX_TOTAL_TCP_BUF_BYTES: usize = 64 * 1024 * 1024;

/// Maximum bytes pumped per connection per turn before yielding to smoltcp egress.
const TCP_PUMP_BURST: usize = 1024 * 1024;

/// Half-open / async-connect / DNS-TCP idle eviction timeout.
pub(super) const TCP_HALF_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TcpFourTuple {
    pub(super) guest_ip: IpAddr,
    pub(super) guest_port: u16,
    pub(super) remote_ip: IpAddr,
    pub(super) remote_port: u16,
}

pub(super) struct TcpConn {
    pub(super) smol_handle: SocketHandle,
    pub(super) host_fd: Option<OwnedFd>,
    tuple: TcpFourTuple,
    buf_bytes: usize,
    pub(super) connecting: bool,
    pub(super) expected_unix_uid: Option<libc::uid_t>,
    pub(super) read_armed: bool,
    pub(super) write_armed: bool,
    pub(super) host_eof: bool,
    pub(super) guest_eof: bool,
    in_ready_queue: bool,
    pub(super) dns_filter: Option<DnsTcpFilter>,
    pub(super) last_activity: Instant,
}

impl TcpConn {
    pub(super) fn needs_half_open_timer(&self, sockets: &SocketSet<'static>) -> bool {
        if self.connecting || self.dns_filter.is_some() {
            return true;
        }
        let state = sockets.get::<tcp::Socket>(self.smol_handle).state();
        matches!(state, TcpState::Listen | TcpState::SynSent | TcpState::SynReceived)
    }
}

pub(super) struct HostFwdTcpListener {
    pub(super) fd: OwnedFd,
    pub(super) guest_port: u16,
}

impl NetEngine {
    fn tcp_buffer_size(&self) -> usize {
        let active = self.tcp_conns.len();
        let remaining = MAX_TOTAL_TCP_BUF_BYTES.saturating_sub(self.tcp_buf_bytes);
        let desired = if active < TCP_BUF_LARGE_THRESHOLD {
            TCP_BUF_LARGE
        } else if active < TCP_BUF_MEDIUM_THRESHOLD {
            TCP_BUF_MEDIUM
        } else {
            TCP_BUF_SMALL
        };
        if desired * 2 <= remaining {
            desired
        } else if TCP_BUF_MEDIUM * 2 <= remaining {
            TCP_BUF_MEDIUM
        } else {
            TCP_BUF_SMALL
        }
    }

    fn has_tcp_capacity(&mut self, per_dir_buf: usize) -> bool {
        let needs = per_dir_buf * 2;
        if self.tcp_conns.len() < self.budget.max_tcp
            && self.total_nat_sockets() < self.budget.total_sockets
            && self.tcp_buf_bytes.saturating_add(needs) <= MAX_TOTAL_TCP_BUF_BYTES
        {
            return true;
        }
        self.reap_closed_tcp();
        self.reap_expired_dgrams();
        self.tcp_conns.len() < self.budget.max_tcp
            && self.total_nat_sockets() < self.budget.total_sockets
            && self.tcp_buf_bytes.saturating_add(needs) <= MAX_TOTAL_TCP_BUF_BYTES
    }

    /// Marks TCP connection `id` for O(1) pumping on this loop turn (deduplicated via flag).
    #[inline]
    pub(super) fn mark_tcp_ready(&mut self, id: usize) {
        if let Some(conn) = self.tcp_conns.get_mut(&id)
            && !conn.in_ready_queue
        {
            conn.in_ready_queue = true;
            self.ready_tcp_ids.push(id);
        }
    }

    /// Enqueues a steady-state TCP segment into `smoltcp` ingress for the single batched
    /// `iface.poll()` per drain cycle (zero per-segment `poll_ingress_single()` thrashing).
    #[inline]
    pub(super) fn enqueue_tcp_ingress(&mut self, frame: &[u8]) {
        self.dev.push_ingress(frame);
    }

    /// Flushes queued ingress plus a newly accepted SYN so a newly created `Listen` socket
    /// binds its exact 4-tuple immediately before any subsequent SYN in the same batch.
    fn feed_new_tcp_syn(&mut self, frame: &[u8]) {
        self.dev.push_ingress(frame);
        let now = self.smol_now();
        while !self.dev.ingress.is_empty() {
            if self.iface.poll_ingress_single(now, &mut self.dev, &mut self.sockets)
                == PollIngressSingleResult::None
            {
                break;
            }
        }
    }

    /// Opens a wire-validated DNS-over-TCP session; does NOT connect to the host resolver
    /// until the guest sends a valid length-prefixed DNS query.
    pub(super) fn handle_guest_dns_tcp_frame(&mut self, frame: &[u8], tcp_hdr: &[u8], tuple: TcpFourTuple) {
        if let Some(&id) = self.tcp_tuples.get(&tuple) {
            self.mark_tcp_ready(id);
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let flags = tcp_hdr[13];
        let is_syn = (flags & 0x02) != 0;
        let is_ack = (flags & 0x10) != 0;
        let is_rst = (flags & 0x04) != 0;
        if !is_syn || is_ack || is_rst {
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let Some(upstream) = self.upstream_dns_addr() else {
            self.enqueue_tcp_ingress(frame);
            return;
        };

        if !self.has_tcp_capacity(TCP_BUF_DNS) {
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let mut sock = new_smoltcp_tcp_socket(TCP_BUF_DNS);
        let listen_ip = ip_addr_to_smol(tuple.remote_ip);
        if sock.listen(IpEndpoint::new(listen_ip, tuple.remote_port)).is_err() {
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let id = self.alloc_id();
        let smol_handle = self.sockets.add(sock);
        let total_buf = TCP_BUF_DNS * 2;
        self.tcp_buf_bytes = self.tcp_buf_bytes.saturating_add(total_buf);
        self.tcp_tuples.insert(tuple, id);
        self.tcp_conns.insert(
            id,
            TcpConn {
                smol_handle,
                host_fd: None,
                tuple,
                buf_bytes: total_buf,
                connecting: false,
                expected_unix_uid: None,
                read_armed: false,
                write_armed: false,
                host_eof: false,
                guest_eof: false,
                in_ready_queue: false,
                dns_filter: Some(DnsTcpFilter::new(upstream)),
                last_activity: Instant::now(),
            },
        );
        self.stats.tcp_conns_opened.fetch_add(1, Ordering::Relaxed);
        self.mark_tcp_ready(id);

        if matches!(tuple.guest_ip, IpAddr::V4(_)) {
            self.refresh_guest_neighbor(false);
        }
        self.feed_new_tcp_syn(frame);
    }

    pub(super) fn handle_guest_tcp_frame(
        &mut self,
        frame: &[u8],
        tcp_hdr: &[u8],
        tuple: TcpFourTuple,
        target: TcpTarget,
    ) {
        if let Some(&id) = self.tcp_tuples.get(&tuple) {
            self.mark_tcp_ready(id);
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let flags = tcp_hdr[13];
        let is_syn = (flags & 0x02) != 0;
        let is_ack = (flags & 0x10) != 0;
        let is_rst = (flags & 0x04) != 0;

        if !is_syn || is_ack || is_rst {
            // Let smoltcp emit RST for stray non-SYN packets (never for RST).
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let buf_sz = self.tcp_buffer_size();
        if !self.has_tcp_capacity(buf_sz) {
            self.enqueue_tcp_ingress(frame);
            return;
        }

        // SAFETY: `geteuid` has no preconditions and never fails.
        let expected_unix_uid = matches!(target, TcpTarget::Unix(_)).then(|| unsafe { libc::geteuid() });

        let (host_fd, connecting) = match open_tcp_client(target, self.reach.interface()) {
            Ok(pair) => pair,
            Err(err) => {
                self.note_if_cut(&err);
                // Immediate connect error (ECONNREFUSED / ENOENT): feed SYN with no listener
                // so smoltcp replies immediately with TCP RST!
                self.enqueue_tcp_ingress(frame);
                return;
            }
        };

        let id = self.alloc_id();
        let tag = make_tag(TAG_TCP_CONN, id);

        let reg_res = if connecting {
            self.kq.add_write(host_fd.as_raw_fd(), tag)
        } else {
            self.kq.add_read(host_fd.as_raw_fd(), tag)
        };
        if reg_res.is_err() {
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let mut sock = new_smoltcp_tcp_socket(buf_sz);
        let listen_ip = ip_addr_to_smol(tuple.remote_ip);
        if sock.listen(IpEndpoint::new(listen_ip, tuple.remote_port)).is_err() {
            self.kq.delete_read(host_fd.as_raw_fd());
            self.kq.delete_write(host_fd.as_raw_fd());
            self.enqueue_tcp_ingress(frame);
            return;
        }

        let smol_handle = self.sockets.add(sock);
        let total_buf = buf_sz * 2;
        self.tcp_buf_bytes = self.tcp_buf_bytes.saturating_add(total_buf);
        self.tcp_tuples.insert(tuple, id);
        self.tcp_conns.insert(
            id,
            TcpConn {
                smol_handle,
                host_fd: Some(host_fd),
                tuple,
                buf_bytes: total_buf,
                connecting,
                expected_unix_uid,
                read_armed: !connecting,
                write_armed: connecting,
                host_eof: false,
                guest_eof: false,
                in_ready_queue: false,
                dns_filter: None,
                last_activity: Instant::now(),
            },
        );
        self.stats.tcp_conns_opened.fetch_add(1, Ordering::Relaxed);
        self.mark_tcp_ready(id);

        // Ensure neighbor entry is warm and feed this SYN immediately so the socket
        // transitions Listen -> SynReceived bound to this exact 4-tuple before the next
        // packet in the batch is inspected!
        if matches!(tuple.guest_ip, IpAddr::V4(_)) {
            self.refresh_guest_neighbor(false);
        }
        self.feed_new_tcp_syn(frame);
    }

    pub(super) fn accept_hostfwd_tcp(&mut self, idx: usize) {
        let Some((listen_fd, guest_port)) =
            self.hostfwd_tcp.get(idx).map(|l| (l.fd.as_raw_fd(), l.guest_port))
        else {
            return;
        };

        loop {
            let buf_sz = self.tcp_buffer_size();
            if !self.has_tcp_capacity(buf_sz) {
                break;
            }
            // SAFETY: null sockaddr/len is valid for `accept`.
            let raw = unsafe { libc::accept(listen_fd, std::ptr::null_mut(), std::ptr::null_mut()) };
            if raw < 0 {
                let err = io::Error::last_os_error().raw_os_error();
                if err == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            // SAFETY: `raw` is a newly accepted socket fd.
            let host_fd = unsafe { OwnedFd::from_raw_fd(raw) };
            if configure_tcp_stream_fd(host_fd.as_raw_fd()).is_err() {
                continue;
            }

            // Guarantee guest MAC is present in smoltcp neighbor cache before SYN egress.
            self.refresh_guest_neighbor(true);

            let local_port = self.alloc_ephemeral_port();
            let mut sock = new_smoltcp_tcp_socket(buf_sz);
            let remote_ep = IpEndpoint::new(IpAddress::Ipv4(GUEST_IPV4), guest_port);
            let local_ep = IpEndpoint::new(IpAddress::Ipv4(GW_IPV4), local_port);
            if sock.connect(self.iface.context(), remote_ep, local_ep).is_err() {
                continue;
            }

            let smol_handle = self.sockets.add(sock);
            let id = self.alloc_id();
            let tuple = TcpFourTuple {
                guest_ip: IpAddr::V4(GUEST_IPV4),
                guest_port,
                remote_ip: IpAddr::V4(GW_IPV4),
                remote_port: local_port,
            };

            let total_buf = buf_sz * 2;
            self.tcp_buf_bytes = self.tcp_buf_bytes.saturating_add(total_buf);
            // Arm EVFILT_READ only once the guest completes the handshake (`can_send()`),
            // preventing any polling loop while waiting in SynSent.
            self.tcp_tuples.insert(tuple, id);
            self.tcp_conns.insert(
                id,
                TcpConn {
                    smol_handle,
                    host_fd: Some(host_fd),
                    tuple,
                    buf_bytes: total_buf,
                    connecting: false,
                    expected_unix_uid: None,
                    read_armed: false,
                    write_armed: false,
                    host_eof: false,
                    guest_eof: false,
                    in_ready_queue: false,
                    dns_filter: None,
                    last_activity: Instant::now(),
                },
            );
            self.stats.tcp_conns_opened.fetch_add(1, Ordering::Relaxed);
            self.mark_tcp_ready(id);
        }
    }

    pub(super) fn handle_tcp_host_event(&mut self, id: usize, writable: bool) {
        let Some(conn) = self.tcp_conns.get_mut(&id) else {
            return;
        };
        let Some(fd) = conn.host_fd.as_ref().map(AsRawFd::as_raw_fd) else {
            return;
        };

        if conn.connecting && writable {
            let mut so_err: libc::c_int = 0;
            let mut len = size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: `so_err` is valid mutable `c_int` of length `len`.
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut so_err as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            self.kq.delete_write(fd);
            conn.write_armed = false;
            conn.connecting = false;

            if rc < 0 || so_err != 0 {
                // Async connect failed: abort smoltcp socket and flush TCP RST to guest.
                self.abort_and_remove_tcp_conn(id);
                return;
            }

            if let Some(expected_uid) = conn.expected_unix_uid
                && verify_peer_uid(fd, expected_uid).is_err()
            {
                // Async Unix guestfwd peer UID mismatch: close FD and abort connection.
                self.abort_and_remove_tcp_conn(id);
                return;
            }

            let tag = make_tag(TAG_TCP_CONN, id);
            if self.kq.add_read(fd, tag).is_ok() {
                conn.read_armed = true;
            }
        }

        // Queue `id` for O(1) pumping after batched `iface.poll()` (`PERF-14`).
        self.mark_tcp_ready(id);
    }

    /// O(ready) TCP pump draining only connections activated by socket readiness or guest TX.
    pub(super) fn pump_ready_tcp_conns(&mut self) -> bool {
        if self.ready_tcp_ids.is_empty() {
            return false;
        }
        std::mem::swap(&mut self.ready_tcp_ids, &mut self.pump_scratch_ids);
        let mut any_progress = false;
        let mut idx = 0usize;
        while idx < self.pump_scratch_ids.len() {
            let id = self.pump_scratch_ids[idx];
            idx += 1;
            if let Some(conn) = self.tcp_conns.get_mut(&id) {
                conn.in_ready_queue = false;
            } else {
                continue;
            }
            if self.pump_one_tcp_conn(id) {
                any_progress = true;
            }
        }
        self.pump_scratch_ids.clear();
        any_progress
    }

    fn pump_one_tcp_conn(&mut self, id: usize) -> bool {
        self.stats.tcp_pumps.fetch_add(1, Ordering::Relaxed);
        if self.tcp_conns.get(&id).is_some_and(|c| c.dns_filter.is_some()) {
            return self.pump_dns_tcp_conn(id);
        }

        let Some(conn) = self.tcp_conns.get_mut(&id) else {
            return false;
        };
        if conn.connecting {
            return false;
        }
        let Some(fd) = conn.host_fd.as_ref().map(AsRawFd::as_raw_fd) else {
            return false;
        };

        let handle = conn.smol_handle;
        let tag = make_tag(TAG_TCP_CONN, id);
        let sock = self.sockets.get_mut::<tcp::Socket>(handle);
        let mut progress = false;
        let mut fatal = false;

        // 1. Guest -> Host: zero-extra-copy slice closure directly from smoltcp rx_buffer to send().
        let mut sent_to_host = 0usize;
        while sock.can_recv() && sent_to_host < TCP_PUMP_BURST {
            let mut would_block = false;
            let mut wrote = 0usize;
            let recv_res = sock.recv(|buf| {
                if buf.is_empty() {
                    return (0, ());
                }
                // SAFETY: `fd` is a valid non-blocking stream socket with SO_NOSIGPIPE; `buf` is readable.
                let n = unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), crate::shm::SEND_FLAGS) };
                if n > 0 {
                    wrote = n as usize;
                    (wrote, ())
                } else if n < 0 {
                    match io::Error::last_os_error().raw_os_error() {
                        Some(libc::EAGAIN) | Some(libc::EINTR) => would_block = true,
                        _ => fatal = true,
                    }
                    (0, ())
                } else {
                    (0, ())
                }
            });
            if fatal {
                break;
            }
            if wrote > 0 {
                sent_to_host += wrote;
                progress = true;
                conn.last_activity = Instant::now();
            }
            if would_block {
                if !conn.write_armed && self.kq.add_write(fd, tag).is_ok() {
                    conn.write_armed = true;
                }
                break;
            }
            if wrote == 0 || recv_res.is_err() {
                break;
            }
        }

        if fatal {
            self.abort_and_remove_tcp_conn(id);
            return true;
        }

        if !sock.can_recv() && conn.write_armed {
            self.kq.delete_write(fd);
            conn.write_armed = false;
        }

        // Propagate guest FIN -> host SHUT_WR once all buffered guest RX data has been flushed.
        let guest_closed_write = matches!(
            sock.state(),
            TcpState::CloseWait
                | TcpState::LastAck
                | TcpState::Closing
                | TcpState::TimeWait
                | TcpState::Closed
        );
        if guest_closed_write && !sock.can_recv() && !conn.guest_eof {
            // SAFETY: `fd` is an open stream socket owned by `conn`.
            unsafe { libc::shutdown(fd, libc::SHUT_WR) };
            conn.guest_eof = true;
            progress = true;
        }

        // 2. Host -> Guest: zero-extra-copy recv() straight into smoltcp tx_buffer.
        let mut hit_rx_burst = false;
        if !conn.host_eof {
            if sock.can_send() {
                let mut read_from_host = 0usize;
                while sock.can_send() && read_from_host < TCP_PUMP_BURST {
                    let mut would_block = false;
                    let mut eof = false;
                    let mut got = 0usize;
                    let send_res = sock.send(|buf| {
                        if buf.is_empty() {
                            return (0, ());
                        }
                        // SAFETY: `fd` is a valid non-blocking stream socket; `buf` is writable.
                        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
                        if n > 0 {
                            got = n as usize;
                            (got, ())
                        } else if n == 0 {
                            eof = true;
                            (0, ())
                        } else {
                            match io::Error::last_os_error().raw_os_error() {
                                Some(libc::EAGAIN) | Some(libc::EINTR) => would_block = true,
                                _ => fatal = true,
                            }
                            (0, ())
                        }
                    });
                    if fatal {
                        break;
                    }
                    if got > 0 {
                        read_from_host += got;
                        progress = true;
                        conn.last_activity = Instant::now();
                    }
                    if eof {
                        conn.host_eof = true;
                        if conn.read_armed {
                            self.kq.delete_read(fd);
                            conn.read_armed = false;
                        }
                        if sock.state() != TcpState::CloseWait || sock.send_queue() == 0 {
                            sock.close();
                        }
                        progress = true;
                        break;
                    }
                    if would_block {
                        if !conn.read_armed && self.kq.add_read(fd, tag).is_ok() {
                            conn.read_armed = true;
                        }
                        break;
                    }
                    if got == 0 || send_res.is_err() {
                        break;
                    }
                }

                if fatal {
                    self.abort_and_remove_tcp_conn(id);
                    return true;
                }

                if !conn.host_eof {
                    if sock.can_send() {
                        if !conn.read_armed && self.kq.add_read(fd, tag).is_ok() {
                            conn.read_armed = true;
                        }
                        if read_from_host >= TCP_PUMP_BURST {
                            hit_rx_burst = true;
                        }
                    } else if conn.read_armed {
                        self.kq.disable_read(fd, tag);
                        conn.read_armed = false;
                    }
                }
            } else if conn.read_armed {
                self.kq.disable_read(fd, tag);
                conn.read_armed = false;
            }
        } else if sock.state() == TcpState::CloseWait && sock.send_queue() == 0 {
            // Complete deferred close after tx_buffer finishes draining to avoid entering
            // LastAck with pending unsent data (works around smoltcp LastAck zero-window).
            sock.close();
            progress = true;
        }

        let state = sock.state();
        let closed_now =
            state == TcpState::Closed || (state == TcpState::TimeWait && conn.guest_eof && conn.host_eof);
        let requeue = (sent_to_host >= TCP_PUMP_BURST && sock.can_recv()) || hit_rx_burst;
        if closed_now {
            self.tcp_reap_needed = true;
        } else if requeue {
            self.mark_tcp_ready(id);
        }

        progress
    }

    pub(super) fn reap_closed_tcp(&mut self) {
        if self.tcp_conns.is_empty() {
            return;
        }
        let mut to_remove = std::mem::take(&mut self.reap_tcp_scratch);
        to_remove.clear();
        for (&id, conn) in &self.tcp_conns {
            let sock = self.sockets.get::<tcp::Socket>(conn.smol_handle);
            let state = sock.state();
            let idle = conn.last_activity.elapsed();
            let clean_done =
                state == TcpState::Closed || (state == TcpState::TimeWait && conn.guest_eof && conn.host_eof);
            let half_open_expired = (conn.connecting
                || matches!(state, TcpState::Listen | TcpState::SynSent | TcpState::SynReceived))
                && idle >= TCP_HALF_OPEN_TIMEOUT;
            let dns_idle_expired = conn.dns_filter.is_some() && idle >= TCP_HALF_OPEN_TIMEOUT;
            let stale_idle = idle >= TCP_IDLE_TIMEOUT;
            if clean_done {
                to_remove.push((id, false));
            } else if half_open_expired || dns_idle_expired || stale_idle {
                to_remove.push((id, true));
            }
        }
        for &(id, should_abort) in &to_remove {
            if should_abort {
                self.abort_and_remove_tcp_conn(id);
            } else {
                self.remove_tcp_conn(id);
            }
        }
        to_remove.clear();
        self.reap_tcp_scratch = to_remove;
    }

    pub(super) fn abort_and_remove_tcp_conn(&mut self, id: usize) {
        if let Some(conn) = self.tcp_conns.get(&id) {
            let sock = self.sockets.get_mut::<tcp::Socket>(conn.smol_handle);
            if sock.state() != TcpState::Closed {
                sock.abort();
                let now = self.smol_now();
                let _ = self.iface.poll_egress(now, &mut self.dev, &mut self.sockets);
            }
        }
        self.remove_tcp_conn(id);
    }

    fn remove_tcp_conn(&mut self, id: usize) {
        if let Some(conn) = self.tcp_conns.remove(&id) {
            self.tcp_buf_bytes = self.tcp_buf_bytes.saturating_sub(conn.buf_bytes);
            if let Some(fd) = conn.host_fd.as_ref() {
                self.kq.delete_read(fd.as_raw_fd());
                self.kq.delete_write(fd.as_raw_fd());
            }
            if self.tcp_tuples.get(&conn.tuple) == Some(&id) {
                self.tcp_tuples.remove(&conn.tuple);
            }
            self.sockets.remove(conn.smol_handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::nat::NetStats;
    use crate::net::ring::{NetRingSet, init_net_ring};
    use crate::shm::{Doorbell, PipePair, ShmRegion};
    use crate::{HostCallbacks, NetConfig};
    use guesthouse_kosm_bus_proto::{
        KOSM_BUS_BAR4_NET_SIZE, KOSM_BUS_MSIX_NET_RX_BASE, KOSM_BUS_MSIX_NET_TX_BASE, KOSM_BUS_PAGE_SIZE,
        KOSM_NET_MAX_DOORBELL_QUEUES, KOSM_NET_RING_REGION_SIZE, net_arena_size_for_queues, net_rx_queue,
        net_rx_ring_offset, net_tx_queue, net_tx_ring_offset,
    };
    use smoltcp::wire::EthernetAddress;
    use std::net::Ipv4Addr;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn guestfwd_async_connect_completion_drops_connection_on_uid_mismatch() {
        let dir = PathBuf::from(format!("/tmp/knet_tcp_uid_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = NetConfig { num_queues: 1, ..NetConfig::default() };
        let arena_size = net_arena_size_for_queues(1).unwrap();
        let shm = Arc::new(
            ShmRegion::create_anonymous_unlinked(&dir, "tcp-uid", KOSM_BUS_BAR4_NET_SIZE as usize).unwrap(),
        );
        shm.zero_range(
            0,
            (KOSM_BUS_PAGE_SIZE + KOSM_NET_MAX_DOORBELL_QUEUES * KOSM_NET_RING_REGION_SIZE) as usize,
        );
        init_net_ring(
            &shm,
            net_tx_ring_offset(0).unwrap(),
            net_tx_queue(0).unwrap(),
            KOSM_BUS_MSIX_NET_TX_BASE,
            true,
        );
        init_net_ring(
            &shm,
            net_rx_ring_offset(0).unwrap(),
            net_rx_queue(0).unwrap(),
            KOSM_BUS_MSIX_NET_RX_BASE,
            false,
        );
        let mut db_arr: [Option<Doorbell>; KOSM_NET_MAX_DOORBELL_QUEUES as usize] =
            [const { None }; KOSM_NET_MAX_DOORBELL_QUEUES as usize];
        db_arr[0] = Some(Doorbell::new().unwrap());
        db_arr[4] = Some(Doorbell::new().unwrap());
        let rings = NetRingSet::new(Arc::clone(&shm), Arc::new(HostCallbacks::default()), 1, arena_size);
        let mut engine = NetEngine::prepare(
            &cfg,
            cfg.mtu,
            EthernetAddress(cfg.mac),
            rings,
            Arc::new(db_arr),
            Arc::new(PipePair::new().unwrap()),
            Arc::new(AtomicBool::new(false)),
            Arc::new(NetStats::default()),
        )
        .unwrap()
        .engine;

        // Simulate a guestfwd Unix socket finishing an EINPROGRESS connect whose peer UID
        // does not match expected_unix_uid: handle_tcp_host_event must close & drop it.
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let host_fd: OwnedFd = client.into();
        let raw_fd = host_fd.as_raw_fd();
        let id = engine.alloc_id();
        engine.kq.add_write(raw_fd, make_tag(TAG_TCP_CONN, id)).unwrap();

        let tuple = TcpFourTuple {
            guest_ip: IpAddr::V4(GUEST_IPV4),
            guest_port: 54_321,
            remote_ip: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 4)),
            remote_port: 80,
        };
        let smol_handle = engine.sockets.add(new_smoltcp_tcp_socket(16_384));
        // SAFETY: `geteuid` has no preconditions.
        let wrong_uid = unsafe { libc::geteuid() }.wrapping_add(1);
        engine.tcp_buf_bytes += 32_768;
        engine.tcp_tuples.insert(tuple, id);
        engine.tcp_conns.insert(
            id,
            TcpConn {
                smol_handle,
                host_fd: Some(host_fd),
                tuple,
                buf_bytes: 32_768,
                connecting: true,
                expected_unix_uid: Some(wrong_uid),
                read_armed: false,
                write_armed: true,
                host_eof: false,
                guest_eof: false,
                in_ready_queue: false,
                dns_filter: None,
                last_activity: Instant::now(),
            },
        );

        engine.handle_tcp_host_event(id, true);

        assert!(engine.tcp_conns.is_empty(), "mismatched guestfwd connection must be removed");
        assert!(engine.tcp_tuples.is_empty());
        assert_eq!(engine.tcp_buf_bytes, 0);
        // Peer must immediately observe EOF because the engine closed host_fd.
        let mut b = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut peer, &mut b).unwrap(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
