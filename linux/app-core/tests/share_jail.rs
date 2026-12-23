//! What a guest does to its shared folder works in the jail of the folder's server, on the socket of the
//! native backend and on a connection of QEMU's alike, and the server is in that jail.
#![cfg(target_os = "linux")]

use guesthouse_app_core::testing::Scratch;
use guesthouse_jail::Support;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

const KEY: &str = "abc123";
/// More than any buffer on the way holds.
const BIG: usize = 5 << 20;

/// How the guest's connections come to the server.
enum Way {
    /// Every one to a server beside this program, which ends with it.
    Socket(PathBuf, Child),
    /// Each to a server of its own, as QEMU's user network starts it.
    Qemu(Mutex<Vec<Child>>),
}

struct Shared {
    folder: Scratch,
    access: &'static str,
    way: Way,
}

fn command(folder: &Scratch, access: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_guesthouse-share"));
    command.env("SHARE", folder.path("shared")).env("SHARE_KEY", KEY).env("SHARE_ACCESS", access);
    command
}

/// The same folder on both ways.
fn both_ways(access: &'static str) -> [Shared; 2] {
    [true, false].map(|on_a_socket| {
        let folder = Scratch::new();
        folder.write("shared/notes.txt", "for the guest");
        folder.write("shared/big", vec![b'b'; BIG]);
        if !on_a_socket {
            return Shared { folder, access, way: Way::Qemu(Mutex::default()) };
        }
        let socket = folder.path("share.sock");
        let mut program = command(&folder, access)
            .arg("--socket")
            .arg(&socket)
            .args(["--", "sh", "-c", "echo started; exec cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        program.stdout.as_mut().unwrap().read_exact(&mut [0; 8]).unwrap();
        Shared { folder, access, way: Way::Socket(socket, program) }
    })
}

impl Drop for Shared {
    fn drop(&mut self) {
        let programs = match &mut self.way {
            Way::Socket(_, program) => std::slice::from_mut(program),
            Way::Qemu(servers) => servers.get_mut().unwrap(),
        };
        for program in programs {
            let _ = program.kill();
            let _ = program.wait();
        }
    }
}

impl Shared {
    fn path(&self, name: &str) -> PathBuf {
        self.folder.path("shared").join(name)
    }

    /// A connection of the guest's, and the server's pid.
    fn connect(&self) -> (UnixStream, u32) {
        let servers = match &self.way {
            Way::Socket(socket, _) => {
                let stream = UnixStream::connect(socket).unwrap();
                let pid = rustix::net::sockopt::socket_peercred(&stream).unwrap().pid;
                return (stream, pid.as_raw_nonzero().get().unsigned_abs());
            }
            Way::Qemu(servers) => servers,
        };
        let (stream, theirs) = UnixStream::pair().unwrap();
        let end = || Stdio::from(OwnedFd::from(theirs.try_clone().unwrap()));
        let mut server = command(&self.folder, self.access);
        let server = server.stdin(end()).stdout(end()).stderr(end()).spawn().unwrap();
        let pid = server.id();
        servers.lock().unwrap().push(server);
        (stream, pid)
    }

    /// The status of the answer to one request, and its body.
    fn ask(&self, method: &str, name: &str, headers: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let (mut stream, _) = self.connect();
        let length = body.len();
        let head = format!(
            "{method} /{KEY}/{name} HTTP/1.1\r\nHost: 10.0.2.4\r\nConnection: close\r\n{headers}\
             Content-Length: {length}\r\n\r\n"
        );
        stream.write_all(&[head.as_bytes(), body].concat()).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        let end = answer.windows(4).position(|four| four == b"\r\n\r\n").expect("a whole head") + 4;
        let status = std::str::from_utf8(&answer[9..12]).unwrap().parse().unwrap();
        (status, answer.split_off(end))
    }

    fn does(&self, method: &str, name: &str, headers: &str, body: &[u8]) -> u16 {
        self.ask(method, name, headers, body).0
    }
}

fn to(name: &str) -> String {
    format!("Destination: http://10.0.2.4/{KEY}/{name}\r\n")
}

/// What Windows sends after it has copied a file.
const TIMES: &[u8] = br#"<?xml version="1.0"?><D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:"><D:set><D:prop><Z:Win32LastModifiedTime>Fri, 13 Feb 2009 23:31:30 GMT</Z:Win32LastModifiedTime></D:prop></D:set></D:propertyupdate>"#;

fn listed(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[test]
fn a_guest_can_do_all_it_does_to_a_folder_it_may_change() {
    for shared in both_ways("read-write") {
        let big = vec![b'n'; BIG];
        assert_eq!(shared.ask("GET", "big", "", b"").1.len(), BIG);
        assert_eq!(shared.ask("GET", "notes.txt", "Range: bytes=4-6\r\n", b""), (206, b"the".to_vec()));
        assert_eq!(shared.does("PUT", "new", "", &big), 201);
        assert_eq!(fs::read(shared.path("new")).unwrap(), big);
        assert_eq!(shared.does("PUT", "new", "", b"shorter"), 204);
        assert_eq!(fs::read(shared.path("new")).unwrap(), b"shorter");

        assert_eq!(shared.does("LOCK", "fresh", "", b""), 201);
        assert_eq!(shared.does("LOCK", "fresh", "", b""), 200);
        assert_eq!(shared.does("UNLOCK", "fresh", "", b""), 204);
        assert_eq!(shared.does("MKCOL", "one", "", b""), 201);
        assert_eq!(shared.does("MOVE", "fresh", &to("one/fresh"), b""), 201);
        assert_eq!(shared.does("COPY", "big", &to("one/big"), b""), 201);
        assert_eq!(shared.does("COPY", "one", &to("two"), b""), 201);
        assert_eq!(fs::read(shared.path("two/big")).unwrap().len(), BIG);
        assert_eq!(shared.does("MOVE", "two", &to("one/two"), b""), 201);
        assert_eq!(shared.does("PROPFIND", "one", "Depth: 1\r\n", b""), 207);

        for name in ["new", "one"] {
            assert_eq!(shared.does("PROPPATCH", name, "", TIMES), 207);
        }
        assert_eq!(shared.does("DELETE", "one/two", "", b""), 204);
        assert_eq!(shared.does("DELETE", "new", "", b""), 204);
        assert_eq!(listed(&shared.path("")), ["big", "notes.txt", "one"]);
        assert_eq!(listed(&shared.path("one")), ["big", "fresh"]);
    }
}

#[test]
fn a_file_keeps_the_times_the_guest_gives_it() {
    for shared in both_ways("read-write") {
        assert_eq!(shared.does("PROPPATCH", "notes.txt", "", TIMES), 207);
        let modified = fs::metadata(shared.path("notes.txt")).unwrap().modified().unwrap();
        assert_eq!(modified, UNIX_EPOCH + Duration::from_secs(1_234_567_890));
    }
}

#[test]
fn a_guest_can_read_a_folder_it_may_only_read_and_changes_nothing() {
    for shared in both_ways("read-only") {
        assert_eq!(shared.ask("GET", "big", "", b"").1.len(), BIG);
        assert_eq!(shared.does("PROPFIND", "", "Depth: 1\r\n", b""), 207);
        assert_eq!(shared.does("LOCK", "notes.txt", "", b""), 200);
        for (method, headers) in
            [("PUT", ""), ("DELETE", ""), ("PROPPATCH", ""), ("MOVE", &to("x")), ("COPY", &to("x"))]
        {
            assert_eq!(shared.does(method, "notes.txt", headers, b""), 403, "{method}");
        }
        assert_eq!(shared.does("MKCOL", "x", "", b""), 403);
        assert_eq!(shared.does("LOCK", "x", "", b""), 403);
        assert_eq!(listed(&shared.path("")), ["big", "notes.txt"]);
    }
}

/// More than one worker at once, whose memory the C library then keeps apart.
#[test]
fn a_burst_of_connections_is_served() {
    for shared in both_ways("read-only") {
        std::thread::scope(|scope| {
            for _ in 0..40 {
                scope.spawn(|| assert_eq!(shared.ask("GET", "big", "", b"").1.len(), BIG));
            }
        });
    }
}

#[test]
fn whoever_answers_a_guest_is_in_the_filter() {
    if Support::probe().refusal().is_some() {
        return;
    }
    for access in ["read-only", "read-write"] {
        for shared in both_ways(access) {
            let (mut stream, pid) = shared.connect();
            stream
                .write_all(format!("GET /{KEY}/notes.txt HTTP/1.1\r\nHost: 10.0.2.4\r\n\r\n").as_bytes())
                .unwrap();
            stream.read_exact(&mut [0; 8]).unwrap();
            let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
            let says = |name, value| status.lines().any(|line| line.split_whitespace().eq([name, value]));
            assert!(says("Seccomp:", "2") && says("NoNewPrivs:", "1"), "{status}");
            // Root may look at any program.
            if !rustix::process::geteuid().is_root() {
                let refused = fs::read(format!("/proc/{pid}/environ")).unwrap_err();
                assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied, "the folder's key is in it");
            }
        }
    }
}
