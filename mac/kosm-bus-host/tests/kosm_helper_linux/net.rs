// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The network helper.

use super::*;

fn spawn_net_helper_with_tap_fd(sock: &Path, tap_fd: &UnixDatagram) -> ChildGuard {
    let tap_raw = tap_fd.as_raw_fd();
    const INHERITED_FD: i32 = 5;
    let mut cmd = Command::new(HELPER_BIN);
    cmd.args([
        "net-helper",
        "--socket",
        sock.to_str().unwrap(),
        "--tap-fd",
        &INHERITED_FD.to_string(),
        "--mac",
        "52:54:00:aa:bb:cc",
        "--queues",
        "1",
        "--mtu",
        "1500",
    ])
    .env_remove("GUESTHOUSE_JAIL")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    // SAFETY: `pre_exec` performs only async-signal-safe syscalls to place the TAP descriptor
    // at FD 5 without `FD_CLOEXEC` and mark higher descriptors close-on-exec.
    unsafe {
        cmd.pre_exec(move || {
            if tap_raw != INHERITED_FD && libc::dup2(tap_raw, INHERITED_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(INHERITED_FD, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let _ = libc::syscall(
                libc::SYS_close_range,
                (INHERITED_FD + 1) as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            );
            Ok(())
        });
    }

    ChildGuard::new(cmd.spawn().expect("spawn guesthouse-kosm-helper net-helper"))
}

#[test]
fn net_helper_tap_fd_enters_jail_handles_hello_ping_and_sigterm() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("net_tap_ping");
    let sock = dir.path().join("net-sup.sock");
    let (tap_end, _peer_end) = UnixDatagram::pair().expect("UnixDatagram::pair");

    let mut helper = spawn_net_helper_with_tap_fd(&sock, &tap_end);
    drop(tap_end);
    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    assert_eq!(fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let cfg = NetConfig {
        mac: [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
        num_queues: 1,
        mtu: 1500,
        ..NetConfig::default()
    };
    let svc = NetService::start_with_helper(dir.path(), &cfg, &sock, Arc::new(HostCallbacks::default()))
        .expect("connect NetService to jailed net-helper");
    svc.ping_helper().expect("PING RPC to jailed net-helper must succeed");

    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "jailed net-helper did not exit cleanly on SIGTERM: {status}");
    drop(svc);
}

#[test]
fn net_helper_tap_fd_relays_frames_inside_jail() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("net_tap_frames");
    let sock = dir.path().join("net-sup.sock");
    let (tap_end, peer_end) = UnixDatagram::pair().expect("UnixDatagram::pair");
    peer_end.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

    let mut helper = spawn_net_helper_with_tap_fd(&sock, &tap_end);
    drop(tap_end);
    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let bridge = NetHelperFrameBridge::connect(
        dir.path(),
        &sock,
        [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
        1500,
        false,
        Arc::new(|| {}),
    )
    .expect("connect NetHelperFrameBridge to jailed net-helper");

    assert!(bridge.send_frame(&[0x5a; 64]));
    let mut buf = [0u8; 128];
    let n = peer_end.recv(&mut buf).expect("receive guest frame from jailed net-helper");
    assert_eq!(&buf[..n], &[0x5a; 64]);

    peer_end.send(&[0x34; 80]).expect("send peer frame into jailed net-helper");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !bridge.has_rx_frames() {
        assert!(Instant::now() < deadline, "timed out waiting for RX frame from jailed net-helper");
        thread::sleep(Duration::from_millis(5));
    }
    let mut rx = Vec::new();
    assert!(bridge.recv_frame(&mut rx));
    assert_eq!(rx, [0x34; 80]);

    drop(bridge);
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "jailed net-helper did not exit cleanly on VMM EOF: {status}");
}

#[test]
fn net_helper_bridge_helper_handover_enters_jail_and_accepts_ping() {
    if !kernel_supports_strict_jail() || !Path::new("/usr/bin/python3").is_file() {
        return;
    }
    let dir = TempDir::new("net_br_helper");
    let sock = dir.path().join("net-sup.sock");
    let mock_helper = dir.path().join("mock-bridge-helper.py");
    let script = "\
#!/usr/bin/env python3
import array, socket, sys

fd_num = None
br_name = None
for arg in sys.argv[1:]:
    if arg.startswith('--fd='):
        fd_num = int(arg.split('=', 1)[1])
    elif arg.startswith('--br='):
        br_name = arg.split('=', 1)[1]
if fd_num is None or br_name != 'br10':
    sys.stderr.write(f'bad args: {sys.argv[1:]}\\n')
    sys.exit(2)

ctrl = socket.socket(fileno=fd_num)
a, b = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
ctrl.sendmsg([b'\\x00'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', [a.fileno()]))])
a.close()
b.close()
ctrl.detach()
";
    let text = mock_helper.with_extension("txt");
    fs::write(&text, script).expect("write mock bridge helper");
    assert!(Command::new("install").arg("-m700").args([&text, &mock_helper]).status().unwrap().success());
    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args([
                "net-helper",
                "--socket",
                sock.to_str().unwrap(),
                "--bridge",
                "br10",
                "--bridge-helper",
                mock_helper.to_str().unwrap(),
                "--queues",
                "1",
                "--mtu",
                "1500",
            ])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn net-helper with --bridge-helper"),
    );

    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let cfg = NetConfig { num_queues: 1, mtu: 1500, ..NetConfig::default() };
    let svc = NetService::start_with_helper(dir.path(), &cfg, &sock, Arc::new(HostCallbacks::default()))
        .expect("connect NetService via --bridge-helper");
    svc.ping_helper().expect("PING RPC to bridge-helper net-helper must succeed");

    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "bridge-helper net-helper did not exit cleanly on SIGTERM: {status}");
    drop(svc);
}

#[test]
fn net_helper_rejects_uninherited_tap_fd_before_arming_signal_pipe() {
    let dir = TempDir::new("net_bad_tap_fd");
    for bad_fd in [3i32, 4i32] {
        let sock = dir.path().join(format!("net-bad-{bad_fd}.sock"));
        let mut cmd = Command::new(HELPER_BIN);
        cmd.args(["net-helper", "--socket", sock.to_str().unwrap(), "--tap-fd", &bad_fd.to_string()])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // SAFETY: `pre_exec` performs only async-signal-safe `close_range` so FDs >= 3
        // are guaranteed closed at `guesthouse-kosm-helper` entry (matching an uninherited FD).
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                );
                Ok(())
            });
        }

        let out = cmd.output().expect("run net-helper with uninherited --tap-fd");
        assert!(!out.status.success(), "net-helper --tap-fd {bad_fd} without inherited FD must fail");
        assert!(
            out.status.code().is_some(),
            "net-helper --tap-fd {bad_fd} must exit cleanly without signal/abort: {:?}",
            out.status
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("--tap-fd {bad_fd}")) && stderr.contains("not a valid open descriptor"),
            "unexpected stderr for --tap-fd {bad_fd}:\n{stderr}"
        );
        assert!(!sock.exists(), "socket must not be created when --tap-fd {bad_fd} fails validation");
    }
}

