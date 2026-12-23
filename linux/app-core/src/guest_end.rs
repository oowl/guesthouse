//! The way to a port of the guest that QEMU forwards from this PC's loopback: the agent's, the files
//! helper's and the app windows helper's. Each request starts with the machine's token, so a
//! connection is only handed out once its far end is known to be the machine's own QEMU.
//!
//! QEMU is the process that listens on the monitor socket in the slot's run folder, which only this
//! user can open, and its words have to open the machine's disk. QEMU picks the loopback port of each
//! of these forwards when it starts, and its monitor says which it picked. The connection is QEMU's
//! when the socket that accepted it is one of that process's open files, as `/proc` shows. With no
//! QEMU, nothing connects at all.

use crate::context::Context;
use crate::machine::Machine;
use crate::monitor::{Command, MAIN_SOCKET, ask_with_listener};
use crate::native_vmm::{KOSM_NET_PID_FILE, NET_HELPER_SOCKET};
use crate::paths::notes_beside;
use crate::processes::verified_noted_pid;
use guesthouse_daemon::slot::Slot;
use serde_json::json;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

/// How long QEMU may take to take a connection. It takes one as soon as it sees it.
const ACCEPT_PATIENCE: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(5);

/// One port of one machine's guest, as this PC reaches it.
#[derive(Debug, Clone)]
pub struct GuestEnd {
    /// The port in the guest.
    pub guest_port: u16,
    /// QEMU's monitor in the slot's run folder.
    pub monitor: PathBuf,
    /// Where processes and sockets are read from: `/proc`, or a test's stand-in.
    processes: PathBuf,
    machine: Machine,
}

fn refused(why: &str) -> io::Error {
    io::Error::new(ErrorKind::ConnectionRefused, why.to_owned())
}

impl GuestEnd {
    /// `guest_port` of the machine in `slot`, or in this process's slot.
    pub fn new(context: &Context, machine: &Machine, slot: Option<Slot>, guest_port: u16) -> Self {
        Self {
            guest_port,
            monitor: context.run_folder(slot).join(MAIN_SOCKET),
            processes: context.processes.clone(),
            machine: machine.clone(),
        }
    }

    /// The machine's agent.
    pub fn agent(context: &Context, machine: &Machine, slot: Option<Slot>) -> Self {
        Self::new(context, machine, slot, crate::network::GUEST_AGENT_PORT)
    }

    /// A connection to the port, once the socket that took it is known to be the machine's QEMU's.
    /// Nothing has been written to it.
    pub fn connect(&self, patience: Duration) -> io::Result<TcpStream> {
        let (qemu, port) = self.qemu()?;
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let stream = TcpStream::connect_timeout(&address, patience)?;
        let local = stream.local_addr()?.port();
        let taken = self.taken_by(&stream, port, local)?;
        if !self.holds(qemu, port, taken) {
            return Err(refused("the port is not the machine's QEMU's"));
        }
        Ok(stream)
    }

    /// Asks the slot's QEMU something on its monitor. The answer comes with the pid of the process that
    /// gave it, and only from a QEMU that was started with this machine's disk: the slot can be another
    /// machine's by now, and its answer would be about that one.
    pub(crate) fn ask_qemu(&self, command: &crate::monitor::Command) -> io::Result<(u32, serde_json::Value)> {
        let Some(answered) = ask_with_listener(&self.monitor, command) else {
            return Err(refused("no QEMU answers in the slot"));
        };
        let started_with = fs::read(self.processes.join(format!("{}/cmdline", answered.0)))?;
        let mut words = started_with.split(|byte| *byte == 0);
        if words.any(|word| crate::processes::opens_disk(word, &self.machine)) {
            Ok(answered)
        } else {
            Err(refused("the slot's QEMU runs another machine"))
        }
    }

    /// The pid of the slot's QEMU, and the port on this PC it forwards to the guest's port, if it has a
    /// forward for it.
    fn forward(&self) -> io::Result<(u32, Option<u16>)> {
        self.ask_qemu(&usernet()).map(|(pid, said)| {
            let table = said["return"].as_str().unwrap_or_default();
            (pid, forwarded_port(table, self.guest_port))
        })
    }

