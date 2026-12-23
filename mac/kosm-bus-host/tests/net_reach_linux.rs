// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! How far a guest gets through a jailed `net-helper`, on real interfaces: held to one of them
//! (`--only-through`), with the host's forwards only (`--restrict 1`), and as a check of the test
//! itself, not held to anything.
//!
//! `two_networks.py` makes a VPN and a normal network with namespaces, which needs no privileges.
//! A kernel that allows no user namespaces skips these tests, and says so.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kosm_bus_host::net::NetHelperFrameBridge;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv6Address};

const HELPER_BIN: &str = env!("CARGO_BIN_EXE_guesthouse-kosm-helper");
const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/two_networks.py");
const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x67, 0x68, 0x01];
/// The far end of the VPN, and an address on the internet that both networks lead to.
const VPN_PEER: Ipv4Addr = Ipv4Addr::new(10, 9, 0, 2);
const VPN_PEER_6: Ipv6Addr = Ipv6Addr::new(0xfd09, 0, 0, 0, 0, 0, 0, 2);
const INTERNET: Ipv4Addr = Ipv4Addr::new(9, 9, 9, 9);
const INTERNET_6: Ipv6Addr = Ipv6Addr::new(0x2620, 0xfe, 0, 0, 0, 0, 0, 0xfe);
const NAME_SERVER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
const PATIENCE: Duration = Duration::from_secs(5);
/// How long something that must not happen is waited for.
const QUIET: Duration = Duration::from_millis(400);

/// Hands on what comes out of a program, on a thread, with a string to keep a part in.
fn in_parts(mut from: impl Read + Send + 'static, mut each: impl FnMut(&str, &mut String) + Send + 'static) {
    thread::spawn(move || {
        let (mut part, mut kept) = ([0u8; 4096], String::new());
        while let Ok(count @ 1..) = from.read(&mut part) {
            each(&String::from_utf8_lossy(&part[..count]), &mut kept);
        }
    });
}

struct Networks {
    child: Child,
    stdin: Option<ChildStdin>,
    said: Arc<Mutex<Vec<String>>>,
    log: Arc<Mutex<String>>,
    folder: PathBuf,
}

impl Networks {
    /// The two networks with a helper in them, or `None` where they can't be made.
    fn start(helper_args: &[&str]) -> Option<Self> {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let folder = PathBuf::from(format!("/tmp/knreach_{}_{number}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let mut child = Command::new("unshare")
            .args(["-Urn", "python3", SCRIPT, HELPER_BIN, "net-helper", "--socket"])
            .arg(folder.join("net.sock"))
            .args(["--queues", "1", "--mtu", "1500"])
            .args(helper_args)
            .env_remove("GUESTHOUSE_JAIL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run unshare");
        let said = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::new(Mutex::new(String::new()));
        let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let lines = Arc::clone(&said);
        in_parts(stdout, move |text, rest: &mut String| {
            rest.push_str(text);
            while let Some((line, after)) = rest.split_once('\n') {
                lines.lock().unwrap().push(line.to_owned());
                *rest = after.to_owned();
            }
        });
        let kept = Arc::clone(&log);
        in_parts(stderr, move |text, _| kept.lock().unwrap().push_str(text));
        let stdin = child.stdin.take();
        let mut networks = Self { child, stdin, said, log, folder };
        let end = Instant::now() + PATIENCE;
        loop {
            if networks.said("ready") && networks.socket().exists() {
                return Some(networks);
            }
            let ended = networks.child.try_wait().unwrap().is_some();
            // Told apart from a mistake in the script, which must not pass for a skipped test.
            if networks.said("unavailable") || networks.log().contains("unshare: ") {
                let (said, log) = (networks.said.lock().unwrap().clone(), networks.log());
                eprintln!("SKIPPED: this PC can't make the networks: {said:?} {log}");
                return None;
            }
            assert!(!ended && Instant::now() < end, "the helper did not start: {}", networks.log());
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn socket(&self) -> PathBuf {
        self.folder.join("net.sock")
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn said(&self, start: &str) -> bool {
        self.said.lock().unwrap().iter().any(|line| line.starts_with(start))
    }

    /// How many frames the far end has seen come out of this network.
    fn seen(&self, interface: &str) -> usize {
        let start = format!("seen {interface} ");
        self.said.lock().unwrap().iter().filter(|line| line.starts_with(&start)).count()
    }

    fn tell(&mut self, command: &str) {
        writeln!(self.stdin.as_mut().unwrap(), "{command}").unwrap();
    }

    /// The answer to the last command of this name, once it's there.
    fn answer(&self, name: &str) -> Option<String> {
        let start = format!("did {name}");
        let said = self.said.lock().unwrap();
        said.iter().rev().find_map(|line| Some(line.strip_prefix(&start)?.trim().to_owned()))
    }
}

impl Drop for Networks {
    fn drop(&mut self) {
        // The script ends the helper once its commands end.
        drop(self.stdin.take());
        let end = Instant::now() + PATIENCE;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.folder);
    }
}

struct Wire(NetHelperFrameBridge);
struct Received(Vec<u8>);
struct Sent<'a>(&'a NetHelperFrameBridge);

impl RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Sent<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0u8; len];
        let result = f(&mut frame);
        self.0.send_frame(&frame);
        result
    }
}

