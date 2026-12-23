//! QEMU's monitor, as a question and an answer.

use crate::context::Context;
use crate::own_socket::{self, Full};
use crate::vmm_control;
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_daemon::slot::Slot;
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, IoSlice, Write};
use std::mem::MaybeUninit;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const MAIN_SOCKET: &str = "qmp.sock";
/// A second monitor, for watching an install while the first is left free.
pub const WATCH_SOCKET: &str = "watch.sock";
const MONITOR_SECONDS: u64 = 2;

/// A QMP command and its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub name: String,
    pub arguments: Value,
}

impl Command {
    pub fn new(name: &str, arguments: Value) -> Self {
        Self { name: name.to_owned(), arguments }
    }

    pub fn bare(name: &str) -> Self {
        Self::new(name, json!({}))
    }
}

pub trait Monitor: Send + Sync {
    /// Sends one command and returns QEMU's answer. `None` if the monitor is busy or there is no VM.
    fn ask(&self, socket: &Path, command: &Command) -> Option<Value>;
    /// Hands QEMU an open file with the first command, and sends the rest on the same connection, as
    /// QEMU only keeps a file it was handed while that connection lasts or something has taken it.
    /// The answers, up to the first refusal or the first that didn't come.
    fn ask_handing(&self, socket: &Path, file: BorrowedFd<'_>, commands: &[Command]) -> Vec<Value>;
}

/// The longest line QEMU may send. Its answers are far shorter.
pub const LONGEST_LINE: usize = 1 << 20;

#[derive(Default)]
pub struct QmpMonitor {
    native_input: vmm_control::InputSessions,
}

// Keep the original `Arc::new(QmpMonitor)` construction in Context. Each use by value
// creates a fresh monitor whose connections close when its last owner drops it.
#[expect(non_upper_case_globals, clippy::declare_interior_mutable_const)]
pub const QmpMonitor: QmpMonitor = QmpMonitor { native_input: vmm_control::InputSessions::new() };

/// A connection that has said hello, ready for commands.
fn connect(socket: &Path) -> Option<(BufReader<UnixStream>, UnixStream)> {
    handshake(own_socket::connect(socket, Full::Wait).ok()?.0)
}

/// The same, but a monitor whose queue of connections is full refuses at once instead of being
/// waited for, so a QEMU that has stopped taking them can't hold up whoever asks.
fn connect_without_waiting(socket: &Path) -> Option<((BufReader<UnixStream>, UnixStream), u32)> {
    let (stream, pid) = own_socket::connect(socket, Full::Refuse).ok()?;
    Some((handshake(stream)?, pid))
}

fn handshake(stream: UnixStream) -> Option<(BufReader<UnixStream>, UnixStream)> {
    let time = Some(Duration::from_secs(MONITOR_SECONDS));
    stream.set_read_timeout(time).ok()?;
    stream.set_write_timeout(time).ok()?;
    let mut writer = stream.try_clone().ok()?;
    let mut reader = BufReader::new(stream);
    read_line(&mut reader)?;
    converse(&mut reader, &mut writer, &Command::bare("qmp_capabilities"))?;
    Some((reader, writer))
}

/// Asks the monitor at `socket`, and says which process listens on it: the one that started
/// listening, which keeps its pid if it then runs another program, as the jail's launcher does to
/// become QEMU. A socket nobody listens on any more refuses.
pub(crate) fn ask_with_listener(socket: &Path, command: &Command) -> Option<(u32, Value)> {
    if vmm_control::is_vmm_socket(socket) {
        return vmm_control::ask_qmp_with_listener(socket, command);
    }
    if let Some(((mut reader, mut writer), pid)) = connect_without_waiting(socket) {
        return Some((pid, converse(&mut reader, &mut writer, command)?));
    }
    if let Some(vmm_sock) = vmm_control::existing_sibling_vmm_socket(socket) {
        return vmm_control::ask_qmp_with_listener(&vmm_sock, command);
    }
    None
}

/// Verify this connection before issuing a memory command. The slot may have been reused
/// between the guest counters and the request.
#[cfg(feature = "live-ram-preview")]
pub(crate) fn ask_same_vm(
    context: &Context,
    seen: crate::process_stat::Seen,
    command: &Command,
) -> Option<Value> {
    let socket = context.run_folder(None).join(MAIN_SOCKET);
    let ((mut reader, mut writer), pid) = connect_without_waiting(&socket)?;
    if pid != seen.pid || !seen.is_alive(context) {
        return None;
    }
    converse(&mut reader, &mut writer, command)?.get("return").cloned()
}

impl Monitor for QmpMonitor {
    fn ask(&self, socket: &Path, command: &Command) -> Option<Value> {
        let ask_native =
            |path: &Path| vmm_control::ask_qmp(path, command, &self.native_input).map(|(_, reply)| reply);
        if vmm_control::is_vmm_socket(socket) {
            return ask_native(socket);
        }
        if let Some((mut reader, mut writer)) = connect(socket) {
            return converse(&mut reader, &mut writer, command);
        }
        ask_native(&vmm_control::existing_sibling_vmm_socket(socket)?)
    }