    /// The port on this PC that the machine's QEMU forwards to the guest's port, or `None` when that
    /// QEMU has no such forward.
    pub(crate) fn forwarded_from(&self) -> io::Result<Option<u16>> {
        self.forward().map(|(_, port)| port)
    }

    /// The slot's folder, where QEMU's monitor is, and the sockets and logs of this run beside it.
    pub fn run_folder(&self) -> &Path {
        self.monitor.parent().unwrap_or_else(|| Path::new("/"))
    }

    /// The same for who needs the forward to be there.
    fn qemu(&self) -> io::Result<(u32, u16)> {
        match self.forward()? {
            (pid, Some(port)) => Ok((pid, port)),
            (_, None) => Err(refused("QEMU has no such forward")),
        }
    }

    /// The socket that took this connection, by its inode, once one has. Until the listener takes
    /// it, the kernel holds it with none.
    fn taken_by(&self, stream: &TcpStream, port: u16, local: u16) -> io::Result<FarEnd> {
        let end = Instant::now() + ACCEPT_PATIENCE;
        loop {
            let table = fs::read_to_string(self.processes.join("net/tcp"))?;
            if let Some(taken) = far_end(&table, port, local).filter(|taken| taken.inode != 0) {
                return Ok(taken);
            }
            if closed(stream)? {
                return Err(refused("the port closed the connection"));
            }
            if Instant::now() >= end {
                return Err(refused("nothing took the connection"));
            }
            thread::sleep(LOOK_AGAIN);
        }
    }

    /// Whether `monitor_pid` (QEMU or in-process VMM) or this slot's verified `net-helper` process
    /// holds the socket that took the connection to `port`.
    fn holds(&self, monitor_pid: u32, port: u16, taken: FarEnd) -> bool {
        if self.open_files_have(monitor_pid, taken.inode) == Some(true) {
            return true;
        }
        let Some(helper) = self.verified_net_helper_pid() else { return false };
        match self.open_files_have(helper, taken.inode) {
            Some(held) => held,
            None => taken.uid == rustix::process::getuid().as_raw() && self.was_given(helper, port),
        }
    }

    /// Whether `pid` has `socket:[inode]` open in `<processes>/<pid>/fd`, or `None` when it keeps its
    /// open files from this user too, as the jailed helper and `guesthouse-vmm` do.
    fn open_files_have(&self, pid: u32, inode: u64) -> Option<bool> {
        let wanted = format!("socket:[{inode}]");
        let files = match fs::read_dir(self.processes.join(pid.to_string()).join("fd")) {
            Ok(files) => files,
            Err(error) if error.kind() == ErrorKind::PermissionDenied => return None,
            Err(_) => return Some(false),
        };
        let mut links = files.flatten().filter_map(|file| fs::read_link(file.path()).ok());
        Some(links.any(|link| link.as_os_str() == wanted.as_str()))
    }

    /// Whether the helper was started with this very forward. That is as good as seeing the socket: the
    /// helper listens on every forward before it closes its files to others, ends if it can't, and has a
    /// descriptor of each listener that only the end of its process closes (`with_forwards_until_exit` in
    /// `mac/kosm-bus-host/src/net/helper.rs`). While it lives, no other program can listen on that port.
    fn was_given(&self, helper: u32, port: u16) -> bool {
        let Ok(words) = fs::read(self.processes.join(helper.to_string()).join("cmdline")) else {
            return false;
        };
        let forward = format!("tcp:{port}:{}", self.guest_port);
        let words: Vec<&[u8]> = words.split(|byte| *byte == 0).collect();
        words.windows(2).any(|pair| pair[0] == b"--hostfwd" && pair[1] == forward.as_bytes())
    }

