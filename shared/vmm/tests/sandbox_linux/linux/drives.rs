// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Drives that were handed over, and threads that were moved.

use super::*;

/// The number the child finds its NBD socket at, as the app leaves the first drive.
const HANDED_FD: i32 = 40;

struct Zeros;

impl BlockDevice for Zeros {
    fn block_size(&self) -> u32 {
        4096
    }
    fn blocks(&self) -> u64 {
        64
    }
    fn read(&self, _lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        buffer.fill(0);
        Ok(())
    }
    fn write(&self, _lba: u64, _buffer: &[u8]) -> Result<(), BlockError> {
        Err(BlockError::Refused)
    }
    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// The CPUs a thread may run on, and the number it has for itself, as the app reads both.
fn thread_status(pid: u32, host: &str) -> (Vec<usize>, u32) {
    let status = fs::read_to_string(format!("/proc/{pid}/task/{host}/status")).expect("a thread's status");
    let field = |name: &str| status.lines().find_map(|line| line.strip_prefix(name)).unwrap().trim();
    let mut cpus = Vec::new();
    for part in field("Cpus_allowed_list:").split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        cpus.extend(first.parse::<usize>().unwrap()..=last.parse().unwrap());
    }
    (cpus, field("NSpid:").split_whitespace().next_back().unwrap().parse().unwrap())
}

/// Leaves a thread, by its number or 0 for the calling one, one CPU to run on.
fn put_thread_on(thread: libc::pid_t, cpu: usize) -> io::Result<()> {
    // SAFETY: a zeroed set is an empty one, `cpu` came from such a set, and the call only reads it.
    let done = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(thread, std::mem::size_of_val(&set), &set)
    };
    if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn current_thread_cpus() -> Vec<usize> {
    // SAFETY: the call fills the zeroed set, and only numbers within it are looked up.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        assert_eq!(libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set), 0);
        (0..libc::CPU_SETSIZE as usize).filter(|cpu| libc::CPU_ISSET(*cpu, &set)).collect()
    }
}

