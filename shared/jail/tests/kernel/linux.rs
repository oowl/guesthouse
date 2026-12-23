//! The cases for Linux's jail.

use guesthouse_jail::launch::{Passt, Tap, open_tap, start_passt};
use guesthouse_jail::seccomp::{self, Threads, trap};
use guesthouse_jail::{Grant, Plan, Ports, Support, filters, landlock};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::{Duration, UNIX_EPOCH};

/// Linux `fchmodat2` (same number on every architecture; `libc` lacks it on some targets).
const SYS_FCHMODAT2: libc::c_long = 452;

const CASE_VARIABLE: &str = "JAIL_TEST_CASE";
const FOLDER_VARIABLE: &str = "JAIL_TEST_FOLDER";

fn folder() -> PathBuf {
    env::var_os(FOLDER_VARIABLE).unwrap().into()
}

fn refused(result: std::io::Result<impl Sized>) -> bool {
    matches!(result, Err(error) if error.kind() == ErrorKind::PermissionDenied)
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

fn files_and_ports() {
    let folder = folder();
    let allowed_port = free_port();
    let mut plan = Plan::default();
    plan.grant(Grant::Read, folder.join("mine"));
    plan.network.tcp_bind = Ports::Only(vec![allowed_port]);
    landlock::apply(&plan).unwrap();
    assert_eq!(fs::read_to_string(folder.join("mine/file")).unwrap(), "mine");
    assert!(refused(fs::read(folder.join("theirs/file"))), "another folder");
    assert!(refused(fs::write(folder.join("mine/new"), "")), "a read grant can't make files");
    assert!(TcpListener::bind(("127.0.0.1", allowed_port)).is_ok());
    assert!(refused(TcpListener::bind(("127.0.0.1", free_port_outside()))), "a port not granted");
}

/// Any port but the granted one. Binding to port 0 picks one, which a jail refuses too.
fn free_port_outside() -> u16 {
    40_000 + (process::id() % 1000) as u16
}

fn devices() {
    let mut plan = Plan::default();
    plan.grant(Grant::Device, "/dev/null");
    landlock::apply(&plan).unwrap();
    assert!(fs::write("/dev/null", "gone").is_ok());
    assert!(refused(fs::read("/dev/zero")));
}

fn unix_sockets() {
    let folder = folder();
    let (granted, other) = (folder.join("granted.sock"), folder.join("other.sock"));
    let _listeners = [UnixListener::bind(&granted).unwrap(), UnixListener::bind(&other).unwrap()];
    let mut plan = Plan::default();
    plan.grant(Grant::Socket, &granted);
    landlock::apply(&plan).unwrap();
    assert!(UnixStream::connect(&granted).is_ok());
    if landlock::abi() >= 9 {
        assert!(refused(UnixStream::connect(&other)));
    }
}

fn daemon_calls() {
    trap::report_refusals().unwrap();
    seccomp::install(&filters::daemon(process::id() as i32), Threads::All).unwrap();
    assert!(refused(TcpListener::bind(("127.0.0.1", 0))), "no new sockets");
    let fork = unsafe { libc::fork() };
    assert_eq!(fork, -1, "no new process");
    let traced = unsafe { libc::ptrace(libc::PTRACE_ATTACH, libc::getppid(), 0, 0) };
    assert_eq!((traced, std::io::Error::last_os_error().raw_os_error()), (-1, Some(libc::ENOSYS)));
    let (reader, _writer) = std::io::pipe().unwrap();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&reader);
    for command in [libc::F_SETOWN, 10] {
        assert_eq!(unsafe { libc::fcntl(fd, command, libc::getppid()) }, -1, "no process signalled for it");
    }
    let owner = unsafe { libc::getppid() };
    assert_eq!(unsafe { libc::ioctl(fd, 0x8901, &raw const owner) }, -1);
    assert!(unsafe { libc::fcntl(fd, libc::F_GETFL) } >= 0, "other commands still work");
    let mut pair = [0; 2];
    let datagrams = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, pair.as_mut_ptr()) };
    assert_eq!(datagrams, -1, "no datagram pair");
    assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) }, 0);
    let thread = std::thread::spawn(|| 7).join();
    assert_eq!(thread.ok(), Some(7), "threads still start");
    let status = fs::read_to_string("/proc/self/status").unwrap();
    assert!(status.lines().any(|line| line.split_whitespace().eq(["NoNewPrivs:", "1"])));
    assert!(status.lines().any(|line| line.split_whitespace().eq(["Seccomp:", "2"])));
}