    fn ask_handing(&self, socket: &Path, file: BorrowedFd<'_>, commands: &[Command]) -> Vec<Value> {
        let mut answers = Vec::new();
        if vmm_control::is_vmm_socket(socket) {
            return vmm_control::ask_qmp_handing(socket, file, commands);
        }
        let Some((mut reader, mut writer)) = connect(socket) else {
            if let Some(vmm_sock) = vmm_control::existing_sibling_vmm_socket(socket) {
                return vmm_control::ask_qmp_handing(&vmm_sock, file, commands);
            }
            return answers;
        };
        for (at, command) in commands.iter().enumerate() {
            let sent =
                if at == 0 { send_with_file(&writer, command, file) } else { send(&mut writer, command) };
            let Some(answer) = sent.and_then(|()| read_answer(&mut reader)) else { break };
            let refused = answer.get("error").is_some();
            answers.push(answer);
            if refused {
                break;
            }
        }
        answers
    }
}

fn read_line(reader: &mut impl BufRead) -> Option<String> {
    read_capped_line(reader, LONGEST_LINE).ok()?
}

fn request_line(command: &Command) -> String {
    format!(
        "{}\n",
        guesthouse_basics::json_text::compact(
            &json!({"execute": command.name, "arguments": command.arguments})
        )
    )
}

fn send(writer: &mut impl Write, command: &Command) -> Option<()> {
    writer.write_all(request_line(command).as_bytes()).ok()
}

fn send_with_file(writer: &UnixStream, command: &Command, file: BorrowedFd<'_>) -> Option<()> {
    write_with_file(writer, request_line(command).as_bytes(), file).ok()
}

/// The file goes with the first bytes of the line, which is how QEMU and `guesthouse-vmm` take it.
pub(crate) fn write_with_file(writer: &UnixStream, line: &[u8], file: BorrowedFd<'_>) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    let files = [file];
    if !ancillary.push(SendAncillaryMessage::ScmRights(&files)) {
        return Err(io::ErrorKind::OutOfMemory.into());
    }
    let sent = sendmsg(writer, &[IoSlice::new(line)], &mut ancillary, SendFlags::empty())?;
    let mut rest = writer;
    rest.write_all(&line[sent..])
}

/// Events can come before the answer, so anything else is passed over.
fn converse(reader: &mut impl BufRead, writer: &mut impl Write, command: &Command) -> Option<Value> {
    send(writer, command)?;
    read_answer(reader)
}

fn read_answer(reader: &mut impl BufRead) -> Option<Value> {
    loop {
        let answer: Value = serde_json::from_str(&read_line(reader)?).ok()?;
        if answer.get("return").is_some() || answer.get("error").is_some() {
            return Some(answer);
        }
    }
}

impl Context {
    pub fn ask_monitor(&self, slot: Option<Slot>, command: &Command) -> Option<Value> {
        self.monitor.ask(&self.run_folder(slot).join(MAIN_SOCKET), command)
    }