struct GuestNetShm {
    ptr: *mut u8,
    len: usize,
    tx_arena_head: u32,
}

impl GuestNetShm {
    pub(super) fn map(fd: RawFd) -> Self {
        let len = KOSM_BUS_BAR4_NET_SIZE as usize;
        // SAFETY: mapping our anonymous net SHM fd for test verification.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap net shm failed");
        // SAFETY: page 0 holds `KosmNetHeader`.
        let hdr = unsafe { &*ptr.cast::<KosmNetHeader>() };
        assert_eq!(hdr.magic.load(Ordering::Acquire), KOSM_NET_MAGIC);
        Self { ptr: ptr.cast(), len, tx_arena_head: 0 }
    }

    fn hdr(&self) -> &KosmNetHeader {
        // SAFETY: page 0 holds `KosmNetHeader`.
        unsafe { &*self.ptr.cast::<KosmNetHeader>() }
    }

    pub(super) fn ring_hdr(&self, off: u32) -> &KosmRingHdr {
        // SAFETY: `off` points to an 8-byte-aligned `KosmRingHdr` inside the 16 MiB mapping.
        unsafe { &*self.ptr.add(off as usize).cast::<KosmRingHdr>() }
    }

    fn ring_ctrl(&self, ring_off: u32) -> &KosmNetRingCtrl {
        // SAFETY: `ring_off + KOSM_NET_RING_CTRL_OFF` is aligned inside the 16 MiB mapping.
        unsafe { &*self.ptr.add((ring_off + KOSM_NET_RING_CTRL_OFF) as usize).cast::<KosmNetRingCtrl>() }
    }

