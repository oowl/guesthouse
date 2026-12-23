// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! End-to-end, security, and macOS `(deny default)` Seatbelt tests for the out-of-process
//! Kosm-Net helper (`BoundNetHelper` / `NetHelperServer` <-> `NetService::start_with_helper`
//! and `NetHelperFrameBridge`).

use super::bridge::NetHelperFrameBridge;
use super::dhcp_dns::{
    ETH_HLEN, ETH_P_IP, ETH_P_IPV6, GUEST_IPV4, GW_IPV4, GW_MAC, IPPROTO_TCP, internet_checksum,
};
use super::helper::{BoundNetHelper, NetHelperConfig, NetHelperServer};
use super::helper_client::spawn_irq_thread;
use super::helper_proto::{
    NET_REP_ERR, NET_REQ_HELLO, NET_SUP_MSG_BYTES, NetHelperRep, NetHelperReq, RecvMsgOutcome,
    recv_frame_timeout, recv_msg_with_fds, send_frame_timeout,
};
use super::helper_test_support::{
    GuestShm, TempDir, build_dhcp_frame, make_rx_irq_callbacks, new_guest_iface, new_guest_tcp_socket,
    run_dhcpv4_roundtrip, run_guest_tcp_echo_server, smol_now, wait_until,
};
use super::*;
use crate::{NetGuestFwd, NetHostFwd, RaiseMsixHandler};
use smoltcp::iface::SocketSet;
use smoltcp::socket::tcp;
use smoltcp::wire::{EthernetAddress, IpAddress, IpEndpoint};
#[cfg(target_os = "macos")]
use std::ffi::{c_char, c_int, c_void};
use std::io::{Read, Write};
use std::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const SUBPROC_SOCK_ENV: &str = "GH_KNET_HELPER_SUBPROC_SOCK";
#[cfg(target_os = "macos")]
const JAILED_HELPER_SOCK_ENV: &str = "GH_KNET_JAILED_HELPER_SOCK";

#[test]
fn helper_e2e_dhcpv4_max_queues_ping_reset_and_clean_teardown() {
    let dir = TempDir::new("e2e_dhcp");
    let sock_path = dir.path().join("net-sup.sock");
    // Exercise max 4 TX/RX queues -> 10 SCM_RIGHTS FDs in HELLO!
    let cfg = NetConfig { num_queues: 4, ..NetConfig::default() };
    let guest_mac = EthernetAddress(cfg.mac);

    let helper = NetHelperServer::start(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: cfg.clone(),
        bridge_interface: None,
    })
    .expect("start NetHelperServer");
    assert_eq!(helper.socket_path(), sock_path.as_path());
    assert_eq!(std::fs::symlink_metadata(&sock_path).unwrap().permissions().mode() & 0o777, 0o600);

    let rx_irqs = Arc::new(AtomicU64::new(0));
    let svc = NetService::start_with_helper(
        dir.path(),
        &cfg,
        &sock_path,
        make_rx_irq_callbacks(Arc::clone(&rx_irqs)),
    )
    .expect("start_with_helper 4 queues");
    assert!(helper.active_client_connected());
    for q in 0..8u32 {
        assert!(svc.doorbell_write_fd(q).is_some(), "missing doorbell write fd for queue {q}");
    }
    svc.ping_helper().expect("PING RPC must succeed");

    let mut shm = GuestShm::map(svc.shm_fd());
    assert_eq!(shm.num_queues, 4);
    for q in 0..4 {
        run_dhcpv4_roundtrip(&svc, &mut shm, q, guest_mac, &rx_irqs);
    }

    // RESET RPC bumps BAR 4 TX ring epoch and keeps traffic working afterwards.
    let tx0_off = shm.hdr().tx_ring_off[0].load(Ordering::Relaxed);
    let prev_epoch = shm.ring_hdr(tx0_off).epoch.load(Ordering::Acquire);
    svc.reset();
    wait_until("RESET RPC did not bump BAR 4 TX ring epoch", Duration::from_secs(2), || {
        shm.ring_hdr(tx0_off).epoch.load(Ordering::Acquire) != prev_epoch
    });
    assert_eq!(helper.reset_count(), 1);
    shm.tx_arena_head = [0; 4];
    run_dhcpv4_roundtrip(&svc, &mut shm, 0, guest_mac, &rx_irqs);

    drop(shm);
    drop(svc);
    wait_until("helper did not tear down session on VMM drop", Duration::from_secs(2), || {
        !helper.active_client_connected()
    });
    drop(helper);
    assert!(!sock_path.exists(), "NetHelperServer::drop must unlink net-sup.sock");
}