impl Device for Wire {
    type RxToken<'a> = Received;
    type TxToken<'a> = Sent<'a>;

    fn receive(&mut self, _: SmolInstant) -> Option<(Received, Sent<'_>)> {
        let mut frame = Vec::new();
        let received = self.0.recv_frame(&mut frame);
        received.then_some((Received(frame), Sent(&self.0)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<Sent<'_>> {
        Some(Sent(&self.0))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = 1514;
        capabilities
    }
}

/// A guest that has the address it's given and tries every way out, whatever DHCP told it.
struct Guest {
    wire: Wire,
    iface: Interface,
    sockets: SocketSet<'static>,
    next_port: u16,
    started: Instant,
}

impl Guest {
    fn connect(networks: &Networks) -> Self {
        let bridge = NetHelperFrameBridge::connect(
            &networks.folder,
            &networks.socket(),
            GUEST_MAC,
            1500,
            false,
            Arc::new(|| {}),
        )
        .unwrap_or_else(|err| panic!("connect to the helper: {err}: {}", networks.log()));
        let mut wire = Wire(bridge);
        let config = Config::new(EthernetAddress(GUEST_MAC).into());
        let mut iface = Interface::new(config, &mut wire, SmolInstant::from_millis(0));
        iface.update_ip_addrs(|addresses| {
            addresses.push(IpCidr::new(IpAddress::v4(10, 0, 2, 15), 24)).unwrap();
            addresses.push(IpCidr::new(IpAddress::v6(0xfd00, 0x10, 0, 2, 0, 0, 0, 0x15), 64)).unwrap();
        });
        iface.routes_mut().add_default_ipv4_route(Ipv4Address::new(10, 0, 2, 2)).unwrap();
        let router = Ipv6Address::new(0xfd00, 0x10, 0, 2, 0, 0, 0, 2);
        iface.routes_mut().add_default_ipv6_route(router).unwrap();
        Self { wire, iface, sockets: SocketSet::new(Vec::new()), next_port: 50_000, started: Instant::now() }
    }

    fn port(&mut self) -> u16 {
        self.next_port += 1;
        self.next_port
    }

    /// Runs the guest's network until `done` gives something or the time is up.
    fn run<T>(&mut self, time: Duration, mut done: impl FnMut(&mut SocketSet) -> Option<T>) -> Option<T> {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.wire.0.arm_rx_irq();
            let now = SmolInstant::from_micros(self.started.elapsed().as_micros() as i64);
            self.iface.poll(now, &mut self.wire, &mut self.sockets);
            if let Some(found) = done(&mut self.sockets) {
                return Some(found);
            }
            thread::sleep(Duration::from_millis(1));
        }
        None
    }

    fn udp_socket(&mut self, port: u16) -> SocketHandle {
        let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 4096]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket.bind(port).unwrap();
        self.sockets.add(socket)
    }

    fn tcp_socket(&mut self) -> SocketHandle {
        let buffer = || tcp::SocketBuffer::new(vec![0; 4096]);
        self.sockets.add(tcp::Socket::new(buffer(), buffer()))
    }

    /// What comes back for a datagram, if anything does in this time.
    fn ask_udp(&mut self, to: impl Into<IpAddr>, port: u16, data: &[u8], time: Duration) -> Option<Vec<u8>> {
        let own_port = self.port();
        let handle = self.udp_socket(own_port);
        let remote = IpEndpoint::new(to.into().into(), port);
        self.sockets.get_mut::<udp::Socket>(handle).send_slice(data, remote).unwrap();
        let answer = self.run(time, |sockets| {
            sockets.get_mut::<udp::Socket>(handle).recv().ok().map(|(data, _)| data.to_vec())
        });
        self.sockets.remove(handle);
        answer
    }

    fn ask_name(&mut self, time: Duration) -> Option<Vec<u8>> {
        // example.org, type A.
        let question =
            b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03org\x00\x00\x01\x00\x01";
        self.ask_udp(NAME_SERVER, 53, question, time)
    }