    /// Returns this slot's verified `net-helper` PID when its `(pid, start_time)` matches the
    /// app-owned `<notes>/kosm-net.pid` note file AND its `/proc/<pid>/cmdline` references
    /// `<run>/kosm-net.sock`.
    fn verified_net_helper_pid(&self) -> Option<u32> {
        let note_path = notes_beside(self.run_folder()).join(KOSM_NET_PID_FILE);
        let pid = verified_noted_pid(&self.processes, &note_path)?;
        let expected_sock = self.run_folder().join(NET_HELPER_SOCKET);
        let expected_bytes = expected_sock.as_os_str().as_encoded_bytes();
        let data = fs::read(self.processes.join(pid.to_string()).join("cmdline")).ok()?;
        let words: Vec<&[u8]> = data.split(|byte| *byte == 0).collect();
        let names_net_sock = words
            .windows(2)
            .any(|pair| (pair[0] == b"--socket" || pair[0] == b"--sock") && pair[1] == expected_bytes);
        names_net_sock.then_some(pid)
    }
}

/// The loopback port QEMU's user network forwards to `guest_port`, from its own table of
/// connections, where a forward is a line like
/// `  TCP[HOST_FORWARD]  14       127.0.0.1 40123       10.0.2.15  8765     0     0`.
fn forwarded_port(table: &str, guest_port: u16) -> Option<u16> {
    forwarded("TCP[HOST_FORWARD]", table, guest_port)
}

fn forwarded(kind: &str, table: &str, guest_port: u16) -> Option<u16> {
    table.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            [found, _, "127.0.0.1", port, _, guest, ..]
                if *found == kind && guest.parse() == Ok(guest_port) =>
            {
                port.parse().ok().filter(|port| *port != 0)
            }
            _ => None,
        }
    })
}

/// The loopback port QEMU in `slot` forwards to `guest_port` in the guest over UDP, as its monitor
/// says, or `None` when no QEMU answers there or it has no such forward.
pub fn udp_forwarded_port(context: &Context, slot: Option<Slot>, guest_port: u16) -> Option<u16> {
    let (_, answer) = ask_with_listener(&context.run_folder(slot).join(MAIN_SOCKET), &usernet())?;
    forwarded("UDP[HOST_FORWARD]", answer["return"].as_str()?, guest_port)
}

fn usernet() -> Command {
    Command::new("human-monitor-command", json!({"command-line": "info usernet"}))
}

/// Whether the far end has closed the connection, without taking anything it sent.
fn closed(stream: &TcpStream) -> io::Result<bool> {
    stream.set_nonblocking(true)?;
    let mut byte = [0; 1];
    let said = stream.peek(&mut byte);
    stream.set_nonblocking(false)?;
    match said {
        Ok(0) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    }
}

/// The socket at the other end of a connection: its inode, 0 while nothing has taken it, and its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FarEnd {
    uid: u32,
    inode: u64,
}