#[test]
fn helper_e2e_tcp_hostfwd_loopback_roundtrip() {
    let dir = TempDir::new("e2e_hostfwd");
    let sock_path = dir.path().join("net-sup.sock");
    let helper = NetHelperServer::start(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: NetConfig {
            host_loopback: false,
            host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 5201, udp: false }],
            ..NetConfig::default()
        },
        bridge_interface: None,
    })
    .expect("start NetHelperServer");

    // Pre-bound hostfwd port is known immediately after bind(), even before VMM HELLO!
    let [(bound_port, is_udp)] = helper.bound_hostfwd_ports().try_into().expect("1 bound hostfwd");
    assert!(!is_udp && bound_port != 0);

    let vmm_cfg = NetConfig::default();
    let guest_mac = EthernetAddress(vmm_cfg.mac);
    let rx_irqs = Arc::new(AtomicU64::new(0));
    let svc = NetService::start_with_helper(
        dir.path(),
        &vmm_cfg,
        &sock_path,
        make_rx_irq_callbacks(Arc::clone(&rx_irqs)),
    )
    .expect("start_with_helper");

    let payload: Vec<u8> = (0..131_072usize).map(|i| (i.wrapping_mul(17) ^ (i >> 7)) as u8).collect();
    let (send_copy, expected) = (payload.clone(), payload.clone());

    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, bound_port)).expect("connect hostfwd");
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut reader = stream.try_clone().unwrap();
        let writer = thread::spawn(move || {
            stream.write_all(&send_copy).expect("write hostfwd");
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });
        let mut got = Vec::with_capacity(expected.len());
        reader.read_to_end(&mut got).expect("read echoed hostfwd");
        writer.join().unwrap();
        assert_eq!(got, expected);
    });

    let mut shm = GuestShm::map(svc.shm_fd());
    run_guest_tcp_echo_server::<fn()>(
        &svc,
        &mut shm,
        guest_mac,
        vmm_cfg.mtu as usize,
        5201,
        payload.len(),
        None,
    );
    client.join().unwrap();
    assert!(rx_irqs.load(Ordering::Acquire) >= 1);
}

#[test]
fn helper_e2e_tcp_guestfwd_unix_socket_roundtrip() {
    let dir = TempDir::new("e2e_guestfwd");
    let sock_path = dir.path().join("net-sup.sock");
    let unix_target = dir.path().join("share.sock");
    let listener = UnixListener::bind(&unix_target).expect("bind guestfwd target");

    let echo = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap();
        stream.write_all(&buf[..n]).unwrap();
    });

    let fwd_ip = Ipv4Addr::new(10, 0, 2, 4);
    let _helper = NetHelperServer::start(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: NetConfig {
            host_loopback: false,
            guest_fwds: vec![NetGuestFwd {
                guest_ipv4: u32::from(fwd_ip),
                guest_port: 80,
                unix_path: unix_target,
            }],
            ..NetConfig::default()
        },
        bridge_interface: None,
    })
    .expect("start NetHelperServer");

    let vmm_cfg = NetConfig::default();
    let guest_mac = EthernetAddress(vmm_cfg.mac);
    let rx_irqs = Arc::new(AtomicU64::new(0));
    let svc = NetService::start_with_helper(
        dir.path(),
        &vmm_cfg,
        &sock_path,
        make_rx_irq_callbacks(Arc::clone(&rx_irqs)),
    )
    .expect("start_with_helper");

    let mut shm = GuestShm::map(svc.shm_fd());
    let (mut gdev, mut giface) = new_guest_iface(guest_mac, vmm_cfg.mtu as usize);
    let t0 = Instant::now();
    let mut gsockets = SocketSet::new(Vec::new());
    let mut gsock = new_guest_tcp_socket(65_536);
    gsock.connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(fwd_ip), 80), 44_555).unwrap();
    let gh = gsockets.add(gsock);

    let payload = b"GET /helper-guestfwd HTTP/1.1\r\nHost: share\r\n\r\n";
    let (mut sent, mut received) = (false, Vec::new());
    let deadline = Instant::now() + Duration::from_secs(5);
    while received.len() < payload.len() && Instant::now() < deadline {
        while let Some((_, pkt, _)) = shm.try_recv_rx(&svc) {
            gdev.rx_queue.push_back(pkt);
        }
        let _ = giface.poll(smol_now(t0), &mut gdev, &mut gsockets);
        let sock = gsockets.get_mut::<tcp::Socket>(gh);
        if !sent && sock.can_send() {
            sock.send_slice(payload).unwrap();
            sent = true;
        }
        if sock.can_recv() {
            let _ = sock.recv(|b| {
                received.extend_from_slice(b);
                (b.len(), ())
            });
        }
        let _ = giface.poll_egress(smol_now(t0), &mut gdev, &mut gsockets);
        while let Some(pkt) = gdev.tx_queue.pop_front() {
            assert!(shm.send_tx(&svc, 0, &pkt));
        }
        thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(received.as_slice(), payload);
    assert!(rx_irqs.load(Ordering::Acquire) >= 1);
    echo.join().unwrap();
}