pub(super) fn handed_drives_and_moved_threads(exe: &Path, mode: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (served, handed) = UnixStream::pair().expect("socketpair");
    let server = std::thread::spawn(move || serve(served.try_clone().unwrap(), served, &Zeros));
    let mut cmd = Command::new(exe);
    cmd.env(SUBPROC_ENV, mode).env(SUBPROC_DIR_ENV, dir.path()).env_remove(JAIL_ENV_VAR);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let from = handed.as_raw_fd();
    // SAFETY: dup2 is all that runs between fork and exec, and `from` is open in the child too.
    unsafe {
        cmd.pre_exec(move || match libc::dup2(from, HANDED_FD) {
            fd if fd < 0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut child = cmd.spawn().expect("spawn the confined child");
    drop(handed);
    let mut said = io::BufReader::new(child.stdout.take().unwrap());
    // The child is this test's own and says one short line here.
    let line: Vec<u8> = said.by_ref().bytes().map(Result::unwrap).take_while(|b| *b != b'\n').collect();
    let line = String::from_utf8(line).unwrap();
    let mut words = line.split_whitespace().map(|word| word.parse::<usize>().unwrap());
    let (inner, pinned) = (words.next().expect("the child's words") as u32, words.next().unwrap());

    // By the number it has for itself, one of the child's threads is the vCPU's.
    let tasks = fs::read_dir(format!("/proc/{}/task", child.id())).unwrap();
    let names: Vec<String> = tasks.map(|task| task.unwrap().file_name().into_string().unwrap()).collect();
    let found: Vec<&String> =
        names.iter().filter(|name| thread_status(child.id(), name).1 == inner).collect();
    assert_eq!(found.len(), 1, "{names:?} have one {inner}");
    let host = found[0];
    assert_eq!(thread_status(child.id(), host).0, [pinned], "--cpu-pin's own pinning came first");

    // The app then moves it from outside, though it is confined, not dumpable and in a user namespace.
    let me = std::process::id();
    let (allowed, _) = thread_status(me, &me.to_string());
    let target = allowed.iter().copied().find(|cpu| *cpu != pinned).unwrap_or(pinned);
    put_thread_on(host.parse().unwrap(), target).expect("sched_setaffinity from outside");
    assert_eq!(thread_status(child.id(), host).0, [target]);

    child.stdin.take().unwrap().write_all(b"go\n").unwrap();
    let mut rest = String::new();
    said.read_to_string(&mut rest).unwrap();
    assert!(child.wait().unwrap().success(), "{mode} child failed: {rest}");
    assert_eq!(rest.trim(), target.to_string(), "the thread itself sees where it was put");
    assert!(server.join().unwrap().is_ok());
}

/// A VM that only notes which keys go down and up.
#[derive(Default)]
struct Typed(std::sync::Mutex<Vec<bool>>);

impl VmControlTarget for Typed {
    fn status(&self) -> VmStatus {
        VmStatus { running: true, paused: false, online_vcpus: 1, total_vcpus: 1, exit_reason: None }
    }
    fn stop(&self) -> Result<(), String> {
        Ok(())
    }
    fn cont(&self) -> Result<(), String> {
        Ok(())
    }
    fn powerdown(&self) -> Result<(), String> {
        Ok(())
    }
    fn reset(&self) -> Result<(), String> {
        Ok(())
    }
    fn quit(&self) {}
    fn send_key(&self, _qcode: &str) -> Result<(), String> {
        Ok(())
    }
    fn send_input(&self, events: &[VmmInputEvent]) -> Result<(), String> {
        let downs = events.iter().filter_map(|event| match event {
            VmmInputEvent::Key { down, .. } => Some(*down),
            _ => None,
        });
        self.0.lock().unwrap().extend(downs);
        Ok(())
    }
    fn block_stats(&self) -> BlockStats {
        BlockStats::default()
    }
    fn audio_mixer(&self, _desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
        Err(String::new())
    }
    fn accel_stats(&self) -> AccelStats {
        AccelStats::default()
    }
}

pub(super) fn run_handed_drives_and_moved_threads_child(namespaces: bool) {
    let handed = HandedDrive { fd: HANDED_FD, kind: HandedDriveKind::Nbd };
    let drive = open_handed_drive(handed, "gh-parts".into()).expect("take the handed socket");
    assert_eq!((drive.capacity_bytes(), drive.logical_block_size()), (64 * 4096, 4096));
    let file = tempfile::tempfile().expect("a file");
    // The window's socket is made before confinement too, and served after. A window that came in
    // between waits: no socket can be opened from here on.
    let folder = tempfile::tempdir().expect("a folder");
    let input_path = folder.path().join("input.sock");
    let bound_input = BoundInputSocket::bind(&input_path).expect("bind input.sock");
    let mut window = UnixStream::connect(&input_path).expect("a window");
    if namespaces {
        // A host that forbids these is one the app wraps the VMM in bubblewrap on.
        let made = try_unshare_vmm_namespaces().expect("namespaces");
        eprintln!("handed_drives_and_moved_threads: {made:?}");
    }
    let status = enter_strict_with_drives(&[], true).expect("enter_strict_with_drives");
    assert_eq!(status, SandboxStatus::Applied { unlink_rules: 0 });
    assert_confined_thread_flags();
    assert_vmm_non_dumpable();

    // Discard gets as far as the file, which has none. No other block ioctl gets anywhere.
    let ioctl = |request: u32| {
        let range = [0u64, 4096];
        // SAFETY: each of these reads or writes at most the two words given, on an open file.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), request as libc::Ioctl, range.as_ptr()) };
        assert_eq!(rc, -1);
        io::Error::last_os_error()
    };
    assert_eq!(ioctl(0x1277).raw_os_error(), Some(libc::ENOTTY), "BLKDISCARD");
    for (request, name) in [(0x125d, "BLKROSET"), (0x125f, "BLKRRPART"), (0x8008_1272, "BLKGETSIZE64")] {
        assert_eperm(&ioctl(request), name);
    }

    let mut back = vec![9u8; 8192];
    // SAFETY: the span is all of `back`.
    unsafe { drive.readv(4096, &mut [(back.as_mut_ptr(), back.len())]) }.expect("read inside the jail");
    assert!(back.iter().all(|byte| *byte == 0));
    // SAFETY: the span is all of `back`.
    let refused = unsafe { drive.writev(0, &[(back.as_ptr(), back.len())]) }.unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
    drive.flush().expect("flush inside the jail");

    let typed = Arc::new(Typed::default());
    let input = bound_input.start(typed.clone()).expect("serve input.sock inside the jail");
    window
        .write_all(
            b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"input-send-event\",\"arguments\":{\"events\":[\
                {\"type\":\"key\",\"data\":{\"key\":{\"type\":\"number\",\"data\":30},\"down\":true}}]}}\n",
        )
        .unwrap();
    let mut answers = Vec::new();
    for byte in io::BufReader::new(&window).bytes() {
        answers.push(byte.expect("an answer inside the jail"));
        if answers.iter().filter(|byte| **byte == b'\n').count() == 3 {
            break;
        }
    }
    let answers = String::from_utf8(answers).unwrap();
    assert!(answers.contains("QMP") && answers.ends_with("{\"return\":{}}\n"), "{answers}");
    drop(window);
    // The window went with a key held.
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while *typed.0.lock().unwrap() != [true, false] {
        assert!(std::time::Instant::now() < end, "the key was never let go");
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(input);

    std::thread::spawn(|| {
        // As a vCPU's thread pins itself for `--cpu-pin`.
        let pinned = current_thread_cpus()[0];
        put_thread_on(0, pinned).expect("pin inside the jail");
        // SAFETY: gettid takes nothing.
        println!("{} {pinned}", unsafe { libc::gettid() });
        io::stdin().read_line(&mut String::new()).unwrap();
        let now = current_thread_cpus();
        assert_eq!(now.len(), 1);
        println!("{}", now[0]);
    })
    .join()
    .unwrap();
}