    fn send_tx(&mut self, svc: &NetService, frame: &[u8]) -> bool {
        let tx_ring_off = self.hdr().tx_ring_off[0].load(Ordering::Relaxed);
        let tx_arena_off = self.hdr().tx_arena_off[0].load(Ordering::Relaxed);
        let arena_size = self.hdr().tx_arena_size.load(Ordering::Relaxed);
        let cap = u64::from(KOSM_NET_RING_ENTRIES);
        let head = self.ring_hdr(tx_ring_off).head.load(Ordering::Relaxed);
        let tail = self.ring_hdr(tx_ring_off).tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= cap {
            return false;
        }
        let aligned = ((frame.len() + 63) & !63) as u32;
        let arena_tail = self.ring_ctrl(tx_ring_off).arena_tail.load(Ordering::Acquire);
        let (data_off, arena_next, wrapped) = if self.tx_arena_head + aligned < arena_size {
            let next = self.tx_arena_head + aligned;
            if self.tx_arena_head < arena_tail && next >= arena_tail {
                return false;
            }
            (self.tx_arena_head, next, false)
        } else {
            if aligned >= arena_tail {
                return false;
            }
            (0, aligned, true)
        };
        // SAFETY: copying `frame` into producer-owned arena span inside 16 MiB SHM.
        unsafe {
            std::ptr::copy_nonoverlapping(
                frame.as_ptr(),
                self.ptr.add((tx_arena_off + data_off) as usize),
                frame.len(),
            );
        }
        let desc = KosmNetDesc {
            data_off,
            data_len: frame.len() as u32,
            arena_next,
            flags: if wrapped { KOSM_NET_DESC_F_WRAPPED } else { 0 },
            ..Default::default()
        };
        let slot = (head & (cap - 1)) as usize;
        let desc_off = (tx_ring_off + KOSM_NET_RING_DESC_OFF) as usize + slot * size_of::<KosmNetDesc>();
        // SAFETY: publishing descriptor into ring slot before releasing `head`.
        unsafe { std::ptr::write_volatile(self.ptr.add(desc_off).cast::<KosmNetDesc>(), desc) };
        self.tx_arena_head = arena_next;
        let ring = self.ring_hdr(tx_ring_off);
        ring.head.store(head.wrapping_add(1), Ordering::Release);
        fence(Ordering::SeqCst);
        if ring.cons_sleeping.load(Ordering::Acquire) != 0 {
            svc.kick_doorbell(0);
        }
        true
    }