    pub fn ask_monitor_handing(
        &self,
        slot: Option<Slot>,
        file: BorrowedFd<'_>,
        commands: &[Command],
    ) -> Vec<Value> {
        self.monitor.ask_handing(&self.run_folder(slot).join(MAIN_SOCKET), file, commands)
    }

    pub fn ask_watch_monitor(&self, command: &Command) -> Option<Value> {
        self.monitor.ask(&self.run_folder(None).join(WATCH_SOCKET), command)
    }
}

/// Whether this answer is a refusal, or no answer at all.
pub fn failed(answer: &Option<Value>) -> bool {
    answer.as_ref().is_none_or(|found| found.get("error").is_some())
}

#[cfg(test)]
pub mod stand_in {
    //! A monitor that answers from a list and remembers what it was asked.

    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct RecordingMonitor {
        pub commands: Mutex<Vec<Command>>,
        pub answer: Mutex<Option<Value>>,
    }

    impl RecordingMonitor {
        pub fn answering(answer: Option<Value>) -> Self {
            Self { commands: Mutex::default(), answer: Mutex::new(answer) }
        }

        pub fn set_answer(&self, answer: Option<Value>) {
            *self.answer.lock().unwrap() = answer;
        }

        pub fn asked(&self) -> Vec<Command> {
            self.commands.lock().unwrap().clone()
        }
    }

    impl Monitor for RecordingMonitor {
        fn ask(&self, _socket: &Path, command: &Command) -> Option<Value> {
            self.commands.lock().unwrap().push(command.clone());
            self.answer.lock().unwrap().clone()
        }

        fn ask_handing(&self, socket: &Path, _file: BorrowedFd<'_>, commands: &[Command]) -> Vec<Value> {
            let mut answers = Vec::new();
            for command in commands {
                let Some(answer) = self.ask(socket, command) else { break };
                let refused = answer.get("error").is_some();
                answers.push(answer);
                if refused {
                    break;
                }
            }
            answers
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::own_socket::listens;
    use crate::testing::Scratch;
    use std::os::unix::net::UnixListener;

    fn stream_without_waiting(socket: &Path) -> io::Result<UnixStream> {
        own_socket::connect(socket, Full::Refuse).map(|(stream, _)| stream)
    }

    /// GPUI turns on serde_json's `preserve_order` for every crate built with it, and then a `json!`
    /// value keeps the order its keys were written in. What goes to QEMU is sorted all the same, so
    /// the app and a helper built on its own send the same bytes. Under `cargo test --workspace`,
    /// as CI runs it, this fails if a write stops going through `json_text`.
    #[test]
    fn a_command_goes_out_with_its_keys_in_order_of_name() {
        let command = Command::new(
            "blockdev-add",
            json!({"node-name": "a", "driver": "qcow2", "file": {"z": 1, "b": 2}}),
        );
        assert_eq!(
            request_line(&command),
            "{\"arguments\":{\"driver\":\"qcow2\",\"file\":{\"b\":2,\"z\":1},\"node-name\":\"a\"},\"execute\":\"blockdev-add\"}\n"
        );
        let out_of_order = json!({"t": "scale", "n": 4, "percent": 125});
        assert_eq!(
            guesthouse_basics::json_text::compact(&out_of_order),
            r#"{"n":4,"percent":125,"t":"scale"}"#
        );
    }
    use std::thread;

    #[test]
    fn a_line_with_no_end_is_not_kept() {
        use std::io::Read;
        let endless = BufReader::new(std::io::repeat(b'a').take(LONGEST_LINE as u64 * 2));
        assert_eq!(read_line(&mut { endless }), None);
    }

    #[test]
    fn events_before_the_answer_are_passed_over() {
        let scratch = Scratch::new();
        let path = scratch.path("qmp.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            stream.write_all(b"{\"QMP\": {}}\n").unwrap();
            let _ = lines.next();
            stream.write_all(b"{\"return\": {}}\n").unwrap();
            let request: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            stream.write_all(b"{\"event\": \"RESET\"}\n{\"return\": {\"status\": \"running\"}}\n").unwrap();
            request
        });
        let answer = QmpMonitor::default().ask(&path, &Command::bare("query-status")).unwrap();
        assert_eq!(answer["return"]["status"], "running");
        assert_eq!(server.join().unwrap()["execute"], "query-status");
    }

