// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One machine, two agents: `guesthouse-vm` starts a machine while the app's agent still clears up
//! after its last run. With stand-ins for the VMM, its helpers, the graphics process and the
//! decoder. What an agent clears up is its own run's, never the processes or files of the next.
#![cfg(target_os = "macos")]

mod support;

use guesthouse_core::agent::{Agent, Config};
use guesthouse_core::process::{self, Pid};
use guesthouse_core::protocol::Response;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);
/// The one machine's id.
const VM: &str = "vm";
/// What a run of it has beside its VMM, each by its pid file.
const BESIDE: [&str; 5] = ["host.pid", "vdec.pid", "audio-helper.pid", "net-helper.pid", "usb-helper.pid"];

/// A decoder that needs a second to end, as one held in the system's decoder does. It makes the
/// socket file too, which the VMM does for the real one, and goes when the test's folder does.
const SLOW_DECODER: &str = "#!/bin/sh\n\
    : > \"$2\"\n\
    trap 'sleep 1; exit 0' TERM\n\
    while [ -e \"$0\" ]; do sleep 0.1; done\n";

/// A helper that needs a second to end and takes its socket with it, as the real ones do.
const SLOW_HELPER: &str = "#!/bin/sh\n\
    : > \"$1\"\n\
    trap 'sleep 1; rm -f \"$1\"; exit 0' TERM\n\
    while [ -e \"$0\" ]; do sleep 0.1; done\n";

struct Support(PathBuf);