    fn try_recv_rx(&self, svc: &NetService) -> Option<(Vec<u8>, u16)> {
        let hdr = self.hdr();
        let arena_size = hdr.rx_arena_size.load(Ordering::Relaxed);
        let mask = u64::from(KOSM_NET_RING_ENTRIES) - 1;
        let rx_ring_off = hdr.rx_ring_off[0].load(Ordering::Relaxed);
        let rx_arena_off = hdr.rx_arena_off[0].load(Ordering::Relaxed);
        let ring = self.ring_hdr(rx_ring_off);
        let ctrl = self.ring_ctrl(rx_ring_off);
        let tail = ring.tail.load(Ordering::Relaxed);
        let head = ring.head.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let desc_off = (rx_ring_off + KOSM_NET_RING_DESC_OFF) as usize
            + (tail & mask) as usize * size_of::<KosmNetDesc>();
        // SAFETY: reading host-published RX descriptor within bounds.
        let desc = unsafe { std::ptr::read_volatile(self.ptr.add(desc_off).cast::<KosmNetDesc>()) };
        assert!(desc.data_off + desc.data_len <= arena_size);
        let mut out = vec![0u8; desc.data_len as usize];
        // SAFETY: copying completed RX frame bytes out of mapped SHM.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.ptr.add((rx_arena_off + desc.data_off) as usize),
                out.as_mut_ptr(),
                desc.data_len as usize,
            );
        }
        ctrl.arena_tail.store(desc.arena_next, Ordering::Release);
        ring.tail.store(tail.wrapping_add(1), Ordering::Release);
        fence(Ordering::SeqCst);
        if ring.prod_sleeping.load(Ordering::Acquire) != 0 {
            svc.kick_doorbell(4);
        }
        Some((out, desc.flags))
    }

    fn recv_rx_timeout(&self, svc: &NetService, timeout: Duration) -> Option<(Vec<u8>, u16)> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(pkt) = self.try_recv_rx(svc) {
                return Some(pkt);
            }
            thread::sleep(Duration::from_millis(2));
        }
        None
    }
}