#[test]
fn helper_egress_policy_blocks_host_loopback_even_if_vmm_requests_true() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();

    let dir = TempDir::new("e2e_egress");
    let sock_path = dir.path().join("net-sup.sock");
    let helper = NetHelperServer::start(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: NetConfig { host_loopback: false, ..NetConfig::default() },
        bridge_interface: None,
    })
    .expect("start NetHelperServer");

    // VMM asks for host_loopback=true, but helper enforces launcher policy host_loopback=false.
    let vmm_cfg = NetConfig { host_loopback: true, ..NetConfig::default() };
    let guest_mac = EthernetAddress(vmm_cfg.mac);
    let svc =
        NetService::start_with_helper(dir.path(), &vmm_cfg, &sock_path, Arc::new(HostCallbacks::default()))
            .expect("start_with_helper");
    let mut shm = GuestShm::map(svc.shm_fd());

    let fill_eth_tcp = |f: &mut [u8], etype: u16, l4_off: usize, src_port: u16| {
        f[0..6].copy_from_slice(&GW_MAC.0);
        f[6..12].copy_from_slice(&guest_mac.0);
        f[12..14].copy_from_slice(&etype.to_be_bytes());
        f[l4_off..l4_off + 2].copy_from_slice(&src_port.to_be_bytes());
        f[l4_off + 2..l4_off + 4].copy_from_slice(&port.to_be_bytes());
        (f[l4_off + 12], f[l4_off + 13]) = (0x50, 0x02);
    };
    let make_v4_syn = |dst: Ipv4Addr, src_port: u16| -> Vec<u8> {
        let mut f = vec![0u8; ETH_HLEN + 40];
        fill_eth_tcp(&mut f, ETH_P_IP, ETH_HLEN + 20, src_port);
        let ip = &mut f[ETH_HLEN..ETH_HLEN + 20];
        (ip[0], ip[8], ip[9]) = (0x45, 64, IPPROTO_TCP);
        ip[2..4].copy_from_slice(&40u16.to_be_bytes());
        ip[12..16].copy_from_slice(&GUEST_IPV4.octets());
        ip[16..20].copy_from_slice(&dst.octets());
        let csum = internet_checksum(ip);
        ip[10..12].copy_from_slice(&csum.to_be_bytes());
        f
    };
    let make_v6_syn = |dst: Ipv6Addr, src_port: u16| -> Vec<u8> {
        let mut f = vec![0u8; ETH_HLEN + 60];
        fill_eth_tcp(&mut f, ETH_P_IPV6, ETH_HLEN + 40, src_port);
        (f[ETH_HLEN], f[ETH_HLEN + 6], f[ETH_HLEN + 7]) = (0x60, IPPROTO_TCP, 64);
        f[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&20u16.to_be_bytes());
        f[ETH_HLEN + 8..ETH_HLEN + 24]
            .copy_from_slice(&Ipv6Addr::new(0xfd00, 0x0010, 0, 2, 0, 0, 0, 0x15).octets());
        f[ETH_HLEN + 24..ETH_HLEN + 40].copy_from_slice(&dst.octets());
        f
    };

    for (i, dst) in
        [Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 0, 1, 1), Ipv4Addr::UNSPECIFIED, GW_IPV4].iter().enumerate()
    {
        assert!(shm.send_tx(&svc, 0, &make_v4_syn(*dst, 40_000 + i as u16)));
    }
    for (i, dst) in
        [Ipv6Addr::LOCALHOST, Ipv6Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST.to_ipv6_mapped()].iter().enumerate()
    {
        assert!(shm.send_tx(&svc, 0, &make_v6_syn(*dst, 41_000 + i as u16)));
    }

    wait_until("expected 7 blocked loopback SYNs", Duration::from_secs(2), || {
        helper.blocked_loopback_count() >= 7
    });
    assert_eq!(helper.blocked_loopback_count(), 7);
    assert!(shm.recv_rx_timeout(&svc, Duration::from_millis(80)).is_none());
    assert!(listener.accept().is_err());
}

