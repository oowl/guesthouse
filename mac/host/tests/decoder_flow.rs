// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The video decoder of a Windows machine with stand-ins: `fake_vmm`, `fake_pvg_host` and a
//! decoder that says where it was asked to connect and waits. Covers a decoder that ends while
//! its machine runs and is followed by another, the limit of three in a minute, a decoder that
//! outlives its QEMU, and a new agent that finds the decoder again and follows it the same way.
#![cfg(target_os = "macos")]

mod support;

use guesthouse_core::agent::{Agent, Config};
use guesthouse_core::process;
use guesthouse_core::protocol::{MachineState, Response};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);

struct Support(PathBuf);

impl Drop for Support {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Support {
    fn new() -> Support {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "ghd-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("Machines")).unwrap();
        Support(path)
    }

    /// A Windows or Linux machine, both of which get the vdec helper.
    fn machine(&self, id: &str) {
        self.machine_of_kind(id, "windows");
    }

    fn machine_of_kind(&self, id: &str, kind: &str) {
        let folder = self.0.join("Machines").join(id);
        fs::create_dir_all(&folder).unwrap();
        for file in ["code.fd", "vars.fd", "disk.img"] {
            fs::write(folder.join(file), b"").unwrap();
        }
        let json = format!(
            r#"{{"name": "{id}", "kind": "{kind}", "cores": 2, "memory_mb": 512,
                "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"}}"#
        );
        fs::write(folder.join("machine.json"), json).unwrap();
    }

    fn agent(&self) -> Agent {
        Agent::new(Config {
            machines: self.0.join("Machines"),
            qemu: None,
            native_vmm: Some(support::vmm_binary(&self.0)),
            rmhost: None,
            pvg_host: Some(support::graphics_process(&self.0)),
            share: None,
            vdec: Some(self.fake_decoder()),
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(5),
            second_press_after: Duration::from_millis(300),
            start_timeout: Duration::from_secs(10),
        })
    }

    /// A stand-in for `guesthouse-vdec`: notes each start and its arguments beside the socket
    /// it was given, says a line as the real one does, then waits until it is ended.
    fn fake_decoder(&self) -> PathBuf {
        let path = self.0.join("guesthouse-vdec");
        let body = "#!/bin/sh\n\
            echo \"$*\" >> \"$(dirname \"$2\")/fake-vdec.starts\"\n\
            echo \"guesthouse-vdec: connecting to $2\"\n\
            exec sleep 600\n";
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn run(&self, id: &str) -> PathBuf {
        self.0.join("Run").join(id)
    }
}

fn request(agent: &Agent, text: &str) -> Response {
    serde_json::from_str(&agent.handle(text)).unwrap()
}