fn qemu_calls() {
    seccomp::install(&filters::qemu(false, false, false), Threads::This).unwrap();
    let traced = unsafe { libc::ptrace(libc::PTRACE_ATTACH, libc::getppid(), 0, 0) };
    assert_eq!((traced, std::io::Error::last_os_error().raw_os_error()), (-1, Some(libc::EPERM)));
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    let byte = 0u8;
    assert_eq!(unsafe { libc::ioctl(0, libc::TIOCSTI, &raw const byte) }, -1);
    // QEMU still runs programs and threads.
    assert!(UnixStream::pair().is_ok());
    assert!(Command::new("/usr/bin/true").status().unwrap().success());
}

const TAP_AT: i32 = 7;

/// Stands in for QEMU's bridge helper: sends an open file back through the descriptor it's told of.
fn pretend_bridge_helper() {
    let arguments: Vec<String> = env::args().collect();
    assert_eq!(arguments[1], "--use-vnet");
    assert_eq!(arguments[3], "--br=br7");
    let socket: i32 = arguments[2].strip_prefix("--fd=").unwrap().parse().unwrap();
    let device = fs::File::open("/dev/null").unwrap();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&device);
    let space = unsafe { libc::CMSG_SPACE(size_of::<i32>() as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut byte = [0u8; 1];
    let mut part = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<i32>() as u32) as usize;
        libc::CMSG_DATA(header).cast::<i32>().write_unaligned(fd);
        assert_eq!(libc::sendmsg(socket, &raw const message, 0), 1);
    }
}

fn bridged_device() {
    let tap = Tap { helper: env::current_exe().unwrap(), bridge: "br7".to_owned(), fd: TAP_AT };
    open_tap(&tap).unwrap();
    let target = fs::read_link(format!("/proc/self/fd/{TAP_AT}")).unwrap();
    assert_eq!(target, Path::new("/dev/null"));
    let flags = unsafe { libc::fcntl(TAP_AT, libc::F_GETFD) };
    assert_eq!(flags & libc::FD_CLOEXEC, 0, "it stays open for QEMU");
}

const PASST_VARIABLE: &str = "JAIL_TEST_PASST";
const PASST_AT: i32 = 11;

/// Stands in for passt: checks its words, then answers one message on the socket it was given.
fn pretend_passt() {
    let arguments: Vec<String> = env::args().skip(1).collect();
    assert_eq!(arguments[..4], ["--quiet", "--one", "--foreground", "--fd"]);
    let socket: i32 = arguments[4].parse().unwrap();
    let mut message = [0u8; 4];
    let read = unsafe { libc::read(socket, message.as_mut_ptr().cast(), message.len()) };
    unsafe { libc::write(socket, message.as_ptr().cast(), read as usize) };
}

fn passt_connection() {
    let pid_file = folder().join("passt.pid");
    let passt = Passt {
        program: env::current_exe().unwrap(),
        fd: PASST_AT,
        pid_file: pid_file.clone(),
        words: vec!["--quiet".into(), "--one".into()],
        only_through: None,
    };
    // SAFETY: the variable is set before any thread exists.
    unsafe { env::set_var(PASST_VARIABLE, "1") };
    start_passt(&passt).unwrap();
    let flags = unsafe { libc::fcntl(PASST_AT, libc::F_GETFD) };
    assert_eq!(flags & libc::FD_CLOEXEC, 0, "it stays open for QEMU");
    let sent = unsafe { libc::write(PASST_AT, b"ping".as_ptr().cast(), 4) };
    assert_eq!(sent, 4);
    let mut answer = [0u8; 4];
    let read = unsafe { libc::read(PASST_AT, answer.as_mut_ptr().cast(), 4) };
    assert_eq!((read, &answer), (4, b"ping"), "passt's end is the other end of QEMU's");
    let noted = fs::read_to_string(pid_file).unwrap();
    let (pid, started) = noted.trim().split_once(' ').unwrap();
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let still = guesthouse_jail::launch::start_time(&stat).map(|time| time.to_string());
    assert!(still.is_none() || still.as_deref() == Some(started), "{noted} is passt's");
}

fn qemu_with_no_new_unix_sockets() {
    seccomp::install(&filters::qemu(true, false, false), Threads::This).unwrap();
    assert!(
        refused(UnixStream::connect("/run/user/1000/bus"))
            || unsafe { *libc::__errno_location() } == libc::EPERM
    );
    let made = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert_eq!((made, std::io::Error::last_os_error().raw_os_error()), (-1, Some(libc::EPERM)));
    assert!(UnixStream::pair().is_ok(), "a pair reaches nothing");
    assert!(TcpListener::bind(("127.0.0.1", 0)).is_ok(), "the user network stays");
}