#[test]
fn helper_security_symlink_bad_fds_single_client_irq_filter_and_bound_split() {
    let dir = TempDir::new("sec");

    // 1. Symlink & regular-file rejection on bind.
    let target = dir.path().join("keep.txt");
    std::fs::write(&target, b"preserve").unwrap();
    let sym_sock = dir.path().join("link.sock");
    std::os::unix::fs::symlink(&target, &sym_sock).unwrap();
    for bad_path in [sym_sock, target.clone()] {
        let cfg =
            NetHelperConfig { socket_path: bad_path, net: NetConfig::default(), bridge_interface: None };
        assert_eq!(BoundNetHelper::bind(cfg).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
    }
    assert_eq!(std::fs::read(&target).unwrap(), b"preserve");

    // 2. Client symlink rejection.
    let sock_path = dir.path().join("net-sup.sock");
    let helper = NetHelperServer::start(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: NetConfig::default(),
        bridge_interface: None,
    })
    .expect("start NetHelperServer");
    let alias_sock = dir.path().join("alias.sock");
    std::os::unix::fs::symlink(&sock_path, &alias_sock).unwrap();
    let cli_err = NetService::start_with_helper(
        dir.path(),
        &NetConfig::default(),
        &alias_sock,
        Arc::new(HostCallbacks::default()),
    );
    assert_eq!(cli_err.err().unwrap().kind(), io::ErrorKind::PermissionDenied);

    // 3. Reject non-PSHM FD, wrong-size PSHM FD, non-pipe IRQ FD, and invalid num_queues in HELLO.
    let mac = NetConfig::default().mac;
    let expect_hello_err = |nq: u16, fds: &[RawFd]| {
        let req = NetHelperReq::hello(nq, KOSM_NET_DEFAULT_MTU, mac, false, KOSM_BUS_BAR4_NET_SIZE);
        let peer = UnixStream::connect(&sock_path).expect("connect raw peer");
        send_frame_timeout(peer.as_raw_fd(), &req.to_bytes(), fds, Duration::from_secs(2)).unwrap();
        let (raw_rep, rep_fds) = recv_frame_timeout(peer.as_raw_fd(), 0, Duration::from_secs(2)).unwrap();
        let rep = NetHelperRep::from_bytes(&raw_rep);
        assert!(
            rep_fds.is_empty()
                && rep.has_valid_header()
                && rep.op == NET_REQ_HELLO
                && rep.status == NET_REP_ERR
        );
        assert!(!helper.active_client_connected());
    };

    let (p_fake, p_irq, p_tx, p_rx) = (
        PipePair::new().unwrap(),
        PipePair::new().unwrap(),
        PipePair::new().unwrap(),
        PipePair::new().unwrap(),
    );
    let small_shm = ShmRegion::create_anonymous_unlinked(dir.path(), "small", 64 * 1024).unwrap();
    let full_shm =
        ShmRegion::create_anonymous_unlinked(dir.path(), "full", KOSM_BUS_BAR4_NET_SIZE as usize).unwrap();

    for (nq, fds) in [
        (1, [p_fake.read_fd(), p_irq.write_fd(), p_tx.read_fd(), p_rx.read_fd()]),
        (1, [small_shm.as_raw_fd(), p_irq.write_fd(), p_tx.read_fd(), p_rx.read_fd()]),
        (1, [full_shm.as_raw_fd(), small_shm.as_raw_fd(), p_tx.read_fd(), p_rx.read_fd()]),
        (0, [full_shm.as_raw_fd(), p_irq.write_fd(), p_tx.read_fd(), p_rx.read_fd()]),
        (5, [full_shm.as_raw_fd(), p_irq.write_fd(), p_tx.read_fd(), p_rx.read_fd()]),
    ] {
        expect_hello_err(nq, &fds);
    }

    // 4. Single active client enforcement.
    let rx_irqs = Arc::new(AtomicU64::new(0));
    let svc = NetService::start_with_helper(
        dir.path(),
        &NetConfig::default(),
        &sock_path,
        make_rx_irq_callbacks(Arc::clone(&rx_irqs)),
    )
    .expect("connect primary NetService");
    let mut second = UnixStream::connect(&sock_path).expect("connect second peer");
    second.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(second.read(&mut [0u8; 1]).unwrap_or(0), 0, "second peer must be immediately closed");
    drop(second);

    let mut shm = GuestShm::map(svc.shm_fd());
    run_dhcpv4_roundtrip(&svc, &mut shm, 0, EthernetAddress(mac), &rx_irqs);
    drop((shm, svc, helper));

    // 5. Forged MSI-X vector filtering in kosm-net-irq (only RX 16..18 and TX 20..22 allowed for nq=2).
    let (irq_rd, irq_wr) = PipePair::new().unwrap().into_fds();
    let seen_mask = Arc::new(AtomicU64::new(0));
    let seen_cb = Arc::clone(&seen_mask);
    let irq_thr = spawn_irq_thread(
        irq_rd,
        Arc::new(PipePair::new().unwrap()),
        2,
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| {
                seen_cb.fetch_or(1u64 << v, Ordering::AcqRel);
            })),
            ..HostCallbacks::default()
        }),
    )
    .unwrap();
    let vecs: [u8; 8] = [0, 6, 18, 22, 255, 16, 16, 21];
    // SAFETY: writing 8 bytes to our non-blocking test pipe write end.
    assert_eq!(unsafe { libc::write(irq_wr.as_raw_fd(), vecs.as_ptr().cast(), vecs.len()) }, 8);
    drop(irq_wr);
    irq_thr.join().unwrap();
    assert_eq!(seen_mask.load(Ordering::Acquire), (1u64 << 16) | (1u64 << 21));

    // 6. BoundNetHelper pre-sandbox bind split: pre-bound hostfwds + policy accessors + clean stop.
    let (s1, s2) = (dir.path().join("bound1.sock"), dir.path().join("bound2.sock"));
    let b1 = BoundNetHelper::bind(NetHelperConfig {
        socket_path: s1.clone(),
        net: NetConfig {
            host_loopback: false,
            host_fwds: vec![
                NetHostFwd { host_port: 0, guest_port: 22, udp: false },
                NetHostFwd { host_port: 0, guest_port: 5353, udp: true },
            ],
            ..NetConfig::default()
        },
        bridge_interface: None,
    })
    .unwrap();
    assert!(!b1.host_loopback());
    let _ = b1.uses_loopback_dns();
    let ports = b1.bound_hostfwd_ports();
    assert_eq!(ports.len(), 2);
    assert!(ports[0].0 != 0 && !ports[0].1);
    assert!(ports[1].0 != 0 && ports[1].1);
    let stop1 = b1.stop_handle();
    let t1 = thread::spawn(move || b1.run());
    stop1.stop();
    t1.join().unwrap().expect("BoundNetHelper #1 stopped cleanly");
    assert!(!s1.exists());

    let b2 = BoundNetHelper::bind(NetHelperConfig {
        socket_path: s2.clone(),
        net: NetConfig::default(),
        bridge_interface: None,
    })
    .unwrap();
    let t2 = thread::spawn(move || b2.run());
    let svc2 = NetService::start_with_helper(
        dir.path(),
        &NetConfig::default(),
        &s2,
        Arc::new(HostCallbacks::default()),
    )
    .unwrap();
    svc2.ping_helper().unwrap();
    drop(svc2);
    t2.join().unwrap().expect("BoundNetHelper #2 exited cleanly on VMM EOF");
    assert!(!s2.exists());
}