    /// Connects and waits for the peer's greeting.
    fn open_tcp(&mut self, to: impl Into<IpAddr>, time: Duration) -> (SocketHandle, Option<Vec<u8>>) {
        let handle = self.tcp_socket();
        let own_port = self.port();
        let remote = IpEndpoint::new(to.into().into(), 7777);
        let socket = self.sockets.get_mut::<tcp::Socket>(handle);
        socket.connect(self.iface.context(), remote, own_port).unwrap();
        let greeting = self.run(time, |sockets| read_tcp(sockets, handle));
        (handle, greeting)
    }

    /// Tries every way out, and gives what came back from any.
    fn try_everything(&mut self, to: Ipv4Addr) -> Vec<Vec<u8>> {
        let udp = self.ask_udp(to, 7777, b"out", QUIET);
        let name = self.ask_name(QUIET);
        let (handle, tcp) = self.open_tcp(to, QUIET);
        self.sockets.remove(handle);
        [udp, name, tcp].into_iter().flatten().collect()
    }

    /// The options of the answer to a DHCP discover.
    fn dhcp_options(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut discover = vec![0u8; 244];
        discover[..4].copy_from_slice(&[1, 1, 6, 0]);
        discover[28..34].copy_from_slice(&GUEST_MAC);
        discover[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
        discover[240..244].copy_from_slice(&[53, 1, 1, 255]);
        let handle = self.udp_socket(68);
        let server = IpEndpoint::new(IpAddress::v4(10, 0, 2, 2), 67);
        self.sockets.get_mut::<udp::Socket>(handle).send_slice(&discover, server).unwrap();
        let offer = self
            .run(PATIENCE, |sockets| {
                sockets.get_mut::<udp::Socket>(handle).recv().ok().map(|(data, _)| data.to_vec())
            })
            .expect("an offer");
        self.sockets.remove(handle);
        assert_eq!(offer[16..20], [10, 0, 2, 15]);
        let mut options = Vec::new();
        let mut rest = &offer[240..];
        while let [code @ 1..=254, length, more @ ..] = rest {
            let (value, after) = more.split_at(usize::from(*length));
            options.push((*code, value.to_vec()));
            rest = after;
        }
        options
    }

    /// Whether a router solicitation is answered, which would give the guest IPv6.
    fn has_ipv6_router(&mut self) -> bool {
        let source = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0x50, 0x54, 0, 0xff, 0xfe, 0x67, 0x68, 1];
        let mut frame = vec![0x33, 0x33, 0, 0, 0, 2];
        frame.extend(GUEST_MAC);
        frame.extend([0x86, 0xdd, 0x60, 0, 0, 0, 0, 8, 58, 255]);
        frame.extend(source);
        frame.extend([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        frame.extend([133, 0, 0, 0, 0, 0, 0, 0]);
        assert!(self.wire.0.send_frame(&frame));
        let end = Instant::now() + QUIET;
        let mut answer = Vec::new();
        while Instant::now() < end {
            self.wire.0.arm_rx_irq();
            if self.wire.0.recv_frame(&mut answer) && answer[12..14] == [0x86, 0xdd] {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }
}

fn read_tcp(sockets: &mut SocketSet, handle: SocketHandle) -> Option<Vec<u8>> {
    let socket = sockets.get_mut::<tcp::Socket>(handle);
    if !socket.can_recv() {
        return None;
    }
    socket.recv(|data| (data.len(), data.to_vec())).ok()
}

fn has(options: &[(u8, Vec<u8>)], code: u8) -> bool {
    options.iter().any(|(found, _)| *found == code)
}

const ROUTER: u8 = 3;
const NAME_SERVERS: u8 = 6;

/// Without this, a test that finds nothing on the normal network would prove nothing.
#[test]
fn a_guest_held_to_nothing_goes_out_by_the_normal_route() {
    let Some(networks) = Networks::start(&[]) else { return };
    let mut guest = Guest::connect(&networks);
    assert!(networks.log().is_empty(), "{}", networks.log());
    guest.ask_udp(INTERNET, 7777, b"out", QUIET);
    let wan = networks.seen("wan1");
    assert!(wan > 0, "{:?}", networks.said.lock().unwrap());
    guest.open_tcp(INTERNET, QUIET);
    assert!(networks.seen("wan1") > wan);
    // The guest looks for its router first, and only asks again after a second.
    guest.ask_udp(INTERNET_6, 7777, b"out", Duration::from_secs(2));
    assert!(networks.said("seen wan1 udp6"));
    guest.open_tcp(INTERNET_6, QUIET);
    assert!(networks.said("seen wan1 tcp6"));
    assert!(guest.has_ipv6_router());
    let options = guest.dhcp_options();
    assert!(has(&options, ROUTER) && has(&options, NAME_SERVERS));
}

#[test]
fn a_held_guest_only_goes_through_its_interface_and_is_cut_off_with_it() {
    let words = ["--only-through", "vpn0", "--dns", "10.9.0.2"];
    let Some(mut networks) = Networks::start(&words) else { return };
    let mut guest = Guest::connect(&networks);

    // Everything works through the VPN, the names too, which are asked of its own server.
    assert_eq!(guest.ask_udp(VPN_PEER, 7777, b"out", PATIENCE).as_deref(), Some(&b"echo out"[..]));
    let answer = guest.ask_name(PATIENCE).expect("the VPN's name server answers");
    assert_eq!(answer[..3], [0x12, 0x34, 0x81]);
    let (open, greeting) = guest.open_tcp(VPN_PEER, PATIENCE);
    assert_eq!(greeting.as_deref(), Some(&b"hello"[..]));

    // The internet's address has its route on the other network, and still goes this way.
    let vpn = networks.seen("vpn1");
    guest.try_everything(INTERNET);
    assert!(networks.seen("vpn1") > vpn);
    assert!(!guest.has_ipv6_router(), "no IPv6 unless told");
    assert_eq!(networks.seen("wan1"), 0, "{:?}", networks.said.lock().unwrap());

    // The interface goes away: nothing finds another way, not even what was open.
    networks.tell("cut");
    guest.run(PATIENCE, |_| networks.answer("cut")).expect("the interface goes");
    let _ = guest.sockets.get_mut::<tcp::Socket>(open).send_slice(b"still here?");
    for to in [VPN_PEER, INTERNET] {
        assert!(guest.try_everything(to).is_empty());
    }
    assert_eq!(networks.seen("wan1"), 0, "{:?}", networks.said.lock().unwrap());
    let told = networks.log().matches("vpn0 went away").count();
    assert_eq!(told, 1, "said once: {}", networks.log());

    // One that comes back under the same name works for the host, and isn't the guest's.
    networks.tell("mend");
    let mended = guest.run(PATIENCE, |_| networks.answer("mend")).expect("the interface comes back");
    assert_eq!(mended, "echo mended");
    assert!(guest.try_everything(VPN_PEER).is_empty());
    assert_eq!(networks.seen("wan1"), 0);
}

#[test]
fn a_held_guests_ipv6_is_cut_with_the_interface_too() {
    let words = ["--only-through", "vpn0", "--dns", "10.9.0.2", "--ipv6", "1"];
    let Some(mut networks) = Networks::start(&words) else { return };
    let mut guest = Guest::connect(&networks);
    assert!(guest.has_ipv6_router());
    assert_eq!(guest.ask_udp(VPN_PEER_6, 7777, b"out", PATIENCE).as_deref(), Some(&b"echo out"[..]));
    let (open, greeting) = guest.open_tcp(VPN_PEER_6, PATIENCE);
    assert_eq!(greeting.as_deref(), Some(&b"hello"[..]));
    // Its default route is on the other network, and still it goes this way.
    guest.ask_udp(INTERNET_6, 7777, b"out", QUIET);
    assert_eq!(guest.open_tcp(INTERNET_6, QUIET).1, None);
    assert_eq!(networks.seen("wan1"), 0, "{:?}", networks.said.lock().unwrap());

    networks.tell("cut");
    guest.run(PATIENCE, |_| networks.answer("cut")).expect("the interface goes");
    let _ = guest.sockets.get_mut::<tcp::Socket>(open).send_slice(b"still here?");
    for to in [VPN_PEER_6, INTERNET_6] {
        assert_eq!(guest.ask_udp(to, 7777, b"out", QUIET), None);
        assert_eq!(guest.open_tcp(to, QUIET).1, None);
    }
    // The helper closes its end with the peer's greeting unread, and has nobody to tell.
    drop(guest);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(networks.seen("wan1"), 0, "{:?}", networks.said.lock().unwrap());
}

/// The kernel looks for an IPv6 route by the source address an open connection has, where the
/// interface could be a mere wish. For a socket bound to one it isn't, which the helper relies on.
/// One that isn't bound does move to the other network, or this would show nothing.
#[test]
fn an_open_ipv6_connection_moves_to_the_other_network_only_if_it_is_not_bound() {
    for (kind, moves) in [("bound", false), ("free", true)] {
        let Some(mut networks) = Networks::start(&[]) else { return };
        let mut wait = |command: &str, name: &str| {
            networks.tell(command);
            let end = Instant::now() + PATIENCE;
            while networks.answer(name).is_none() {
                assert!(Instant::now() < end, "{command}: {}", networks.log());
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&format!("probe {kind}"), "probe");
        wait("cut", "cut");
        wait("send", "send");
        // Long enough for the kernel to send it again a few times.
        thread::sleep(Duration::from_secs(2));
        assert_eq!(networks.said("seen wan1 tcp6"), moves, "{kind}: {:?}", networks.said.lock().unwrap());
    }
}

/// The helper can't look its host's addresses up any more once it's confined.
#[test]
fn an_address_the_host_gets_later_is_kept_from_the_guest_too() {
    let held = ["--only-through", "vpn0", "--dns", "10.9.0.2", "--ipv6", "1"];
    for words in [&[][..], &held] {
        let Some(mut networks) = Networks::start(words) else { return };
        let mut guest = Guest::connect(&networks);
        networks.tell("address");
        guest.run(PATIENCE, |_| networks.answer("address")).expect("the host gets an address");
        let (v4, v6) = (Ipv4Addr::new(10, 7, 0, 7), Ipv6Addr::new(0xfd07, 0, 0, 0, 0, 0, 0, 7));
        assert_eq!(guest.open_tcp(v4, QUIET).1, None, "{words:?}");
        assert_eq!(guest.open_tcp(v6, QUIET).1, None, "{words:?}");
        // Others still answer, and are looked at the same way.
        let (_, greeting) = guest.open_tcp(VPN_PEER, PATIENCE);
        assert_eq!(greeting.as_deref(), Some(&b"hello"[..]), "{words:?}: {}", networks.log());
    }
}

#[test]
fn a_restricted_guest_reaches_nothing_and_is_reached_by_the_forwards() {
    let words = ["--restrict", "1", "--hostfwd", "tcp:18765:8765", "--hostfwd", "udp:17791:7791"];
    let Some(mut networks) = Networks::start(&words) else { return };
    let mut guest = Guest::connect(&networks);

    let options = guest.dhcp_options();
    assert!(!has(&options, ROUTER) && !has(&options, NAME_SERVERS), "{options:?}");
    assert!(has(&options, 1), "a subnet mask, for the way back to the host: {options:?}");
    assert!(!guest.has_ipv6_router());
    // Even a guest that makes itself a default route gets nowhere, nor to the host by its gateway.
    for to in [VPN_PEER, INTERNET, Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::LOCALHOST] {
        assert!(guest.try_everything(to).is_empty(), "{to}");
    }
    assert_eq!((networks.seen("vpn1"), networks.seen("wan1")), (0, 0));

    // The host's forwards arrive, and their answers go back.
    let server = guest.tcp_socket();
    guest.sockets.get_mut::<tcp::Socket>(server).listen(8765).unwrap();
    networks.tell("tcp 18765");
    let asked = guest.run(PATIENCE, |sockets| read_tcp(sockets, server)).expect("the forward arrives");
    assert_eq!(asked, b"from the host");
    guest.sockets.get_mut::<tcp::Socket>(server).send_slice(b"agent").unwrap();
    assert_eq!(guest.run(PATIENCE, |_| networks.answer("tcp")).as_deref(), Some("agent"));

    let server = guest.udp_socket(7791);
    networks.tell("udp 17791");
    let (asked, from) = guest
        .run(PATIENCE, |sockets| {
            let (data, from) = sockets.get_mut::<udp::Socket>(server).recv().ok()?;
            Some((data.to_vec(), from.endpoint))
        })
        .expect("the UDP forward arrives");
    assert_eq!(asked, b"from the host");
    guest.sockets.get_mut::<udp::Socket>(server).send_slice(b"picture", from).unwrap();
    assert_eq!(guest.run(PATIENCE, |_| networks.answer("udp")).as_deref(), Some("picture"));
}

#[test]
fn a_missing_interface_stops_the_helper_before_it_has_a_socket() {
    let folder = PathBuf::from(format!("/tmp/knreach_missing_{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let socket = folder.join("net.sock");
    let run = |words: &[&str]| {
        let output = Command::new(HELPER_BIN)
            .args(["net-helper", "--socket", socket.to_str().unwrap()])
            .args(words)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{words:?}");
        assert!(!Path::new(&socket).exists(), "{words:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let said = run(&["--only-through", "no-such0", "--dns", "10.64.0.1"]);
    assert!(said.contains("no-such0 is not there, so nothing may use the network"), "{said}");
    let said = run(&["--only-through", "lo"]);
    assert!(said.contains("requires --dns"), "never the host's own name server: {said}");
    let _ = fs::remove_dir_all(&folder);
}