    /// Takes one message and any files that came with it, as QEMU's monitor does.
    pub(crate) fn receive(stream: &UnixStream) -> (String, Vec<std::path::PathBuf>) {
        use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
        use std::os::fd::AsRawFd;
        let mut bytes = [0u8; 4096];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut received = RecvAncillaryBuffer::new(&mut space);
        let parts = &mut [std::io::IoSliceMut::new(&mut bytes)];
        let got = recvmsg(stream, parts, &mut received, RecvFlags::empty()).unwrap();
        let mut files = Vec::new();
        for message in received.drain() {
            if let RecvAncillaryMessage::ScmRights(handed) = message {
                let named = |file: std::os::fd::OwnedFd| {
                    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap()
                };
                files.extend(handed.map(named));
            }
        }
        (String::from_utf8_lossy(&bytes[..got.bytes]).into_owned(), files)
    }

    #[test]
    fn a_file_goes_with_the_first_command_and_the_rest_follow_on_the_same_connection() {
        use std::os::fd::AsFd;
        let scratch = Scratch::new();
        let path = scratch.path("qmp.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let handed = scratch.write("handed", "the file QEMU gets");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"{\"QMP\": {}}\n").unwrap();
            let mut said = Vec::new();
            for _ in 0..4 {
                said.push(receive(&stream));
                stream.write_all(b"{\"return\": {}}\n").unwrap();
            }
            said
        });
        let file = std::fs::File::open(&handed).unwrap();
        let commands = [Command::bare("add-fd"), Command::bare("device_add"), Command::bare("remove-fd")];
        assert_eq!(QmpMonitor::default().ask_handing(&path, file.as_fd(), &commands).len(), 3);
        let said = server.join().unwrap();
        let names: Vec<&str> = ["qmp_capabilities", "add-fd", "device_add", "remove-fd"].to_vec();
        for ((text, _), name) in said.iter().zip(&names) {
            assert!(text.contains(name), "{text}");
        }
        let files: Vec<usize> = said.iter().map(|(_, files)| files.len()).collect();
        assert_eq!(files, [0, 1, 0, 0], "the file came with add-fd alone");
        assert_eq!(said[1].1, [handed]);
    }

    #[test]
    fn handing_stops_at_a_refusal() {
        let monitor = stand_in::RecordingMonitor::answering(Some(json!({"error": {"desc": "no"}})));
        let file = std::fs::File::open("/dev/null").unwrap();
        let commands = [Command::bare("add-fd"), Command::bare("device_add")];
        let answers = monitor.ask_handing(Path::new("/nowhere"), std::os::fd::AsFd::as_fd(&file), &commands);
        assert_eq!((answers.len(), monitor.asked().len()), (1, 1));
    }

