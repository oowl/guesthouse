// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! TCP over IPv6 through a running `NetService`, from a guest with an address of the NAT's prefix.

use super::*;

const GUEST_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x10, 0, 2, 0, 0, 0, 0x15);
const PATIENCE: Duration = Duration::from_secs(10);

struct Guest {
    svc: NetService,
    shm: GuestShm,
    dev: GuestSmolDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    started: Instant,
    next_port: u16,
    _dir: TempDir,
}

impl Guest {
    fn start(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        // The gateway's address then stands for the host's loopback, where a test server can listen.
        let cfg = NetConfig { host_loopback: true, ..NetConfig::default() };
        let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
        let shm = GuestShm::map(svc.shm_fd());
        let mut dev =
            GuestSmolDevice { mtu: cfg.mtu as usize, rx_queue: VecDeque::new(), tx_queue: VecDeque::new() };
        let iface = Self::iface(&mut dev);
        let sockets = SocketSet::new(Vec::new());
        Self { svc, shm, dev, iface, sockets, started: Instant::now(), next_port: 50_000, _dir: dir }
    }

    fn iface(dev: &mut GuestSmolDevice) -> Interface {
        let mac = EthernetAddress(NetConfig::default().mac);
        let config = IfaceConfig::new(HardwareAddress::Ethernet(mac));
        let mut iface = Interface::new(config, dev, SmolInstant::from_micros(0));
        iface.update_ip_addrs(|addrs| addrs.push(IpCidr::new(IpAddress::Ipv6(GUEST_V6), 64)).unwrap());
        iface
    }

    /// The NAT forgets its connections, and the guest starts over with the address it had.
    fn reset(&mut self) {
        let ring = self.shm.hdr().tx_ring_off[0].load(Ordering::Relaxed);
        let epoch = self.shm.ring_hdr(ring).epoch.load(Ordering::Acquire);
        self.svc.reset();
        let end = Instant::now() + PATIENCE;
        while self.shm.ring_hdr(ring).epoch.load(Ordering::Acquire) == epoch {
            assert!(Instant::now() < end, "the reset never came");
            thread::sleep(Duration::from_millis(1));
        }
        self.shm = GuestShm::map(self.svc.shm_fd());
        self.dev.rx_queue.clear();
        self.iface = Self::iface(&mut self.dev);
        self.sockets = SocketSet::new(Vec::new());
    }

    fn connect(&mut self, port: u16) -> smoltcp::iface::SocketHandle {
        let buffer = || tcp::SocketBuffer::new(vec![0u8; 65_536]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        self.next_port += 1;
        let remote = IpEndpoint::new(IpAddress::Ipv6(GW_IPV6_ULA), port);
        socket.connect(self.iface.context(), remote, self.next_port).unwrap();
        self.sockets.add(socket)
    }

    /// Runs the guest's network until `done` says so, or fails.
    fn run(&mut self, what: &str, mut done: impl FnMut(&mut SocketSet) -> bool) {
        let end = Instant::now() + PATIENCE;
        while !done(&mut self.sockets) {
            assert!(Instant::now() < end, "{what}");
            while let Some((_, frame, _)) = self.shm.try_recv_rx(&self.svc) {
                self.dev.rx_queue.push_back(frame);
            }
            let now = SmolInstant::from_micros(self.started.elapsed().as_micros() as i64);
            self.iface.poll(now, &mut self.dev, &mut self.sockets);
            while let Some(frame) = self.dev.tx_queue.pop_front() {
                assert!(self.shm.send_tx(&self.svc, 0, &frame, 0, 0));
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Sends a request, reads the answer to its end, and closes after the server has.
    fn ask(&mut self, port: u16, request: &[u8]) -> Vec<u8> {
        let handle = self.connect(port);
        self.run("the connection opens", |s| s.get_mut::<tcp::Socket>(handle).may_send());
        let (mut sent, mut answer) = (0, Vec::new());
        self.run("the answer comes to its end", |s| {
            let socket = s.get_mut::<tcp::Socket>(handle);
            if sent < request.len() && socket.can_send() {
                sent += socket.send_slice(&request[sent..]).unwrap();
            }
            if socket.can_recv() {
                socket.recv(|data| (data.len(), answer.extend_from_slice(data))).unwrap();
            }
            sent == request.len() && !socket.may_recv()
        });
        self.sockets.get_mut::<tcp::Socket>(handle).close();
        self.run("both ends are closed", |s| {
            matches!(s.get_mut::<tcp::Socket>(handle).state(), TcpState::Closed | TcpState::TimeWait)
        });
        answer
    }
}

/// Reads `size` bytes from each connection, sends them back and closes first, then waits for the
/// guest's own end.
fn echo_server(size: usize, connections: usize) -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let served = thread::spawn(move || {
        for _ in 0..connections {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(PATIENCE)).unwrap();
            let mut data = vec![0u8; size];
            stream.read_exact(&mut data).unwrap();
            stream.write_all(&data).unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            assert_eq!(stream.read(&mut [0u8; 1]).unwrap(), 0, "the guest closes its end");
        }
    });
    (port, served)
}

#[test]
fn an_ipv6_connection_carries_data_both_ways_and_closes() {
    let request: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (port, served) = echo_server(request.len(), 1);
    let mut guest = Guest::start("v6_tcp");
    assert!(guest.ask(port, &request) == request, "the data comes back as it was sent");
    served.join().unwrap();
}

/// A guest has the same address after a restart, so nothing else tells the NAT to look again.
#[test]
fn ipv6_connections_work_again_after_a_reset() {
    let (port, served) = echo_server(5, 2);
    let mut guest = Guest::start("v6_reset");
    assert_eq!(guest.ask(port, b"first"), b"first");
    guest.reset();
    assert_eq!(guest.ask(port, b"again"), b"again");
    served.join().unwrap();
}