impl Drop for GuestNetShm {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` were returned by `mmap`.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

fn rfc1071_checksum_add(mut sum: u32, data: &[u8]) -> u32 {
    let (chunks, remainder) = data.as_chunks::<2>();
    for &c in chunks {
        sum = sum.wrapping_add(u32::from(u16::from_be_bytes(c)));
    }
    if let Some(&b) = remainder.first() {
        sum = sum.wrapping_add(u32::from(b) << 8);
    }
    sum
}

fn rfc1071_checksum_finish(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn build_dhcp_frame(guest_mac: [u8; 6], msg_type: u8, xid: [u8; 4]) -> Vec<u8> {
    let mut dhcp = vec![0u8; 250];
    dhcp[0] = 1; // BOOTREQUEST
    dhcp[1] = 1; // Ethernet
    dhcp[2] = 6; // HLEN
    dhcp[4..8].copy_from_slice(&xid);
    dhcp[28..34].copy_from_slice(&guest_mac);
    dhcp[236..244].copy_from_slice(&[0x63, 0x82, 0x53, 0x63, 53, 1, msg_type, 255]);

    let udp_len = (8 + dhcp.len()) as u16;
    let ip_len = 20 + udp_len;
    let mut frame = vec![0u8; 14 + usize::from(ip_len)];
    frame[0..6].copy_from_slice(&[0xff; 6]);
    frame[6..12].copy_from_slice(&guest_mac);
    frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

    let ip = &mut frame[14..34];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&ip_len.to_be_bytes());
    ip[4..6].copy_from_slice(&1u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 17; // UDP
    ip[12..16].copy_from_slice(&[0, 0, 0, 0]);
    ip[16..20].copy_from_slice(&[255, 255, 255, 255]);
    let ip_csum = rfc1071_checksum_finish(rfc1071_checksum_add(0, ip));
    ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    let udp = &mut frame[34..];
    udp[0..2].copy_from_slice(&68u16.to_be_bytes());
    udp[2..4].copy_from_slice(&67u16.to_be_bytes());
    udp[4..6].copy_from_slice(&udp_len.to_be_bytes());
    udp[8..].copy_from_slice(&dhcp);
    let mut sum = 0u32;
    sum = rfc1071_checksum_add(sum, &[0, 0, 0, 0]);
    sum = rfc1071_checksum_add(sum, &[255, 255, 255, 255]);
    sum = sum.wrapping_add(17u32).wrapping_add(u32::from(udp_len));
    sum = rfc1071_checksum_add(sum, udp);
    let udp_csum = match rfc1071_checksum_finish(sum) {
        0 => 0xffff,
        c => c,
    };
    udp[6..8].copy_from_slice(&udp_csum.to_be_bytes());
    frame
}

fn build_tcp_syn_frame(
    guest_mac: [u8; 6],
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
) -> Vec<u8> {
    const GW_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
    let ip_len: u16 = 40; // 20 IPv4 + 20 TCP
    let mut frame = vec![0u8; 14 + usize::from(ip_len)];
    frame[0..6].copy_from_slice(&GW_MAC);
    frame[6..12].copy_from_slice(&guest_mac);
    frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

    let ip = &mut frame[14..34];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&ip_len.to_be_bytes());
    ip[4..6].copy_from_slice(&2u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 6; // TCP
    ip[12..16].copy_from_slice(&src_ip.octets());
    ip[16..20].copy_from_slice(&dst_ip.octets());
    let ip_csum = rfc1071_checksum_finish(rfc1071_checksum_add(0, ip));
    ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    let tcp = &mut frame[34..54];
    tcp[0..2].copy_from_slice(&src_port.to_be_bytes());
    tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    tcp[4..8].copy_from_slice(&0x1020_3040u32.to_be_bytes()); // seq
    tcp[12] = 0x50; // data offset = 5 (20 bytes)
    tcp[13] = 0x02; // SYN
    tcp[14..16].copy_from_slice(&65535u16.to_be_bytes()); // window
    let mut sum = 0u32;
    sum = rfc1071_checksum_add(sum, &src_ip.octets());
    sum = rfc1071_checksum_add(sum, &dst_ip.octets());
    sum = sum.wrapping_add(6u32).wrapping_add(20u32);
    sum = rfc1071_checksum_add(sum, tcp);
    let tcp_csum = rfc1071_checksum_finish(sum);
    tcp[16..18].copy_from_slice(&tcp_csum.to_be_bytes());
    frame
}

fn build_arp_request_frame(guest_mac: [u8; 6], spa: Ipv4Addr, tpa: Ipv4Addr) -> [u8; 42] {
    let mut f = [0u8; 42];
    f[0..6].copy_from_slice(&[0xff; 6]);
    f[6..12].copy_from_slice(&guest_mac);
    f[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    f[14..16].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
    f[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
    f[18] = 6;
    f[19] = 4;
    f[20..22].copy_from_slice(&1u16.to_be_bytes()); // ARP Request
    f[22..28].copy_from_slice(&guest_mac);
    f[28..32].copy_from_slice(&spa.octets());
    f[38..42].copy_from_slice(&tpa.octets());
    f
}

fn find_bindable_non_loopback_host_listener() -> Option<(Ipv4Addr, TcpListener)> {
    let policy = EgressPolicy::new(false);
    for ip in policy.host_interface_ips() {
        let IpAddr::V4(v4) = ip else { continue };
        let o = v4.octets();
        if v4.is_loopback()
            || v4.is_unspecified()
            || v4.is_link_local()
            || v4.is_multicast()
            || v4.is_broadcast()
            || (o[0] == 10 && o[1] == 0 && o[2] == 2)
        {
            continue;
        }
        if let Ok(listener) = TcpListener::bind((v4, 0))
            && listener.set_nonblocking(true).is_ok()
        {
            return Some((v4, listener));
        }
    }
    None
}

#[test]
fn net_helper_nat_mode_enters_jail_and_enforces_egress_isolation() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("net_nat_jail");
    let sock = dir.path().join("net-sup.sock");
    let guest_mac = [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc];

    // Bind host listeners BEFORE launching NAT helper: 127.0.0.1 plus a real non-loopback host
    // interface IP (if present on this host).
    let loopback_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback listener");
    loopback_listener.set_nonblocking(true).expect("set loopback nonblocking");
    let loopback_port = loopback_listener.local_addr().unwrap().port();
    let host_iface = find_bindable_non_loopback_host_listener();

    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args([
                "net-helper",
                "--socket",
                sock.to_str().unwrap(),
                "--mac",
                "52:54:00:aa:bb:cc",
                "--queues",
                "1",
                "--mtu",
                "1500",
                "--host-loopback",
                "0",
            ])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn guesthouse-kosm-helper net-helper in NAT mode"),
    );

    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    assert_eq!(fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let rx_irqs = Arc::new(AtomicU64::new(0));
    let irqs_cb = Arc::clone(&rx_irqs);
    let callbacks = Arc::new(HostCallbacks {
        raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
            if (u32::from(KOSM_BUS_MSIX_NET_RX_BASE)..u32::from(KOSM_BUS_MSIX_NET_TX_BASE)).contains(&vec) {
                irqs_cb.fetch_add(1, Ordering::AcqRel);
            }
        })),
        ..HostCallbacks::default()
    });
    let cfg =
        NetConfig { mac: guest_mac, num_queues: 1, mtu: 1500, host_loopback: false, ..NetConfig::default() };
    let svc = NetService::start_with_helper(dir.path(), &cfg, &sock, callbacks)
        .expect("connect NetService to jailed NAT net-helper");
    svc.ping_helper().expect("PING RPC to jailed NAT net-helper must succeed");

    let mut shm = GuestNetShm::map(svc.shm_fd());

    // 1. Drive a real DHCPv4 DISCOVER -> OFFER + REQUEST -> ACK roundtrip inside the jailed helper.
    assert!(shm.send_tx(&svc, &build_dhcp_frame(guest_mac, 1, [0x11, 0x22, 0x33, 0x44])));
    let (offer, flags) = shm.recv_rx_timeout(&svc, Duration::from_secs(3)).expect("expected DHCPOFFER");
    assert_ne!(flags & KOSM_NET_DESC_F_DATA_VALID, 0);
    let dhcp_offer = &offer[14 + 28..];
    assert_eq!(dhcp_offer[0], 2);
    assert_eq!(&dhcp_offer[4..8], &[0x11, 0x22, 0x33, 0x44]);
    assert_eq!(&dhcp_offer[16..20], &[10, 0, 2, 15]);
    assert_eq!(&dhcp_offer[20..24], &[10, 0, 2, 2]);

    assert!(shm.send_tx(&svc, &build_dhcp_frame(guest_mac, 3, [0xaa, 0xbb, 0xcc, 0xdd])));
    let (ack, _) = shm.recv_rx_timeout(&svc, Duration::from_secs(3)).expect("expected DHCPACK");
    let dhcp_ack = &ack[14 + 28..];
    assert_eq!(&dhcp_ack[4..8], &[0xaa, 0xbb, 0xcc, 0xdd]);
    assert_eq!(&dhcp_ack[16..20], &[10, 0, 2, 15]);
    assert_eq!((dhcp_ack[240], dhcp_ack[242]), (53, 5));

    let irq_deadline = Instant::now() + Duration::from_secs(2);
    while rx_irqs.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < irq_deadline, "jailed NAT helper did not deliver RX MSI-X");
        thread::sleep(Duration::from_millis(2));
    }

    // 2. Send guest TCP SYNs toward 127.0.0.1, virtual gateway 10.0.2.2, and any real non-loopback
    //    host interface IP. EgressPolicy (populated from the pre-bind snapshot) must drop all of them
    //    cleanly under Landlock + `kosm_net_helper` seccomp without touching netlink or crashing.
    let guest_ip = Ipv4Addr::new(10, 0, 2, 15);
    assert!(
        shm.send_tx(
            &svc,
            &build_tcp_syn_frame(guest_mac, guest_ip, Ipv4Addr::LOCALHOST, 40001, loopback_port)
        )
    );
    assert!(shm.send_tx(
        &svc,
        &build_tcp_syn_frame(guest_mac, guest_ip, Ipv4Addr::new(10, 0, 2, 2), 40002, loopback_port)
    ));
    if let Some((host_ip, ref listener)) = host_iface {
        let host_port = listener.local_addr().unwrap().port();
        assert!(shm.send_tx(&svc, &build_tcp_syn_frame(guest_mac, guest_ip, host_ip, 40003, host_port)));
    }

    // Follow with a FIFO ARP barrier for 10.0.2.2 so we deterministically know the NAT engine
    // finished draining every preceding blocked TCP SYN frame.
    let arp_gw = build_arp_request_frame(guest_mac, guest_ip, Ipv4Addr::new(10, 0, 2, 2));
    assert!(shm.send_tx(&svc, &arp_gw));
    let (barrier_reply, _) = shm
        .recv_rx_timeout(&svc, Duration::from_secs(3))
        .expect("expected ARP reply barrier from jailed NAT helper");
    assert_eq!(
        u16::from_be_bytes([barrier_reply[12], barrier_reply[13]]),
        0x0806,
        "unexpected non-ARP frame (such as TCP SYN-ACK) arrived before ARP barrier"
    );

    thread::sleep(Duration::from_millis(50));
    assert!(
        shm.try_recv_rx(&svc).is_none(),
        "blocked TCP SYN probes must not produce any TCP SYN-ACK/RST RX frames"
    );
    assert_eq!(
        loopback_listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "EgressPolicy must block guest TCP SYN to 127.0.0.1 / 10.0.2.2 under --host-loopback 0"
    );
    if let Some((host_ip, ref listener)) = host_iface {
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "EgressPolicy must block guest TCP SYN to host interface IP {host_ip} under --host-loopback 0"
        );
    }

    // Confirm helper remained healthy and responsive after egress checks, then SIGTERM cleanly.
    svc.ping_helper().expect("PING RPC after egress probes must succeed");
    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "jailed NAT net-helper did not exit cleanly on SIGTERM: {status}");
    drop(shm);
    drop(svc);
}

#[test]
fn net_helper_guestfwd_requires_existing_socket_and_jails_cleanly_when_present() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("net_guestfwd_strict");
    let sock = dir.path().join("net-sup.sock");
    let missing = dir.path().join("missing-guestfwd.sock");

    // 1. Missing `--guestfwd` socket must fail cleanly without creating `net-sup.sock` or
    //    falling back to granting `Grant::Socket` on the parent directory.
    let bad = Command::new(HELPER_BIN)
        .args([
            "net-helper",
            "--socket",
            sock.to_str().unwrap(),
            "--guestfwd",
            &format!("10.0.2.100:80:{}", missing.display()),
        ])
        .env_remove("GUESTHOUSE_JAIL")
        .output()
        .expect("run net-helper with missing --guestfwd");
    assert!(!bad.status.success(), "missing --guestfwd socket must fail");
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("--guestfwd") && stderr.contains("must already exist"),
        "unexpected stderr for missing --guestfwd:\n{stderr}"
    );
    assert!(!sock.exists(), "net-sup.sock must not be created when --guestfwd validation fails");

    // 2. Pre-existing `--guestfwd` Unix socket enters `kosm_net_helper_with_guestfwd`, handles
    //    PING, and exits cleanly on SIGTERM.
    let target = dir.path().join("webdav.sock");
    let _target_listener = UnixListener::bind(&target).expect("bind guestfwd target");

    // Landlock can grant one Unix socket only from ABI 9. An older kernel gets a refusal.
    #[cfg(target_arch = "x86_64")]
    if guesthouse_jail::Support::probe().landlock_abi < 9 {
        let refused = Command::new(HELPER_BIN)
            .args(["net-helper", "--socket", sock.to_str().unwrap(), "--guestfwd"])
            .arg(format!("10.0.2.100:80:{}", target.display()))
            .env_remove("GUESTHOUSE_JAIL")
            .output()
            .expect("run net-helper with --guestfwd");
        assert!(!refused.status.success(), "--guestfwd must be refused below Landlock ABI 9");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("Landlock ABI >= 9"), "unexpected stderr:\n{stderr}");
        return;
    }

    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args([
                "net-helper",
                "--socket",
                sock.to_str().unwrap(),
                "--guestfwd",
                &format!("10.0.2.100:80:{}", target.display()),
            ])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn net-helper with existing --guestfwd"),
    );

    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let cfg = NetConfig { num_queues: 1, mtu: 1500, ..NetConfig::default() };
    let svc = NetService::start_with_helper(dir.path(), &cfg, &sock, Arc::new(HostCallbacks::default()))
        .expect("connect NetService to jailed guestfwd net-helper");
    svc.ping_helper().expect("PING RPC to jailed guestfwd net-helper must succeed");

    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "jailed guestfwd net-helper did not exit cleanly on SIGTERM: {status}");
    drop(svc);
}