/// Sends `fds.len()` descriptors over `sock_fd` with a 32-byte payload using an oversized
/// control buffer to exercise receiver-side `MSG_CTRUNC` detection.
fn send_many_fds_raw(sock_fd: RawFd, payload: &[u8; NET_SUP_MSG_BYTES], fds: &[RawFd]) {
    let fd_bytes = std::mem::size_of_val(fds) as libc::c_uint;
    // SAFETY: pure size calculation.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    // SAFETY: pure length calculation.
    let cmsg_len = unsafe { libc::CMSG_LEN(fd_bytes) } as libc::socklen_t;
    let mut ctrl = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];
    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
    // SAFETY: zeroed msghdr populated with live stack/vec buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;
    // SAFETY: `ctrl` holds `cmsg_space` bytes aligned to 8 bytes.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        assert!(!cmsg.is_null());
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = cmsg_len as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fd_bytes as usize);
        let n = libc::sendmsg(sock_fd, &msg, crate::shm::SEND_FLAGS);
        assert_eq!(n, payload.len() as isize, "sendmsg 32 FDs failed: {}", io::Error::last_os_error());
    }
}

#[test]
fn helper_sec_w3c_09_msg_ctrunc_32_fds_triggers_fatal_ctrunc_and_clean_exit() {
    // 1. Direct protocol check: sending 32 FDs into recv_msg_with_fds returns FatalCtrunc.
    let (sender, receiver) = UnixStream::pair().unwrap();
    let pipe = PipePair::new().unwrap();
    let fds: [RawFd; 32] = [pipe.read_fd(); 32];
    let frame = [0x42u8; NET_SUP_MSG_BYTES];
    send_many_fds_raw(sender.as_raw_fd(), &frame, &fds);

    let mut dst = [0u8; NET_SUP_MSG_BYTES];
    let outcome = recv_msg_with_fds(receiver.as_raw_fd(), &mut dst, 10).expect("recv_msg_with_fds");
    assert!(matches!(outcome, RecvMsgOutcome::FatalCtrunc), "expected FatalCtrunc, got {outcome:?}");

    // 2. End-to-end BoundNetHelper check: 32 FDs on net-sup.sock terminates helper immediately.
    let dir = TempDir::new("ctrunc");
    let sock_path = dir.path().join("net-sup.sock");
    let bound = BoundNetHelper::bind(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: NetConfig::default(),
        bridge_interface: None,
    })
    .unwrap();
    let handle = thread::spawn(move || bound.run());

    let peer = UnixStream::connect(&sock_path).expect("connect net-sup.sock");
    send_many_fds_raw(peer.as_raw_fd(), &frame, &fds);

    handle.join().unwrap().expect("BoundNetHelper must exit cleanly on MSG_CTRUNC");
    assert!(!sock_path.exists());
}