    #[test]
    fn a_monitor_too_busy_to_take_a_caller_still_listens_and_a_file_left_behind_does_not() {
        use rustix::net::{
            AddressFamily, SocketAddrUnix, SocketFlags, SocketType, bind, listen, socket_with,
        };
        let scratch = Scratch::new();
        let path = scratch.path("busy.sock");
        let busy = socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap();
        bind(&busy, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        listen(&busy, 0).unwrap();
        let _waiting = UnixStream::connect(&path).unwrap();
        assert_eq!(stream_without_waiting(&path).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert!(listens(&path));
        drop(busy);
        // A program that another test is starting has it too, up to its exec.
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while listens(&path) {
            assert!(std::time::Instant::now() < end, "the file alone counts as listening");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(path.exists());
        assert!(!listens(&scratch.path("gone.sock")));
    }

    #[test]
    fn no_vm_is_no_answer() {
        let scratch = Scratch::new();
        assert_eq!(
            QmpMonitor::default().ask(&scratch.path("gone.sock"), &Command::bare("query-status")),
            None
        );
    }

    #[test]
    fn a_refusal_counts_as_failed() {
        assert!(failed(&None));
        assert!(failed(&Some(json!({"error": {"desc": "locked"}}))));
        assert!(!failed(&Some(json!({"return": {}}))));
    }

    #[test]
    fn qmp_sock_still_wins_over_vmm_sock_when_qmp_is_active() {
        let scratch = Scratch::new();
        let run = scratch.path("both");
        std::fs::create_dir_all(&run).unwrap();
        let qmp_path = run.join(MAIN_SOCKET);
        let qmp_listener = UnixListener::bind(&qmp_path).unwrap();
        let vmm_path = run.join(crate::vmm_control::VMM_CONTROL_SOCKET);
        let _vmm_listener = UnixListener::bind(&vmm_path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = qmp_listener.accept().unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            stream.write_all(b"{\"QMP\": {}}\n").unwrap();
            let _ = lines.next();
            stream.write_all(b"{\"return\": {}}\n").unwrap();
            let _ = lines.next();
            stream.write_all(b"{\"return\": {\"status\": \"running\"}}\n").unwrap();
        });
        let reply = QmpMonitor::default().ask(&qmp_path, &Command::bare("query-status")).unwrap();
        assert_eq!(reply["return"]["status"], "running");
        server.join().unwrap();
    }

    /// The folder is the VM's to write in, and what the app says there is for that VM alone.
    #[test]
    fn a_link_in_a_monitor_s_place_leads_no_command_and_no_file_to_another_vm() {
        use std::os::fd::AsFd;
        let scratch = Scratch::new();
        let (theirs, socket) = (scratch.path("theirs.sock"), scratch.path(MAIN_SOCKET));
        let listener = UnixListener::bind(&theirs).unwrap();
        listener.set_nonblocking(true).unwrap();
        for name in [MAIN_SOCKET, vmm_control::VMM_CONTROL_SOCKET] {
            std::os::unix::fs::symlink(&theirs, scratch.path(name)).unwrap();
        }
        let file = std::fs::File::open("/dev/null").unwrap();
        let command = Command::bare("query-status");
        let monitor = QmpMonitor::default();
        assert_eq!(monitor.ask(&socket, &command), None);
        assert_eq!(ask_with_listener(&socket, &command), None);
        assert!(monitor.ask_handing(&socket, file.as_fd(), &[Command::bare("add-fd")]).is_empty());
        assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock, "nobody called");
    }

    #[test]
    fn unsupported_fd_handover_on_vmm_sock_returns_explicit_error() {
        use std::os::fd::AsFd;
        let scratch = Scratch::new();
        let vmm_path = scratch.path(crate::vmm_control::VMM_CONTROL_SOCKET);
        let _listener = UnixListener::bind(&vmm_path).unwrap();
        let file = std::fs::File::open("/dev/null").unwrap();
        let commands = [Command::bare("add-fd"), Command::bare("blockdev-add")];
        let answers = QmpMonitor::default().ask_handing(&vmm_path, file.as_fd(), &commands);
        assert_eq!(answers.len(), 1);
        assert!(failed(&answers.first().cloned()), "{answers:?}");
        assert!(answers[0]["error"]["desc"].as_str().unwrap().contains("not supported"), "{answers:?}");
    }
}