/// System V's shared memory, queues and semaphores, which no path names.
fn qemu_shared_memory() {
    seccomp::install(&filters::qemu(false, false, false), Threads::This).unwrap();
    let failed = |done: i64| done == -1;
    unsafe {
        assert!(failed(libc::shmget(libc::IPC_PRIVATE, 4096, libc::IPC_CREAT | 0o600).into()), "shmget");
        assert!(failed(libc::shmat(0, std::ptr::null(), 0) as i64), "shmat");
        assert!(failed(libc::msgget(libc::IPC_PRIVATE, libc::IPC_CREAT | 0o600).into()), "msgget");
        assert!(failed(libc::semget(libc::IPC_PRIVATE, 1, libc::IPC_CREAT | 0o600).into()), "semget");
    }
}

/// The calls that change a file by its path, which Landlock doesn't cover. Each is refused on a file
/// outside the plan, and the ones on a descriptor still work on a file QEMU has open.
fn qemu_file_metadata() {
    let folder = folder();
    let mut plan = Plan::default();
    plan.grant(Grant::Write, folder.join("mine/file"));
    landlock::apply(&plan).unwrap();
    seccomp::install(&filters::qemu(false, false, false), Threads::This).unwrap();
    let theirs =
        std::ffi::CString::new(folder.join("theirs/file").into_os_string().into_encoded_bytes()).unwrap();
    let failed = |done: i64| done == -1;
    unsafe {
        assert!(failed(libc::chmod(theirs.as_ptr(), 0o644).into()), "chmod");
        assert!(failed(libc::fchmodat(libc::AT_FDCWD, theirs.as_ptr(), 0o644, 0).into()), "fchmodat");
        assert!(failed(libc::syscall(SYS_FCHMODAT2, libc::AT_FDCWD, theirs.as_ptr(), 0o644, 0)), "fchmodat2");
        assert!(failed(libc::chown(theirs.as_ptr(), libc::getuid(), libc::getgid()).into()), "chown");
        assert!(failed(libc::lchown(theirs.as_ptr(), libc::getuid(), libc::getgid()).into()), "lchown");
        assert!(failed(libc::utimes(theirs.as_ptr(), std::ptr::null()).into()), "utimes");
        assert!(
            failed(libc::utimensat(libc::AT_FDCWD, theirs.as_ptr(), std::ptr::null(), 0).into()),
            "utimensat"
        );
        let (name, value) = (c"user.note", b"x");
        assert!(
            failed(libc::setxattr(theirs.as_ptr(), name.as_ptr(), value.as_ptr().cast(), 1, 0).into()),
            "setxattr"
        );
        assert!(
            failed(libc::lsetxattr(theirs.as_ptr(), name.as_ptr(), value.as_ptr().cast(), 1, 0).into()),
            "lsetxattr"
        );
        assert!(failed(libc::removexattr(theirs.as_ptr(), name.as_ptr()).into()), "removexattr");
        assert!(failed(libc::truncate(theirs.as_ptr(), 0).into()), "truncate");
    }
    let mine = fs::File::options().write(true).open(folder.join("mine/file")).unwrap();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&mine);
    assert_eq!(unsafe { libc::fchmod(fd, 0o600) }, 0, "on a descriptor it has");
    assert!(mine.set_len(0).is_ok(), "ftruncate on a descriptor it has");
    let theirs = fs::metadata(folder.join("theirs/file")).unwrap();
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&theirs.permissions()) & 0o777, 0o600, "unchanged");
}

fn makes(family: i32, kind: i32, protocol: i32) -> bool {
    let made = unsafe { libc::socket(family, kind, protocol) };
    if made >= 0 {
        unsafe { libc::close(made) };
    }
    made >= 0
}