/// The socket at the other end of a loopback connection from `local` to `port`, as the kernel's table of
/// TCP sockets has it.
fn far_end(table: &str, port: u16, local: u16) -> Option<FarEnd> {
    let loopback = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
    let (here, there) = (format!("{loopback:08X}:{port:04X}"), format!("{loopback:08X}:{local:04X}"));
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let matches = fields.get(1) == Some(&here.as_str()) && fields.get(2) == Some(&there.as_str());
        if !matches {
            return None;
        }
        Some(FarEnd { uid: fields.get(7)?.parse().ok()?, inode: fields.get(9)?.parse().ok()? })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, act_as_qemu, scratch_context};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::{Child, Command, Stdio};

    const AGENT: u16 = crate::network::GUEST_AGENT_PORT;

    fn machine(context: &Context, id: &str) -> Machine {
        let machine = Machine::new(id, id, &format!("/disks/{id}.qcow2"), "/v");
        machine.save(context).unwrap();
        machine
    }

    const LISTENER_VARIABLE: &str = "GUEST_END_LISTENER";
    /// Has the listener keep its open files from this user's other programs, as the jailed helper does.
    const CLOSED_VARIABLE: &str = "GUEST_END_LISTENER_CLOSED";

    /// Run by [`other_listener`] in a process of its own: listens on a loopback port, says which, and
    /// then says what it was sent.
    #[test]
    #[ignore = "a part of another test"]
    fn listener_in_another_process() {
        if std::env::var_os(LISTENER_VARIABLE).is_none() {
            return;
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        if std::env::var_os(CLOSED_VARIABLE).is_some() {
            guesthouse_jail::disable_dumpable().unwrap();
        }
        println!("port {}", listener.local_addr().unwrap().port());
        let mut stream = listener.accept().unwrap().0;
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut heard = Vec::new();
        let _ = stream.read_to_end(&mut heard);
        println!("heard {}", String::from_utf8_lossy(&heard).len());
    }

    fn other_listener() -> (Child, u16) {
        listener_with(&[])
    }

    /// The caller waits for the process, once it has connected to it.
    #[expect(clippy::zombie_processes, reason = "the caller waits for it")]
    fn listener_with(variables: &[(&str, &str)]) -> (Child, u16) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "guest_end::tests::listener_in_another_process", "--nocapture"])
            .env(LISTENER_VARIABLE, "1")
            .envs(variables.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.as_mut().unwrap();
        let (mut line, mut byte) = (String::new(), [0; 1]);
        loop {
            line.clear();
            while out.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
                line.push(byte[0] as char);
            }
            if let Some(port) = line.strip_prefix("port ") {
                return (child, port.trim().parse().unwrap());
            }
        }
    }

    #[test]
    fn the_far_end_is_read_from_the_kernels_table() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 0100007F:494D 0100007F:A001 01 00000000:00000000 00:00000000 00000000  1000        0 0 1 0000\n\
            1: 0100007F:494D 0100007F:A002 01 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0000\n";
        if cfg!(target_endian = "little") {
            assert_eq!(far_end(table, 18765, 0xA001), Some(FarEnd { uid: 1000, inode: 0 }), "not taken yet");
            assert_eq!(far_end(table, 18765, 0xA002), Some(FarEnd { uid: 1000, inode: 4242 }));
            assert_eq!(far_end(table, 18765, 0xA003), None);
        }
    }

    #[test]
    fn the_port_qemu_picked_is_read_from_its_table_of_connections() {
        // As QEMU's monitor gives it, around libslirp's own table for three forwards from port 0.
        let table = "Hub -1 (#net125):\n\
            \x20 Protocol[State]    FD  Source Address  Port   Dest. Address  Port RecvQ SendQ\n\
            \x20 TCP[HOST_FORWARD]   5       127.0.0.1 45339       10.0.2.15  8769     0     0\n\
            \x20 TCP[HOST_FORWARD]   4       127.0.0.1 39763       10.0.2.15  8767     0     0\n\
            \x20 TCP[HOST_FORWARD]   3       127.0.0.1 42837       10.0.2.15  8765     0     0\n\
            \x20 TCP[ESTABLISHED]   20       10.0.2.15 49800        10.0.2.2   443     0     0\n\
            \x20 UDP[HOST_FORWARD]   6       127.0.0.1 57822       10.0.2.15  7791     0     0\n";
        assert_eq!(forwarded_port(table, 8765), Some(42837));
        assert_eq!(forwarded_port(table, 8767), Some(39763));
        assert_eq!(forwarded_port(table, 8769), Some(45339));
        assert_eq!(forwarded_port(table, 7791), None, "a UDP forward is not one");
        assert_eq!(forwarded("UDP[HOST_FORWARD]", table, 7791), Some(57822));
        assert_eq!(forwarded_port(table, 443), None);
    }
    #[test]
    fn a_port_of_the_slots_qemu_is_reached() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.slot = crate::slots::number(2);
        let vm = machine(&context, "vm");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
        let guest = thread::spawn(move || {
            let mut line = String::new();
            listener.accept().unwrap().0.read_to_string(&mut line).unwrap();
            line
        });
        let mut stream = GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).unwrap();
        stream.write_all(b"hello").unwrap();
        drop(stream);
        assert_eq!(guest.join().unwrap(), "hello");
    }

    #[test]
    fn nothing_connects_with_no_qemu_in_the_slot() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = machine(&context, "vm");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_err());
        // A monitor left by a QEMU that has gone refuses too.
        drop(act_as_qemu(&context, &vm, None, &[(AGENT, port)]));
        assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_err());
        assert!(listener.accept().is_err(), "no connection was made");
    }

    #[test]
    fn the_slots_qemu_of_another_machine_is_not_connected_to() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (vm, other) = (machine(&context, "vm"), machine(&context, "other"));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let _qemu = act_as_qemu(&context, &other, None, &[(AGENT, port)]);
        assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_err());
        assert!(listener.accept().is_err(), "no connection was made");
    }

    #[test]
    fn only_a_socket_of_qemus_own_is_handed_out() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = machine(&context, "vm");
        let (other, port) = other_listener();
        let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
        let end = GuestEnd::agent(&context, &vm, None);
        assert!(end.connect(Duration::from_secs(1)).is_err());
        let said = String::from_utf8(other.wait_with_output().unwrap().stdout).unwrap();
        assert!(said.contains("heard 0\n"), "it heard something: {said}");
    }

    /// The agent asked the way the app asks it, through the real connection.
    fn asking(scratch: &Scratch) -> (Context, Machine) {
        let mut context = scratch_context(scratch);
        context.agent = std::sync::Arc::new(crate::agent::TcpAgent);
        let vm = machine(&context, "vm");
        crate::agent::make_token(&context, &vm).unwrap();
        (context, vm)
    }

    #[test]
    fn the_agent_is_not_asked_once_qemu_has_gone() {
        let scratch = Scratch::new();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (context, vm) = asking(&scratch);
        // A token change waiting to be taken, which an ask that got no answer tries next.
        let waiting = vm.token_file(&context).with_extension("token.next");
        fs::write(&waiting, format!("{}\n", "ab".repeat(16))).unwrap();
        drop(act_as_qemu(&context, &vm, None, &[(AGENT, port)]));
        let heard = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut heard = Vec::new();
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end {
                if let Ok((mut stream, _)) = listener.accept() {
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                    let _ = stream.read_to_end(&mut heard);
                }
                thread::sleep(Duration::from_millis(10));
            }
            heard
        });
        assert_eq!(context.ask_guest(&vm, "Stop-Computer", 1, None), "");
        let heard = heard.join().unwrap();
        assert!(heard.is_empty(), "the port was sent {:?}", String::from_utf8_lossy(&heard));
    }

    #[test]
    fn the_agent_is_asked_only_through_a_socket_of_qemus_own() {
        let scratch = Scratch::new();
        let (other, port) = other_listener();
        let (context, vm) = asking(&scratch);
        let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
        assert_eq!(context.ask_guest(&vm, "Get-Date", 1, None), "");
        let said = String::from_utf8(other.wait_with_output().unwrap().stdout).unwrap();
        assert!(said.contains("heard 0\n"), "it heard something: {said}");
    }

    #[test]
    fn a_monitor_that_takes_no_connection_is_not_waited_on_for_long() {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, socket_with};
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = machine(&context, "vm");
        context.make_run_folder(None).unwrap();
        let monitor = context.run_folder(None).join(MAIN_SOCKET);
        // A queue of one, so it fills after a few connections whatever the system's limit on queues.
        let address = SocketAddrUnix::new(&monitor).unwrap();
        let listener =
            socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap();
        rustix::net::bind(&listener, &address).unwrap();
        rustix::net::listen(&listener, 1).unwrap();
        // Its queue full of connections it never took, as a QEMU that has stopped answering leaves it.
        let mut waiting = Vec::new();
        loop {
            let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
            let fd = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap();
            if rustix::net::connect(&fd, &address).is_err() {
                break;
            }
            waiting.push(fd);
            assert!(waiting.len() < 64, "the queue never filled");
        }
        let (done, finished) = std::sync::mpsc::channel();
        let end = GuestEnd::agent(&context, &vm, None);
        thread::spawn(move || done.send(end.connect(Duration::from_secs(1)).is_err()));
        assert_eq!(finished.recv_timeout(Duration::from_secs(5)), Ok(true), "it waited on the monitor");
        drop(waiting);
    }

    /// Starts a minimal native `vmm.sock` server replying `ok` to `status` and sets up fake `/proc`
    /// for the VMM listener (with NO open TCP sockets of its own) and a separate child process
    /// playing `guesthouse-kosm-helper net-helper`.
    #[test]
    fn native_vmm_discovers_port_via_vmm_sock_and_authenticates_verified_net_helper_pid() {
        use crate::native_vmm::{NATIVE_FORWARDS_FILE, NativeForward, NativeForwardsNote};
        use crate::network::Protocol;
        use crate::vmm_control::VMM_CONTROL_SOCKET;
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::symlink;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        context.make_run_folder(None).unwrap();
        let vm = Machine::new("native-vm", "Native VM", "/disks/native.raw", "/v");
        vm.save(&context).unwrap();

        let run = context.run_folder(None);
        let notes = context.notes_folder(None);
        let vmm_sock = run.join(VMM_CONTROL_SOCKET);
        let listener = UnixListener::bind(&vmm_sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        let vmm_server = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop_t.load(Ordering::SeqCst) {
                    break;
                }
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let _ = writer.write_all(
                        b"{\"ok\":true,\"running\":true,\"paused\":false,\"online_vcpus\":2,\"total_vcpus\":2}\n",
                    );
                }
            }
        });

        // Fake `/proc/net` -> real `/proc/net`, and VMM pid (this test process) with EMPTY `fd/`
        // so `pid_holds(vmm_pid, inode)` is guaranteed false.
        let _ = symlink("/proc/net", context.processes.join("net"));
        let vmm_pid = std::process::id();
        let vmm_proc = context.processes.join(vmm_pid.to_string());
        fs::create_dir_all(vmm_proc.join("fd")).unwrap();
        fs::write(
            vmm_proc.join("cmdline"),
            format!(
                "/usr/libexec/guesthouse/guesthouse-vmm\0--run-dir\0{}\0--disk\0{}\0",
                run.display(),
                vm.disk
            ),
        )
        .unwrap();

        // Spawn a separate process holding the forwarded loopback TCP port, acting as `net-helper`.
        let setup_helper = |helper_pid: u32, sock_arg: &Path, forward: &str| -> u64 {
            let real_stat = fs::read_to_string(format!("/proc/{helper_pid}/stat")).unwrap();
            let started = guesthouse_jail::launch::start_time(&real_stat).unwrap();
            let dir = context.processes.join(helper_pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("stat"), &real_stat).unwrap();
            fs::write(
                dir.join("cmdline"),
                format!(
                    "/usr/libexec/guesthouse/guesthouse-kosm-helper\0net-helper\0--detached\0--socket\0{}\0\
                     --hostfwd\0{forward}\0",
                    sock_arg.display()
                ),
            )
            .unwrap();
            let _ = fs::remove_file(dir.join("fd"));
            let _ = symlink(format!("/proc/{helper_pid}/fd"), dir.join("fd"));
            started
        };
        let setup_helper_proc = |helper_pid: u32, sock_arg: &Path| setup_helper(helper_pid, sock_arg, "");

        let write_fwds = |port: u16, helper_pid: u32, started: u64| {
            let note = NativeForwardsNote {
                net_helper_pid: Some(helper_pid),
                net_helper_start_time: Some(started),
                forwards: vec![NativeForward { protocol: Protocol::Tcp, host_port: port, guest_port: AGENT }],
            };
            fs::write(run.join(NATIVE_FORWARDS_FILE), serde_json::to_vec(&note).unwrap()).unwrap();
        };

        // 1. Happy path: verified `(pid, start_time)` in `<notes>/kosm-net.pid` + matching `<run>/kosm-net.sock`.
        let (helper, port) = other_listener();
        let helper_pid = helper.id();
        let started = setup_helper_proc(helper_pid, &run.join(NET_HELPER_SOCKET));
        write_fwds(port, helper_pid, started);
        fs::write(notes.join(KOSM_NET_PID_FILE), format!("{helper_pid} {started}\n")).unwrap();

        let mut stream = GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).unwrap();
        stream.write_all(b"native-ok").unwrap();
        drop(stream);
        let said = String::from_utf8(helper.wait_with_output().unwrap().stdout).unwrap();
        assert!(said.contains("heard 9\n"), "verified net-helper should receive payload: {said}");

        // 2. Mismatched `start_time` (recycled PID) fails closed and sends 0 bytes.
        let (helper2, port2) = other_listener();
        let helper2_pid = helper2.id();
        let started2 = setup_helper_proc(helper2_pid, &run.join(NET_HELPER_SOCKET));
        write_fwds(port2, helper2_pid, started2);
        fs::write(notes.join(KOSM_NET_PID_FILE), format!("{helper2_pid} {}\n", started2 + 1)).unwrap();
        assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).is_err());
        let said2 = String::from_utf8(helper2.wait_with_output().unwrap().stdout).unwrap();
        assert!(said2.contains("heard 0\n"), "mismatched start_time must send nothing: {said2}");

        // 3. Wrong `--socket` path in cmdline (different slot) fails closed and sends 0 bytes.
        let (helper3, port3) = other_listener();
        let helper3_pid = helper3.id();
        let started3 = setup_helper_proc(helper3_pid, &scratch.path("other-slot/kosm-net.sock"));
        write_fwds(port3, helper3_pid, started3);
        fs::write(notes.join(KOSM_NET_PID_FILE), format!("{helper3_pid} {started3}\n")).unwrap();
        assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).is_err());
        let said3 = String::from_utf8(helper3.wait_with_output().unwrap().stdout).unwrap();
        assert!(said3.contains("heard 0\n"), "wrong socket path must send nothing: {said3}");

        // 4. Rogue `kosm-net.pid` dropped inside `<run>/` (not `<notes>/`) is ignored.
        let (helper4, port4) = other_listener();
        let helper4_pid = helper4.id();
        let started4 = setup_helper_proc(helper4_pid, &run.join(NET_HELPER_SOCKET));
        write_fwds(port4, helper4_pid, started4);
        let _ = fs::remove_file(notes.join(KOSM_NET_PID_FILE));
        fs::write(run.join(KOSM_NET_PID_FILE), format!("{helper4_pid} {started4}\n")).unwrap();
        assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).is_err());
        let said4 = String::from_utf8(helper4.wait_with_output().unwrap().stdout).unwrap();
        assert!(said4.contains("heard 0\n"), "run-folder pid note must never be trusted: {said4}");

        // 5. A jailed helper's open files can't be read. Its own words name the forward it listens on, and
        // one that names another port, or this port for another of the guest's, gets nothing.
        for (forward, reached) in [(AGENT, true), (AGENT + 2, false), (0, false)] {
            let (helper, port) = listener_with(&[(CLOSED_VARIABLE, "1")]);
            let pid = helper.id();
            assert!(fs::read_dir(format!("/proc/{pid}/fd")).is_err(), "its files are open to this test");
            let word = if forward == 0 { format!("tcp:1:{AGENT}") } else { format!("tcp:{port}:{forward}") };
            let started = setup_helper(pid, &run.join(NET_HELPER_SOCKET), &word);
            write_fwds(port, pid, started);
            fs::write(notes.join(KOSM_NET_PID_FILE), format!("{pid} {started}\n")).unwrap();
            let connected = GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2));
            assert_eq!(connected.is_ok(), reached, "{word}: {connected:?}");
            if let Ok(mut stream) = connected {
                stream.write_all(b"native-ok").unwrap();
            }
            let said = String::from_utf8(helper.wait_with_output().unwrap().stdout).unwrap();
            assert!(said.contains(if reached { "heard 9\n" } else { "heard 0\n" }), "{word}: {said}");
        }

        stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&vmm_sock);
        let _ = vmm_server.join();
    }
}