fn op(agent: &Agent, op: &str, id: &str) -> Response {
    request(agent, &format!(r#"{{"v":1,"id":1,"op":"{op}","machine":"{id}"}}"#))
}

fn state_of(agent: &Agent, id: &str) -> MachineState {
    let list = request(agent, r#"{"v":1,"id":1,"op":"list"}"#).machines.unwrap();
    list.into_iter().find(|s| s.machine == id).unwrap()
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_state(agent: &Agent, id: &str, state: &str) {
    wait_for(&format!("{id} to be {state}"), || state_of(agent, id).state == state);
}

/// The decoder's log once it holds `words`: the agent writes its line a moment after the pid file.
fn log_with(run: &Path, words: &str) -> String {
    wait_for(&format!("vdec.out to say {words:?}"), || {
        fs::read_to_string(run.join("vdec.out")).is_ok_and(|log| log.contains(words))
    });
    fs::read_to_string(run.join("vdec.out")).unwrap()
}

fn gone(pid: &process::Pid) -> bool {
    !process::is_running(pid)
}

/// The decoder the run folder's pid file names, once it names a running one other than `not`.
fn decoder(run: &Path, not: Option<&process::Pid>) -> process::Pid {
    let mut found = None;
    wait_for("a running decoder in vdec.pid", || {
        found = process::read_file(&run.join("vdec.pid"))
            .filter(|pid| process::is_running(pid) && Some(pid) != not);
        found.is_some()
    });
    found.unwrap()
}

fn starts(run: &Path) -> Vec<String> {
    fs::read_to_string(run.join("fake-vdec.starts")).unwrap_or_default().lines().map(str::to_owned).collect()
}

/// The decoders started so far, once there are `count`: a decoder notes its start a moment
/// after its pid file is written.
fn started(run: &Path, count: usize) -> Vec<String> {
    wait_for(&format!("{count} decoder starts"), || starts(run).len() >= count);
    starts(run)
}

#[test]
fn a_decoder_that_ends_is_followed_by_another_and_the_machine_runs_on() {
    let support = Support::new();
    support.machine("dec");
    let agent = support.agent();
    assert!(op(&agent, "start", "dec").ok);
    wait_state(&agent, "dec", "running");
    let run = support.run("dec");
    let first = decoder(&run, None);
    let socket = run.join("vdec.sock");
    let vmm = process::read_file(&run.join("machine.pid")).unwrap().pid;
    let expected =
        format!("--socket {} --vdec-service guesthouse.dec.vdec --vmm-pid={vmm}", socket.display());
    assert_eq!(started(&run, 1), std::slice::from_ref(&expected));

    let (sender, heard) = mpsc::channel();
    let _subscription = agent.subscribe(sender);
    assert!(process::terminate(&first));
    let second = decoder(&run, Some(&first));
    assert_eq!(started(&run, 2), vec![expected; 2]);
    let log = log_with(&run, &format!("another takes its place, pid {}", second.pid));
    assert!(log.contains("guesthouse-vdec: connecting to"), "{log}");
    assert!(
        log.contains("guesthouse-vdec ended while the machine runs (guesthouse-vdec: connecting to"),
        "{log}"
    );
    // Nothing about the machine changed: no news, still running.
    thread::sleep(Duration::from_millis(300));
    assert!(heard.try_iter().all(|line| !line.contains("\"dec\"")), "the machine's state was told anew");
    assert_eq!(state_of(&agent, "dec").state, "running");

    assert!(op(&agent, "shutdown", "dec").ok);
    wait_state(&agent, "dec", "off");
    wait_for("the second decoder to be ended", || gone(&second));
}

#[test]
fn the_fourth_decoder_that_ends_in_a_minute_is_not_followed_and_the_machine_runs_on() {
    let support = Support::new();
    support.machine("dec4");
    let agent = support.agent();
    assert!(op(&agent, "start", "dec4").ok);
    wait_state(&agent, "dec4", "running");
    let run = support.run("dec4");
    let mut last = decoder(&run, None);
    for count in 1..=3 {
        // The agent can publish the pid before the stand-in records its start.
        started(&run, count);
        assert!(process::terminate(&last));
        last = decoder(&run, Some(&last));
    }
    assert_eq!(started(&run, 4).len(), 4);
    assert!(process::terminate(&last));
    wait_for("vdec.pid to go with the fourth", || !run.join("vdec.pid").exists());
    let log = log_with(&run, "not started again");
    assert!(log.contains("guesthouse-vdec ended 4 times in 60 s (guesthouse-vdec: connecting to"), "{log}");
    assert!(log.contains("not started again; the machine runs on without it"), "{log}");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(starts(&run).len(), 4, "a fifth decoder was started");
    assert!(!run.join("vdec.pid").exists());
    assert_eq!(state_of(&agent, "dec4").state, "running");

    assert!(op(&agent, "force_off", "dec4").ok);
    wait_state(&agent, "dec4", "off");
}

#[test]
fn a_decoder_that_outlives_its_qemu_is_ended_and_not_followed() {
    let support = Support::new();
    support.machine("decq");
    let agent = support.agent();
    assert!(op(&agent, "start", "decq").ok);
    wait_state(&agent, "decq", "running");
    let run = support.run("decq");
    let decoder = decoder(&run, None);
    assert_eq!(started(&run, 1).len(), 1);
    let qemu = process::read_file(&run.join("machine.pid")).unwrap();
    // QEMU goes from outside, as a crash would; the decoder would wait for it for ever.
    assert!(process::terminate(&qemu));
    wait_for("the decoder to be ended", || gone(&decoder));
    // watch_child publishes the final state after stop_helper removes both
    // files. The process can already be gone while end_named is returning.
    wait_state(&agent, "decq", "failed");
    assert!(!run.join("vdec.pid").exists() && !run.join("vdec.sock").exists());
    thread::sleep(Duration::from_millis(300));
    assert_eq!(starts(&run).len(), 1, "a decoder was started for a machine that is gone");
    assert_ne!(state_of(&agent, "decq").state, "running");
}

/// What a machine found running consists of: a QEMU, here a `sleep`, and its decoder, each
/// with its pid file, as the last agent left them.
fn left_running(support: &Support, id: &str) -> (Child, Child) {
    let run = support.run(id);
    fs::create_dir_all(&run).unwrap();
    let qemu = Command::new("sleep").arg("600").spawn().unwrap();
    let pid = process::identify(qemu.id() as i32).unwrap();
    process::write_file(&run.join("machine.pid"), &pid).unwrap();
    fs::write(run.join("vmm.pid"), format!("{}\n", qemu.id())).unwrap();
    let decoder = Command::new(support.fake_decoder())
        .arg("--socket")
        .arg(run.join("vdec.sock"))
        .current_dir(&run)
        .spawn()
        .unwrap();
    let pid = process::identify(decoder.id() as i32).unwrap();
    process::write_file(&run.join("vdec.pid"), &pid).unwrap();
    // Up, as a decoder the last agent watched for a while would be.
    started(&run, 1);
    (qemu, decoder)
}

#[test]
fn a_new_agent_finds_the_decoder_again_and_follows_it_as_its_own() {
    let support = Support::new();
    support.machine("decfound");
    let run = support.run("decfound");
    let (mut qemu, mut first) = left_running(&support, "decfound");
    let found = decoder(&run, None);

    let agent = support.agent();
    // The stand-in is sleep and has no QMP monitor. Its live pid still owns the decoder.
    assert_eq!(state_of(&agent, "decfound").display_state(), "unresponsive");
    // The decoder the agent did not start ends: another takes its place.
    first.kill().unwrap();
    first.wait().unwrap();
    let second = decoder(&run, Some(&found));
    assert_eq!(started(&run, 2).len(), 2);
    log_with(&run, &format!("another takes its place, pid {}", second.pid));
    assert_eq!(state_of(&agent, "decfound").display_state(), "unresponsive");

    // Simulate guesthouse-vmm removing its own pid file on a clean exit.
    fs::remove_file(run.join("vmm.pid")).unwrap();
    qemu.kill().unwrap();
    qemu.wait().unwrap();
    wait_for("the second decoder to be ended", || gone(&second));
    wait_state(&agent, "decfound", "off");
}

#[test]
fn linux_guests_also_spawn_the_vdec_helper_with_vm_scoped_mach_service() {
    let support = Support::new();
    support.machine_of_kind("fed", "linux");
    let agent = support.agent();
    assert!(op(&agent, "start", "fed").ok);
    wait_state(&agent, "fed", "running");
    let run = support.run("fed");
    let dec = decoder(&run, None);
    let socket = run.join("vdec.sock");
    let vmm = process::read_file(&run.join("machine.pid")).unwrap().pid;
    assert_eq!(
        started(&run, 1),
        [format!("--socket {} --vdec-service guesthouse.fed.vdec --vmm-pid={vmm}", socket.display())]
    );
    assert!(op(&agent, "shutdown", "fed").ok);
    wait_state(&agent, "fed", "off");
    wait_for("the linux decoder to be ended", || gone(&dec));
}