/// TCP and UDP for the user network, netlink, and unix sockets for sound; nothing else.
fn qemu_socket_kinds() {
    seccomp::install(&filters::qemu(false, false, false), Threads::This).unwrap();
    use libc::{AF_INET, AF_INET6, AF_NETLINK, AF_PACKET, AF_UNIX, AF_VSOCK, SOCK_CLOEXEC, SOCK_DGRAM};
    use libc::{SOCK_RAW, SOCK_SEQPACKET, SOCK_STREAM};
    assert!(makes(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0) && makes(AF_INET6, SOCK_STREAM, libc::IPPROTO_TCP));
    assert!(makes(AF_INET, SOCK_DGRAM, 0) && makes(AF_INET6, SOCK_DGRAM, libc::IPPROTO_UDP));
    assert!(makes(AF_UNIX, SOCK_STREAM, 0), "for sound");
    assert!(makes(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT));
    assert!(
        !makes(AF_INET, SOCK_STREAM, libc::IPPROTO_SCTP)
            && !makes(AF_INET6, SOCK_SEQPACKET, libc::IPPROTO_SCTP)
    );
    assert!(
        !makes(AF_INET, SOCK_STREAM, libc::IPPROTO_MPTCP)
            && !makes(AF_INET, SOCK_DGRAM, libc::IPPROTO_UDPLITE)
    );
    assert!(
        !makes(AF_INET, SOCK_DGRAM, libc::IPPROTO_ICMP) && !makes(AF_INET6, SOCK_DGRAM, libc::IPPROTO_ICMPV6)
    );
    assert!(!makes(AF_INET, SOCK_RAW, libc::IPPROTO_RAW));
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EAFNOSUPPORT),
        "the filter's answer"
    );
    assert!(!makes(AF_VSOCK, SOCK_STREAM, 0) && !makes(AF_PACKET, SOCK_DGRAM, 0));
    let mut pair = [0; 2];
    assert_eq!(
        unsafe { libc::socketpair(AF_UNIX, SOCK_DGRAM, 0, pair.as_mut_ptr()) },
        -1,
        "no datagram pair"
    );
    assert_eq!(unsafe { libc::socketpair(AF_UNIX, SOCK_STREAM, 0, pair.as_mut_ptr()) }, 0);
}

/// As `guesthouse-fsd` does it for a guest, and as nothing else in there may.
fn times_of_a_share() {
    let file = fs::File::open(folder().join("mine/file")).unwrap();
    let theirs = CString::new(folder().join("theirs/file").into_os_string().into_vec()).unwrap();
    seccomp::install(&filters::kosm_fs_supervisor(true), Threads::This).unwrap();
    let then = UNIX_EPOCH + Duration::from_secs(1_234_567_890);
    file.set_modified(then).unwrap();
    assert_eq!(file.metadata().unwrap().modified().unwrap(), then);
    let changed = unsafe { libc::utimensat(libc::AT_FDCWD, theirs.as_ptr(), std::ptr::null(), 0) };
    assert_eq!((changed, std::io::Error::last_os_error().raw_os_error()), (-1, Some(libc::EPERM)));
}

fn times_of_a_share_only_read() {
    let file = fs::File::open(folder().join("mine/file")).unwrap();
    seccomp::install(&filters::kosm_fs_supervisor(false), Threads::This).unwrap();
    assert!(refused(file.set_modified(UNIX_EPOCH)));
}