/// What the app relies on when it can't see whose socket took a connection to a forward.
#[test]
fn a_helper_ends_with_its_engine_and_nobody_gets_its_forwards_before_that() {
    let dir = TempDir::new("engine-ends");
    let socket_path = dir.path().join("net-sup.sock");
    let net = NetConfig {
        host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 8765, udp: false }],
        ..NetConfig::default()
    };
    let config =
        NetHelperConfig { socket_path: socket_path.clone(), net: net.clone(), bridge_interface: None };
    let helper = BoundNetHelper::bind(config).unwrap().with_forwards_until_exit().unwrap();
    let port = helper.bound_hostfwd_ports()[0].0;
    let (end_engine, stop) = (helper.end_engine_fn(), helper.stop_handle());
    let runs = std::thread::spawn(move || helper.run());
    let callbacks = make_rx_irq_callbacks(Arc::new(AtomicU64::new(0)));
    let _session = NetService::start_with_helper(dir.path(), &net, &socket_path, callbacks).unwrap();
    end_engine();
    let end = Instant::now() + Duration::from_secs(5);
    while !runs.is_finished() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(1));
    }
    let ended = runs.is_finished();
    stop.stop();
    runs.join().unwrap().unwrap();
    assert!(ended, "it goes on without its engine");

    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap_err();
    assert_eq!(taken.kind(), io::ErrorKind::AddrInUse);
}

/// Its forwards are gone with the engine that got no thread, and it would hold their ports for nobody.
#[test]
fn a_helper_ends_that_gets_no_thread_for_its_engine() {
    let dir = TempDir::new("no-thread");
    let socket_path = dir.path().join("net-sup.sock");
    let config = NetHelperConfig {
        socket_path: socket_path.clone(),
        net: NetConfig::default(),
        bridge_interface: None,
    };
    let helper = BoundNetHelper::bind(config).unwrap().without_threads();
    let stop = helper.stop_handle();
    let runs = std::thread::spawn(move || helper.run());
    let callbacks = make_rx_irq_callbacks(Arc::new(AtomicU64::new(0)));
    let session = NetService::start_with_helper(dir.path(), &NetConfig::default(), &socket_path, callbacks);
    assert!(session.is_err());
    let end = Instant::now() + Duration::from_secs(5);
    while !runs.is_finished() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(1));
    }
    let ended = runs.is_finished();
    stop.stop();
    runs.join().unwrap().unwrap();
    assert!(ended, "it goes on without its engine");
}

#[test]
fn helper_frame_bridge_dhcpv4_bounds_and_reset() {
    let dir = TempDir::new("bridge");
    let sock_path = dir.path().join("net-sup.sock");
    let cfg = NetConfig { mtu: 1500, num_queues: 1, ..NetConfig::default() };
    let guest_mac = EthernetAddress(cfg.mac);
    let _helper = NetHelperServer::start(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: cfg.clone(),
        bridge_interface: None,
    })
    .expect("start NetHelperServer");

    let rx_wakes = Arc::new(AtomicU64::new(0));
    let rx_wakes_cb = Arc::clone(&rx_wakes);
    let bridge = NetHelperFrameBridge::connect(
        dir.path(),
        &sock_path,
        cfg.mac,
        cfg.mtu,
        false,
        Arc::new(move || {
            rx_wakes_cb.fetch_add(1, Ordering::AcqRel);
        }),
    )
    .expect("connect NetHelperFrameBridge");

    // Undersized and oversized frames are rejected without touching rings.
    assert!(!bridge.send_frame(&[0u8; 13]));
    assert!(!bridge.send_frame(&vec![0u8; 70_000]));

    // Live DHCPDISCOVER -> DHCPOFFER over queue 0 SHM bridge + RX IRQ callback.
    assert!(bridge.send_frame(&build_dhcp_frame(guest_mac, 1, [0xde, 0xad, 0xbe, 0xef])));
    let mut rx_buf = Vec::new();
    wait_until("bridge did not receive DHCPOFFER", Duration::from_secs(3), || bridge.recv_frame(&mut rx_buf));
    assert!(rx_buf.len() >= ETH_HLEN + 28 + 240);
    assert_eq!(&rx_buf[ETH_HLEN + 28 + 4..ETH_HLEN + 28 + 8], &[0xde, 0xad, 0xbe, 0xef]);
    assert_eq!(&rx_buf[ETH_HLEN + 28 + 16..ETH_HLEN + 28 + 20], &GUEST_IPV4.octets());
    wait_until("bridge on_rx_ready callback did not fire", Duration::from_secs(2), || {
        rx_wakes.load(Ordering::Acquire) >= 1
    });

    // Reset clears cursors and subsequent traffic works seamlessly.
    bridge.reset();
    assert!(!bridge.has_rx_frames());
    assert!(bridge.send_frame(&build_dhcp_frame(guest_mac, 3, [0x12, 0x34, 0x56, 0x78])));
    wait_until("bridge did not receive DHCPACK after reset", Duration::from_secs(3), || {
        bridge.recv_frame(&mut rx_buf)
    });
    assert_eq!(&rx_buf[ETH_HLEN + 28 + 4..ETH_HLEN + 28 + 8], &[0x12, 0x34, 0x56, 0x78]);
}