impl Drop for Support {
    fn drop(&mut self) {
        // A test that failed leaves its processes, and these are only ever its own.
        for name in BESIDE.into_iter().chain(["machine.pid"]) {
            if let Some(pid) = process::read_file(&self.run().join(name)) {
                process::terminate(&pid);
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Support {
    fn new() -> Support {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("ghc-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let support = Support(std::env::temp_dir().join(name));
        let _ = fs::remove_dir_all(&support.0);
        fs::create_dir_all(support.machine()).unwrap();
        for file in ["code.fd", "vars.fd", "disk.img"] {
            fs::write(support.machine().join(file), b"").unwrap();
        }
        let json = r#"{"name": "vm", "kind": "windows", "cores": 2, "memory_mb": 512,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"}"#;
        fs::write(support.machine().join("machine.json"), json).unwrap();
        support
    }

    fn machine(&self) -> PathBuf {
        self.0.join("Machines").join(VM)
    }

    fn run(&self) -> PathBuf {
        self.0.join("Run").join(VM)
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn agent(&self) -> Agent {
        Agent::new(Config {
            machines: self.0.join("Machines"),
            qemu: None,
            native_vmm: Some(support::vmm_binary(&self.0)),
            rmhost: None,
            pvg_host: Some(support::graphics_process(&self.0)),
            share: None,
            vdec: Some(self.script("guesthouse-vdec", SLOW_DECODER)),
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(5),
            second_press_after: Duration::from_secs(2),
            start_timeout: Duration::from_secs(10),
        })
    }

    /// The process `file` in the run folder names, which has to be there.
    fn named(&self, file: &str) -> Pid {
        process::read_file(&self.run().join(file)).unwrap_or_else(|| panic!("{file} is gone"))
    }

    /// A `sleep` of the test's own that `file` in the run folder names.
    fn sleeper(&self, file: &str) -> Sleeper {
        fs::create_dir_all(self.run()).unwrap();
        let child = Command::new("/bin/sleep").arg("600").spawn().unwrap();
        let pid = process::identify(child.id() as i32).unwrap();
        process::write_file(&self.run().join(file), &pid).unwrap();
        Sleeper(child)
    }

    /// The run that is on has all it was started with.
    fn assert_whole(&self) {
        let mut lost = Vec::new();
        for file in BESIDE.into_iter().chain(["machine.pid"]) {
            match process::read_file(&self.run().join(file)) {
                None => lost.push(format!("{file} is gone")),
                Some(pid) if !process::is_running(&pid) => lost.push(format!("{file}: ended")),
                Some(_) => {}
            }
        }
        for socket in ["vdec.sock", "audio-sup.sock", "net-sup.sock", "usb-sup.sock", "mic.sock"] {
            if !self.run().join(socket).exists() {
                lost.push(format!("{socket} is gone"));
            }
        }
        assert!(lost.is_empty(), "the run lost {lost:?}");
    }
}

struct Sleeper(Child);

impl Sleeper {
    fn runs(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn op(agent: &Agent, op: &str) -> Response {
    let line = format!(r#"{{"v":1,"id":1,"op":"{op}","machine":"{VM}"}}"#);
    serde_json::from_str(&agent.handle(&line)).unwrap()
}

fn state_of(agent: &Agent) -> String {
    let list: Response = serde_json::from_str(&agent.handle(r#"{"v":1,"id":1,"op":"list"}"#)).unwrap();
    list.machines.unwrap().into_iter().find(|state| state.machine == VM).unwrap().state
}

/// The agent is done with the run, however it ended.
fn ended(agent: &Agent) -> bool {
    matches!(state_of(agent).as_str(), "off" | "failed")
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn start(agent: &Agent) {
    let reply = op(agent, "start");
    assert!(reply.ok, "{:?}", reply.error);
    wait_for("the machine to run", || state_of(agent) == "running");
}

/// Takes the lock a start holds, as another process would.
fn start_elsewhere(machine: &Path) -> File {
    let folder = File::open(machine).unwrap();
    folder.try_lock().unwrap();
    folder
}

#[test]
fn a_start_right_after_a_stop_keeps_its_decoder_and_helpers() {
    let support = Support::new();
    let app = support.agent();
    start(&app);
    wait_for("the decoder", || support.run().join("vdec.sock").exists());
    let old: Vec<Pid> = BESIDE.iter().map(|file| support.named(file)).collect();
    assert!(op(&app, "shutdown").ok);
    // The VMM is gone and the app's agent waits for the decoder to end.
    wait_for("the VMM to go", || !support.run().join("machine.pid").exists());

    let cli = support.agent();
    start(&cli);
    wait_for("the app's agent to be done with its run", || state_of(&app) == "off");
    thread::sleep(Duration::from_millis(300));
    support.assert_whole();
    for pid in old {
        assert!(!process::is_running(&pid), "{pid:?} of the first run is left");
    }

    assert!(op(&cli, "force_off").ok);
    wait_for("the second run to end", || state_of(&cli) == "off");
}

#[test]
fn a_start_right_after_an_adopted_run_ends_keeps_its_helpers() {
    let support = Support::new();
    let mut vmm = support.sleeper("machine.pid");
    let mut helpers =
        ["audio-helper.pid", "net-helper.pid", "usb-helper.pid"].map(|file| support.sleeper(file));
    let decoder = Command::new(support.script("guesthouse-vdec", SLOW_DECODER))
        .arg("--socket")
        .arg(support.run().join("vdec.sock"))
        .spawn()
        .unwrap();
    let pid = process::identify(decoder.id() as i32).unwrap();
    process::write_file(&support.run().join("vdec.pid"), &pid).unwrap();
    let mut decoder = Sleeper(decoder);
    wait_for("the decoder", || support.run().join("vdec.sock").exists());

    let app = support.agent();
    vmm.0.kill().unwrap();
    vmm.0.wait().unwrap();
    wait_for("the end to be seen", || !support.run().join("machine.pid").exists());

    let cli = support.agent();
    start(&cli);
    wait_for("the app's agent to be done with its run", || ended(&app));
    thread::sleep(Duration::from_millis(300));
    support.assert_whole();
    wait_for("the first run's decoder to end", || !decoder.runs());
    for helper in &mut helpers {
        wait_for("the first run's helpers to end", || !helper.runs());
    }

    assert!(op(&cli, "force_off").ok);
    wait_for("the second run to end", || state_of(&cli) == "off");
}

#[test]
fn a_run_whose_folder_was_taken_over_ends_only_its_own_processes() {
    let support = Support::new();
    let app = support.agent();
    start(&app);
    wait_for("the decoder", || support.run().join("vdec.sock").exists());
    let own: Vec<Pid> = BESIDE.iter().map(|file| support.named(file)).collect();
    let vmm = support.named("machine.pid");

    // A start that was faster than the agent, up to where it has written what is its own.
    let _starting = start_elsewhere(&support.machine());
    let mut next = BESIDE.map(|file| support.sleeper(file));
    process::terminate(&vmm);
    wait_for("the agent to be done with its run", || ended(&app));
    for (pid, file) in own.iter().zip(BESIDE) {
        assert!(!process::is_running(pid), "the first run's process of {file} is left");
    }
    for (sleeper, file) in next.iter_mut().zip(BESIDE) {
        assert!(sleeper.runs(), "the next run's process of {file} was ended");
        assert_eq!(support.named(file).pid, sleeper.0.id() as i32);
    }
    assert!(support.run().join("vdec.sock").exists());
}

#[test]
fn slow_helpers_of_an_adopted_run_leave_the_next_runs_sockets() {
    let support = Support::new();
    let mut vmm = support.sleeper("machine.pid");
    let script = support.script("slow-helper", SLOW_HELPER);
    let mut helpers = ["audio", "net", "usb"].map(|name| {
        let socket = support.run().join(format!("{name}-sup.sock"));
        let child = Command::new(&script).arg(&socket).spawn().unwrap();
        let pid = process::identify(child.id() as i32).unwrap();
        process::write_file(&support.run().join(format!("{name}-helper.pid")), &pid).unwrap();
        wait_for("the helper", || socket.exists());
        Sleeper(child)
    });
    let app = support.agent();
    vmm.0.kill().unwrap();
    vmm.0.wait().unwrap();
    wait_for("the end to be seen", || !support.run().join("machine.pid").exists());
    let cli = support.agent();
    start(&cli);
    wait_for("the app's agent to be done with its run", || ended(&app));
    for helper in &mut helpers {
        wait_for("the first run's helpers to end", || !helper.runs());
    }
    thread::sleep(Duration::from_millis(300));
    support.assert_whole();
    assert!(op(&cli, "force_off").ok);
    wait_for("the second run to end", || state_of(&cli) == "off");
}

#[test]
fn a_copy_that_deletes_itself_goes_though_another_has_the_lock_as_it_stops() {
    let support = Support::new();
    fs::write(support.machine().join("delete-when-stopped"), b"").unwrap();
    let app = support.agent();
    start(&app);
    // As a snapshot or a `guesthouse-vm start` that looks for leftovers has it for a moment.
    let other = start_elsewhere(&support.machine());
    process::terminate(&support.named("machine.pid"));
    thread::sleep(Duration::from_secs(1));
    assert!(support.machine().exists());
    drop(other);
    wait_for("the copy to go", || !support.machine().exists());
}

#[test]
fn a_start_that_waited_while_its_machine_was_deleted_is_refused() {
    let support = Support::new();
    let clearing_up = start_elsewhere(&support.machine());
    let agent = support.agent();
    let reply = thread::scope(|scope| {
        let start = scope.spawn(|| op(&agent, "start"));
        thread::sleep(Duration::from_millis(500));
        fs::remove_dir_all(support.machine()).unwrap();
        drop(clearing_up);
        start.join().unwrap()
    });
    assert_eq!(reply.error.as_deref(), Some("vm was deleted when it stopped."));
}

#[test]
fn an_agent_leaves_a_machine_that_is_being_started_alone() {
    let support = Support::new();
    let mut started = BESIDE.map(|file| support.sleeper(file));
    let starting = start_elsewhere(&support.machine());
    drop(support.agent());
    thread::sleep(Duration::from_millis(300));
    for (sleeper, file) in started.iter_mut().zip(BESIDE) {
        assert!(sleeper.runs(), "the process of {file} was ended");
        assert!(support.run().join(file).exists(), "{file} is gone");
    }

    // With no start under way they are left over from one that failed.
    drop(starting);
    drop(support.agent());
    for sleeper in &mut started {
        wait_for("what was left to be ended", || !sleeper.runs());
    }
}

impl Support {
    fn write(&self, throwaway: bool) {
        let file = self.machine().join("machine.json");
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        json["throwaway"] = throwaway.into();
        fs::write(file, json.to_string()).unwrap();
    }

    /// A copy that deletes itself once stopped, as Duplicate makes it.
    fn mark(&self) {
        fs::write(self.machine().join("delete-when-stopped"), b"").unwrap();
        self.write(true);
    }
}

/// A graphics process that takes a second, so that there is a time between the two runs.
fn slow_graphics(support: &Support) {
    let real = support.0.join("graphics/real");
    fs::rename(support::graphics_process(&support.0), &real).unwrap();
    let body = format!("#!/bin/sh\nsleep 1\nexec '{}' \"$@\"\n", real.display());
    support.script("graphics/guesthouse-pvg-host", &body);
}

fn guest_restarts(support: &Support) {
    let control = guesthouse_core::vmm::NativeControl::new(support.run().join("vmm.sock"));
    guesthouse_core::vmm::VmmControl::reset(&control).unwrap();
}

#[test]
fn a_copy_that_is_forced_off_while_its_guest_restarts_goes() {
    let support = Support::new();
    support.mark();
    let agent = support.agent();
    start(&agent);
    slow_graphics(&support);
    let first = support.named("host.pid");
    guest_restarts(&support);
    let next = || process::read_file(&support.run().join("host.pid")).is_some_and(|pid| pid != first);
    wait_for("the next graphics process", next);
    assert!(op(&agent, "force_off").ok);
    wait_for("the machine to be off", || state_of_all(&agent).is_none_or(|state| state == "off"));
    wait_for("the copy to go", || !support.machine().exists());
}

/// As `state_of`, of a machine that may be gone.
fn state_of_all(agent: &Agent) -> Option<String> {
    let list: Response = serde_json::from_str(&agent.handle(r#"{"v":1,"id":1,"op":"list"}"#)).unwrap();
    list.machines.unwrap().into_iter().find(|state| state.machine == VM).map(|state| state.state)
}

/// Longer than a start that somebody asked for waits. The user's own Restart comes back too.
#[test]
fn a_restart_during_a_long_snapshot_comes_back() {
    let cases = [("Snapshots/lock", 7, false), ("", 12, false), ("Snapshots/lock", 8, true)];
    let cases = cases.map(|(held, seconds, by_user)| {
        thread::spawn(move || {
            let support = Support::new();
            if !by_user {
                support.mark();
            }
            let agent = support.agent();
            start(&agent);
            let first = support.named("machine.pid");
            fs::create_dir_all(support.machine().join("Snapshots")).unwrap();
            fs::write(support.machine().join("Snapshots/lock"), b"").unwrap();
            let lock = File::open(support.machine().join(held)).unwrap();
            wait_for("the start to let go", || lock.try_lock().is_ok());
            if by_user {
                assert!(op(&agent, "restart").ok);
            } else {
                guest_restarts(&support);
            }
            thread::sleep(Duration::from_secs(seconds));
            assert_eq!(state_of_all(&agent).as_deref(), Some("starting"), "{held} {by_user}");
            drop(lock);
            wait_for("the machine to come back", || state_of_all(&agent).as_deref() == Some("running"));
            assert_ne!(support.named("machine.pid"), first);
            assert!(op(&agent, "force_off").ok);
            if by_user {
                wait_for("the machine to be off", || state_of(&agent) == "off");
            } else {
                wait_for("the copy to go", || !support.machine().exists());
            }
        })
    });
    let ended = cases.map(|case| case.join());
    assert!(ended.iter().all(Result::is_ok));
}

/// An older version turned Throwaway off and left the mark. The guest restarts and does not come back.
#[test]
fn a_failed_restart_does_not_delete_a_machine_that_is_no_throwaway() {
    let cases = ["no graphics", "graphics", "vmm", "again and again"].map(|broken| {
        thread::spawn(move || {
            let support = Support::new();
            support.mark();
            support.write(false);
            let agent = support.agent();
            start(&agent);
            let fails = "#!/bin/sh\nexit 1\n";
            let graphics = "graphics/guesthouse-pvg-host";
            // A link to the stand-in, or a file that runs: not to be written over.
            let replace = |name: &str| {
                fs::remove_file(support.0.join(name)).unwrap();
                support.script(name, fails);
            };
            match broken {
                "no graphics" => fs::remove_file(support.0.join(graphics)).unwrap(),
                "graphics" => replace(graphics),
                "vmm" => replace("vmm/guesthouse-vmm"),
                _ => {
                    for _ in 0..5 {
                        let before = support.named("machine.pid");
                        guest_restarts(&support);
                        wait_for("the machine to come back", || {
                            let now = process::read_file(&support.run().join("machine.pid"));
                            now.is_some_and(|now| now != before) && state_of(&agent) == "running"
                        });
                    }
                }
            }
            guest_restarts(&support);
            wait_for("the restart to fail", || state_of_all(&agent).as_deref() != Some("starting"));
            wait_for("the restart to fail", || state_of_all(&agent).is_none_or(|state| state == "failed"));
            thread::sleep(Duration::from_secs(1));
            assert!(support.machine().join("disk.img").exists(), "{broken}");
        })
    });
    let ended = cases.map(|case| case.join());
    assert!(ended.iter().all(Result::is_ok));
}

/// The graphics process takes a moment, and then there is one or there is none.
#[test]
fn a_force_off_calls_a_start_off() {
    for fails in [false, true] {
        let support = Support::new();
        let agent = support.agent();
        let graphics = support::graphics_process(&support.0);
        // The link's target is the stand-in itself: it gets another name, and is not written over.
        let real = support.0.join("graphics/real");
        fs::rename(&graphics, &real).unwrap();
        let then = if fails { "exit 1".into() } else { format!("exec '{}' \"$@\"", real.display()) };
        support.script("graphics/guesthouse-pvg-host", &format!("#!/bin/sh\nsleep 1\n{then}\n"));
        assert!(op(&agent, "start").ok);
        wait_for("the graphics process to start", || support.run().join("host.pid").exists());
        assert!(op(&agent, "force_off").ok);
        wait_for("the start to be off", || state_of(&agent) == "off");
        assert!(!support.run().join("fake-vmm.args").exists(), "it was started after all");
        assert!(!support.run().join("host.pid").exists());
    }
}

#[test]
fn a_start_does_not_wait_for_a_snapshot_without_end() {
    let support = Support::new();
    let snapshots = support.machine().join("Snapshots");
    fs::create_dir_all(&snapshots).unwrap();
    let lock = File::create(snapshots.join("lock")).unwrap();
    lock.try_lock().unwrap();
    let (done, answer) = std::sync::mpsc::channel();
    let agent = support.agent();
    let asked = agent.clone();
    thread::spawn(move || done.send(op(&asked, "start").error));
    let error = answer.recv_timeout(WAIT).expect("the start waits for ever");
    assert_eq!(error.as_deref(), Some("A snapshot of vm is still being taken or put back."));
    drop(lock);
    start(&agent);
    assert!(op(&agent, "force_off").ok);
    wait_for("the run to end", || state_of(&agent) == "off");
}

#[test]
fn a_start_in_the_background_tells_of_a_vmm_that_ends_at_once() {
    let support = Support::new();
    // It gets as far as its own pid file, which says that it has all its helpers.
    support::vmm_binary(&support.0);
    let body = "#!/bin/sh\necho $$ > vmm.pid\nsleep 0.3\nrm vmm.pid\necho 'vmm: no memory' >&2\nexit 1\n";
    let bad = support.script("vmm/bad-vmm", body);
    let output = start_in_background(&support, &bad);
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(said.contains("Could not start vm: vmm: no memory"), "{said}");
}

/// `guesthouse-vm start --no-wait` with the VMM `vmm` and no agent.
fn start_in_background(support: &Support, vmm: &Path) -> std::process::Output {
    // A copy in a folder of its own: it takes the programs beside it first, and the build folder can
    // have real ones.
    let cli = support.0.join("guesthouse-vm");
    fs::copy(env!("CARGO_BIN_EXE_guesthouse-vm"), &cli).unwrap();
    Command::new(cli)
        .args(["start", VM, "--no-wait"])
        .env("HOME", &support.0)
        .env("GUESTHOUSE_SUPPORT_DIR", &support.0)
        .env("GUESTHOUSE_REQUIRE_SUPPORT_DIR", &support.0)
        .env("GUESTHOUSE_VMM_BIN", vmm)
        .env("GUESTHOUSE_PVG_HOST", support::graphics_process(&support.0))
        .env("GUESTHOUSE_VDEC", support.script("guesthouse-vdec", SLOW_DECODER))
        .output()
        .unwrap()
}

#[test]
fn a_start_in_the_background_lasts_until_the_vmm_has_its_helpers() {
    let support = Support::new();
    // The VMM writes its own pid file once it is connected, which takes this one a while.
    let vmm = support::vmm_binary(&support.0);
    let body = format!("#!/bin/sh\nsleep 1\nexec '{}' \"$@\"\n", vmm.display());
    let slow = support.script("vmm/slow-vmm", &body);
    // A copy in a folder of its own: it takes the programs beside it first, and the build folder can
    // have real ones.
    let cli = support.0.join("guesthouse-vm");
    fs::copy(env!("CARGO_BIN_EXE_guesthouse-vm"), &cli).unwrap();
    let output = Command::new(cli)
        .args(["start", VM, "--no-wait"])
        .env("HOME", &support.0)
        .env("GUESTHOUSE_SUPPORT_DIR", &support.0)
        .env("GUESTHOUSE_REQUIRE_SUPPORT_DIR", &support.0)
        .env("GUESTHOUSE_VMM_BIN", slow)
        .env("GUESTHOUSE_PVG_HOST", support::graphics_process(&support.0))
        .env("GUESTHOUSE_VDEC", support.script("guesthouse-vdec", SLOW_DECODER))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let own =
        fs::read_to_string(support.run().join("vmm.pid")).expect("it left before the VMM was connected");
    assert_eq!(own.trim(), support.named("machine.pid").pid.to_string());
}