fn denied(done: i64) -> bool {
    done == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// What a guest that has taken over `guesthouse-share` would try, with a file of the folder open.
fn a_taken_over_share_server(writable: bool) {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    let mine = folder().join("mine");
    let peer = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let mut plan = Plan::default();
    plan.grant(if writable { Grant::Own } else { Grant::Read }, &mine);
    landlock::apply(&plan).unwrap();
    let file = fs::File::open(mine.join("file")).unwrap();
    let before = file.metadata().unwrap();
    seccomp::install(&filters::share_server(writable), Threads::All).unwrap();

    use libc::{AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, SOCK_DGRAM, SOCK_RAW, SOCK_STREAM};
    for (family, kind) in [
        (AF_INET, SOCK_DGRAM),
        (AF_INET6, SOCK_DGRAM),
        (AF_INET, SOCK_STREAM),
        (AF_UNIX, SOCK_STREAM),
        (AF_UNIX, SOCK_DGRAM),
        (AF_NETLINK, SOCK_RAW),
    ] {
        assert!(denied(unsafe { libc::socket(family, kind, 0) }.into()), "socket {family} {kind}");
    }
    let address = peer.as_raw_fd();
    assert!(denied(unsafe { libc::connect(address, std::ptr::null(), 0) }.into()), "connect");

    let fd = file.as_raw_fd();
    let (name, value) = (c"user.note", b"x");
    // `FS_IOC_SETFLAGS`, with the flag that lets nobody change the file any more left out.
    let (set_flags, no_flags) = (0x4008_6602_u32, 0_i64);
    unsafe {
        assert!(denied(libc::fchmod(fd, 0o644).into()), "fchmod");
        assert!(denied(libc::fchown(fd, libc::getuid(), libc::getgid()).into()), "fchown");
        let set = libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), 1, 0);
        assert!(denied(set.into()), "fsetxattr");
        assert!(denied(libc::fremovexattr(fd, name.as_ptr()).into()), "fremovexattr");
        assert!(denied(libc::ioctl(fd, set_flags as _, &raw const no_flags).into()), "FS_IOC_SETFLAGS");
        let page = libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert!(denied(page as i64), "memory to run code in");
        assert!(denied(libc::execv(c"/bin/true".as_ptr(), [std::ptr::null()].as_ptr()).into()), "execve");
        assert!(denied(libc::fork().into()), "fork");
        let mut limit: libc::rlimit64 = std::mem::zeroed();
        let mut of_the_parent =
            |new| libc::prlimit64(libc::getppid(), libc::RLIMIT_NOFILE, new, &raw mut limit);
        assert!(denied(of_the_parent(std::ptr::null()).into()), "another process's limits");
        assert!(denied(libc::kill(libc::getppid(), 0).into()), "kill");
        assert!(denied(libc::fcntl(fd, libc::F_SETOWN, libc::getppid()).into()), "F_SETOWN");
        assert!(denied(libc::flock(fd, libc::LOCK_SH).into()) != writable, "flock");
        let theirs = CString::new(folder().join("theirs/file").into_os_string().into_vec()).unwrap();
        let times = libc::utimensat(libc::AT_FDCWD, theirs.as_ptr(), std::ptr::null(), 0);
        assert!(denied(times.into()), "times by a path");
    }
    let then = UNIX_EPOCH + Duration::from_secs(1_234_567_890);
    assert_eq!(file.set_modified(then).is_ok(), writable, "times of a file it has open");

    let after = file.metadata().unwrap();
    assert_eq!(after.permissions().mode(), before.permissions().mode());
    if !writable {
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert!(refused(fs::write(mine.join("file"), "changed")));
        assert!(refused(fs::write(mine.join("new"), "")));
        assert!(refused(fs::rename(mine.join("file"), mine.join("other"))));
        assert!(refused(fs::remove_file(mine.join("file"))));
        assert!(refused(fs::create_dir(mine.join("folder"))));
    }
    assert_eq!(fs::read_to_string(mine.join("file")).unwrap(), "mine", "it still serves the folder");
    assert_eq!(std::thread::spawn(|| 7).join().ok(), Some(7), "and starts its workers");
}

fn share_server() {
    a_taken_over_share_server(true);
}

fn share_server_only_read() {
    a_taken_over_share_server(false);
}

const CASES: [(&str, fn()); 15] = [
    ("share_server", share_server),
    ("share_server_only_read", share_server_only_read),
    ("times_of_a_share", times_of_a_share),
    ("times_of_a_share_only_read", times_of_a_share_only_read),
    ("qemu_file_metadata", qemu_file_metadata),
    ("qemu_shared_memory", qemu_shared_memory),
    ("qemu_socket_kinds", qemu_socket_kinds),
    ("qemu_with_no_new_unix_sockets", qemu_with_no_new_unix_sockets),
    ("passt_connection", passt_connection),
    ("bridged_device", bridged_device),
    ("files_and_ports", files_and_ports),
    ("devices", devices),
    ("unix_sockets", unix_sockets),
    ("daemon_calls", daemon_calls),
    ("qemu_calls", qemu_calls),
];

fn set_up(folder: &Path) {
    for (name, text) in [("mine", "mine"), ("theirs", "theirs")] {
        fs::create_dir_all(folder.join(name)).unwrap();
        fs::write(folder.join(name).join("file"), text).unwrap();
        let file = folder.join(name).join("file");
        fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    }
}

pub fn main() {
    if env::args().nth(1).as_deref() == Some("--use-vnet") {
        pretend_bridge_helper();
        return;
    }
    if env::var_os(PASST_VARIABLE).is_some() {
        pretend_passt();
        return;
    }
    if let Ok(case) = env::var(CASE_VARIABLE) {
        let (_, run) = CASES.iter().find(|(name, _)| *name == case).unwrap();
        run();
        return;
    }
    if let Some(refusal) = Support::probe().refusal() {
        println!("skipped: {refusal}");
        return;
    }
    let mut failed = Vec::new();
    for (name, _) in CASES {
        let folder = env::temp_dir().join(format!("gh-jail-{}-{name}", process::id()));
        set_up(&folder);
        let done = Command::new(env::current_exe().unwrap())
            .env(CASE_VARIABLE, name)
            .env(FOLDER_VARIABLE, &folder)
            .status()
            .unwrap();
        let _ = fs::remove_dir_all(&folder);
        println!("{name} ... {}", if done.success() { "ok" } else { "FAILED" });
        if !done.success() {
            failed.push(name);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}