#[cfg(target_os = "macos")]
#[test]
fn helper_net_service_operates_inside_deny_default_seatbelt() {
    let dir = TempDir::new("seatbelt");
    let sock_path = dir.path().join("net-sup.sock");
    let helper = NetHelperServer::start(NetHelperConfig {
        socket_path: sock_path.clone(),
        net: NetConfig {
            host_loopback: false,
            host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 5201, udp: false }],
            ..NetConfig::default()
        },
        bridge_interface: None,
    })
    .expect("start unconfined NetHelperServer");

    let mut child = Command::new(std::env::current_exe().expect("current_exe"))
        .args(["--exact", "net::helper_tests::helper_seatbelt_child_proc", "--nocapture"])
        .env(SUBPROC_SOCK_ENV, &sock_path)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sandboxed child");

    let mut child_out = child.stdout.take().expect("child stdout");
    let (mut acc, mut chunk, mut saw_ready) = (Vec::new(), [0u8; 256], false);
    while acc.len() < 8192 {
        let n = child_out.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        acc.extend_from_slice(&chunk[..n]);
        if acc.windows(b"SEATBELT_ACTIVE".len()).any(|w| w == b"SEATBELT_ACTIVE") {
            saw_ready = true;
            break;
        }
    }
    assert!(saw_ready, "sandboxed child did not report SEATBELT_ACTIVE");

    let [(bound_port, _)] = helper.bound_hostfwd_ports().try_into().expect("1 bound hostfwd");
    let payload = b"hello-through-deny-default-seatbelt-kosm-net-helper";
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, bound_port)).expect("connect hostfwd");
    stream.set_nodelay(true).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.write_all(payload).expect("write payload");
    let _ = stream.shutdown(std::net::Shutdown::Write);

    let mut echoed = Vec::new();
    stream.read_to_end(&mut echoed).expect("read echoed payload");
    assert_eq!(echoed.as_slice(), payload);

    let status = child.wait().expect("wait sandboxed child");
    assert!(status.success(), "sandboxed NetService child failed: {status}");
    assert!(helper.reset_count() >= 1, "child RESET RPC inside Seatbelt did not reach helper");
}

#[cfg(target_os = "macos")]
#[test]
fn helper_seatbelt_child_proc() {
    let Ok(sock_env) = std::env::var(SUBPROC_SOCK_ENV) else {
        return;
    };
    let sock_path = PathBuf::from(sock_env);
    let cfg = NetConfig::default();
    let guest_mac = EthernetAddress(cfg.mac);

    let rx_irqs = Arc::new(AtomicU64::new(0));
    let svc = NetService::start_with_helper(
        sock_path.parent().unwrap(),
        &cfg,
        &sock_path,
        make_rx_irq_callbacks(Arc::clone(&rx_irqs)),
    )
    .expect("start_with_helper in child");
    let mut shm = GuestShm::map(svc.shm_fd());

    // Enter raw `(version 1)(deny default)` Seatbelt sandbox via libSystem FFI.
    type InitWithParams =
        unsafe extern "C" fn(*const c_char, u64, *const *const c_char, *mut *mut c_char) -> c_int;
    // SAFETY: looking up libSystem's `sandbox_init_with_parameters`.
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_init_with_parameters".as_ptr()) };
    assert!(!sym.is_null(), "sandbox_init_with_parameters unavailable");
    // SAFETY: symbol signature is stable across macOS versions.
    let init: InitWithParams = unsafe { std::mem::transmute::<*mut c_void, InitWithParams>(sym) };
    let params: [*const c_char; 1] = [std::ptr::null()];
    let mut err_buf: *mut c_char = std::ptr::null_mut();
    // SAFETY: static NUL-terminated profile and null-terminated params array.
    let rc = unsafe { init(c"(version 1)\n(deny default)\n".as_ptr(), 0, params.as_ptr(), &raw mut err_buf) };
    assert_eq!(rc, 0, "entering (deny default) Seatbelt failed");

    // Verify `/etc/passwd`, TCP connect, and `posix_spawn` are all EPERM inside `(deny default)`.
    assert_eq!(std::fs::File::open("/etc/passwd").unwrap_err().raw_os_error(), Some(libc::EPERM));
    assert_eq!(TcpStream::connect((Ipv4Addr::LOCALHOST, 80)).unwrap_err().raw_os_error(), Some(libc::EPERM));
    let bin = c"/usr/bin/true";
    let argv: [*mut c_char; 2] = [bin.as_ptr().cast_mut(), std::ptr::null_mut()];
    let envp: [*mut c_char; 1] = [std::ptr::null_mut()];
    let mut spawn_pid: libc::pid_t = -1;
    // SAFETY: static path and null-terminated argv/envp.
    let spawn_rc = unsafe {
        libc::posix_spawn(
            &raw mut spawn_pid,
            bin.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    assert_eq!(spawn_rc, libc::EPERM, "posix_spawn must fail with EPERM inside (deny default)");

    // Live DHCPv4 + TCP hostfwd + PING + RESET strictly inside `(deny default)`!
    run_dhcpv4_roundtrip(&svc, &mut shm, 0, guest_mac, &rx_irqs);
    let expected_len = b"hello-through-deny-default-seatbelt-kosm-net-helper".len();
    run_guest_tcp_echo_server(
        &svc,
        &mut shm,
        guest_mac,
        cfg.mtu as usize,
        5201,
        expected_len,
        Some(|| {
            println!("SEATBELT_ACTIVE");
            let _ = std::io::stdout().flush();
        }),
    );

    svc.ping_helper().expect("PING RPC inside Seatbelt");
    let tx0_off = shm.hdr().tx_ring_off[0].load(Ordering::Relaxed);
    let prev_epoch = shm.ring_hdr(tx0_off).epoch.load(Ordering::Acquire);
    svc.reset();
    wait_until("RESET RPC inside Seatbelt did not bump epoch", Duration::from_secs(2), || {
        shm.ring_hdr(tx0_off).epoch.load(Ordering::Acquire) != prev_epoch
    });
}

#[cfg(target_os = "macos")]
#[test]
fn helper_sec_w3c_03_prebound_hostfwd_runs_inside_hardened_net_helper_seatbelt() {
    let dir = TempDir::new("jailed_helper");
    let sock_path = dir.path().join("net-sup.sock");

    let mut child = Command::new(std::env::current_exe().expect("current_exe"))
        .args(["--exact", "net::helper_tests::helper_jailed_bound_child_proc", "--nocapture"])
        .env(JAILED_HELPER_SOCK_ENV, &sock_path)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn jailed net-helper child");

    let mut child_out = child.stdout.take().expect("child stdout");
    let (mut acc, mut chunk, mut bound_port) = (Vec::new(), [0u8; 256], None);
    while acc.len() < 8192 {
        let n = child_out.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        acc.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&acc);
        if let Some(rest) = text.split("JAILED_HOSTFWD_PORT=").nth(1)
            && let Some(line) = rest.lines().next()
            && let Ok(port) = line.trim().parse::<u16>()
        {
            bound_port = Some(port);
            break;
        }
    }
    let bound_port = bound_port.expect("jailed BoundNetHelper did not report JAILED_HOSTFWD_PORT");
    assert_ne!(bound_port, 0);

    let cfg = NetConfig::default();
    let guest_mac = EthernetAddress(cfg.mac);
    let rx_irqs = Arc::new(AtomicU64::new(0));
    let svc = NetService::start_with_helper(
        dir.path(),
        &cfg,
        &sock_path,
        make_rx_irq_callbacks(Arc::clone(&rx_irqs)),
    )
    .expect("connect to Seatbelt-jailed BoundNetHelper");
    let mut shm = GuestShm::map(svc.shm_fd());
    run_dhcpv4_roundtrip(&svc, &mut shm, 0, guest_mac, &rx_irqs);

    let payload = b"prebound-hostfwd-through-hardened-net-helper-seatbelt";
    let expected = payload.to_vec();
    let client = thread::spawn(move || {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, bound_port)).expect("connect jailed hostfwd");
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&expected).unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        assert_eq!(got, expected);
    });
    run_guest_tcp_echo_server::<fn()>(&svc, &mut shm, guest_mac, cfg.mtu as usize, 5201, payload.len(), None);
    client.join().unwrap();

    drop(shm);
    drop(svc);
    let status = child.wait().expect("wait jailed net-helper child");
    assert!(status.success(), "jailed BoundNetHelper child failed: {status}");
    assert!(!sock_path.exists(), "jailed BoundNetHelper must unlink net-sup.sock inside Seatbelt");
}

#[cfg(target_os = "macos")]
#[test]
fn helper_jailed_bound_child_proc() {
    let Ok(sock_env) = std::env::var(JAILED_HELPER_SOCK_ENV) else {
        return;
    };
    let sock_path = PathBuf::from(sock_env);
    let canon_parent = std::fs::canonicalize(sock_path.parent().unwrap()).unwrap();
    let resolved_sock = canon_parent.join(sock_path.file_name().unwrap());

    let bound = BoundNetHelper::bind(NetHelperConfig {
        socket_path: resolved_sock.clone(),
        net: NetConfig {
            host_loopback: false,
            host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 5201, udp: false }],
            ..NetConfig::default()
        },
        bridge_interface: None,
    })
    .expect("BoundNetHelper::bind before Seatbelt");

    let [(port, is_udp)] = bound.bound_hostfwd_ports().try_into().expect("1 prebound TCP hostfwd");
    assert!(!is_udp && port != 0);

    // Enter tightened plans::net_helper_with_policy (strict: no loopback, no network-bind!).
    let plan = guesthouse_jail::macos::plans::net_helper_with_policy(
        &[bound.socket_path()],
        &[],
        bound.host_loopback(),
        false,
    )
    .expect("build net_helper_with_policy plan");
    guesthouse_jail::macos::apply(&plan).expect("apply net_helper_with_policy Seatbelt");

    // Prove kernel denies new binds inside Seatbelt before starting event loop.
    assert_eq!(
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    println!("JAILED_HOSTFWD_PORT={port}");
    let _ = std::io::stdout().flush();

    bound.run().expect("BoundNetHelper::run inside tightened Seatbelt");
}
