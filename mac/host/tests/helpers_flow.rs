// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What serves a machine ends with it, also where no agent is left to see to that: a machine started
//! by `guesthouse-vm` alone runs on when that has gone. `fake_vmm` stands in for `guesthouse-vmm`.
#![cfg(target_os = "macos")]

mod support;

use guesthouse_core::agent::{Agent, Config};
use guesthouse_core::process::{self, Pid};
use guesthouse_core::{security, store};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);

/// A folder with one Windows machine, `vm`, in it.
fn support() -> tempfile::TempDir {
    let dir = tempfile::Builder::new().prefix("ghl-").tempdir_in("/tmp").unwrap();
    let machine = dir.path().join("Machines/vm");
    fs::create_dir_all(&machine).unwrap();
    for file in ["code.fd", "vars.fd", "disk.img"] {
        fs::write(machine.join(file), b"").unwrap();
    }
    let json = r#"{"name": "vm", "kind": "windows", "cores": 2, "memory_mb": 512,
        "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"}"#;
    fs::write(machine.join("machine.json"), json).unwrap();
    fs::create_dir_all(run(&dir)).unwrap();
    dir
}

fn run(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("Run/vm")
}

fn agent(dir: &tempfile::TempDir) -> Agent {
    Agent::new(Config {
        machines: dir.path().join("Machines"),
        qemu: None,
        native_vmm: Some(support::vmm_binary(dir.path())),
        rmhost: None,
        pvg_host: Some(support::graphics_process(dir.path())),
        share: None,
        vdec: Some("/usr/bin/true".into()),
        install: Default::default(),
        signed: false,
        shutdown_timeout: Duration::from_secs(5),
        second_press_after: Duration::from_secs(2),
        start_timeout: Duration::from_secs(10),
    })
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A process of the test's own that `file` names. It is ended, and collected, with this.
struct Sleeper(Child);

impl Sleeper {
    fn named_in(file: &Path) -> Sleeper {
        let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        process::write_file(file, &process::identify(child.id() as i32).unwrap()).unwrap();
        Sleeper(child)
    }

    fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        self.end();
    }
}

#[test]
fn the_share_server_outlives_its_starter_and_ends_with_the_vmm() {
    let dir = support();
    let run = run(&dir);
    // The shell starts it, says its pid and has gone by the time `output` is back.
    let start = || -> Pid {
        let script = r#""$0" --socket share.sock --vmm-pid-file machine.pid >&2 & echo $!; sleep 1"#;
        let output = Command::new("/bin/sh")
            .args(["-c", script, env!("CARGO_BIN_EXE_guesthouse-share")])
            .envs([("SHARE", "/tmp"), ("SHARE_KEY", "key"), ("SHARE_ACCESS", "read-only")])
            .current_dir(&run)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        let pid = String::from_utf8(output.stdout).unwrap().trim().parse().unwrap();
        process::identify(pid).unwrap_or(Pid { pid, started: String::new() })
    };
    let mut vmm = Sleeper::named_in(&run.join("machine.pid"));
    let server = start();
    thread::sleep(Duration::from_millis(500));
    assert!(process::is_running(&server), "it ended while its machine ran");
    assert!(run.join("share.sock").exists());
    vmm.end();
    wait_for("the server to end with the VMM", || !process::is_running(&server));

    // Its starter went before there was a VMM.
    fs::remove_file(run.join("share.sock")).unwrap();
    fs::remove_file(run.join("machine.pid")).unwrap();
    let server = start();
    wait_for("the server to end with its starter", || !process::is_running(&server));
}

#[test]
fn a_machine_started_without_an_agent_leaves_no_share_server_behind() {
    let dir = support();
    let shared = tempfile::tempdir_in("/tmp").unwrap();
    store::set_shared_folder(&dir.path().join("Machines"), "vm", shared.path().to_str(), true).unwrap();
    // A copy in a folder of its own, as it takes the programs beside it first.
    let cli = dir.path().join("guesthouse-vm");
    fs::copy(env!("CARGO_BIN_EXE_guesthouse-vm"), &cli).unwrap();
    let output = Command::new(cli)
        .args(["start", "vm", "--no-wait"])
        .env("HOME", dir.path())
        .env("GUESTHOUSE_SUPPORT_DIR", dir.path())
        .env("GUESTHOUSE_REQUIRE_SUPPORT_DIR", dir.path())
        .env("GUESTHOUSE_VMM_BIN", support::vmm_binary(dir.path()))
        .env("GUESTHOUSE_PVG_HOST", support::graphics_process(dir.path()))
        .env("GUESTHOUSE_VDEC", "/usr/bin/true")
        .env("GUESTHOUSE_SHARE", env!("CARGO_BIN_EXE_guesthouse-share"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let server = process::read_file(&run(&dir).join("share.pid")).expect("a share server");
    let vmm = process::read_file(&run(&dir).join("machine.pid")).expect("a VMM");
    // The stand-in ends once the command that started it has gone, and nobody looks after the rest.
    wait_for("the VMM to end", || !process::is_running(&vmm));
    let deadline = Instant::now() + Duration::from_secs(5);
    while process::is_running(&server) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let left = process::terminate(&server);
    assert!(!left, "the share server outlived its machine");
}

/// The command lies in `Contents/Helpers` itself, beside the programs it starts.
#[test]
fn a_start_from_the_bundle_or_a_link_to_it_runs_the_bundle_s_programs() {
    for linked in [false, true] {
        let dir = support();
        security::set_security(&dir.path().join("Machines"), "vm", true, false).unwrap();
        let helpers = dir.path().canonicalize().unwrap().join("Guesthouse.app/Contents/Helpers");
        fs::create_dir_all(&helpers).unwrap();
        for (program, name) in [
            (env!("CARGO_BIN_EXE_guesthouse-vm"), "guesthouse-vm"),
            (env!("CARGO_BIN_EXE_fake_vmm"), "guesthouse-vmm"),
            (env!("CARGO_BIN_EXE_fake_vmm"), "guesthouse-kosm-helper"),
            (env!("CARGO_BIN_EXE_fake_pvg_host"), "guesthouse-pvg-host"),
        ] {
            fs::copy(program, helpers.join(name)).unwrap();
        }
        // The stand-in for the jail only notes which swtpm it is to run.
        for name in ["swtpm", "guesthouse-vdec", guesthouse_core::launch::KOSM_DYLIB] {
            fs::write(helpers.join(name), "#!/bin/sh\n").unwrap();
            fs::set_permissions(helpers.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cli = helpers.join("guesthouse-vm");
        if linked {
            let link = dir.path().join("bin/guesthouse-vm");
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&cli, &link).unwrap();
            // What lies beside the link is not the bundle's.
            fs::write(link.with_file_name("guesthouse-pvg-host"), "").unwrap();
            cli = link;
        }
        let output = Command::new(cli)
            .args(["start", "vm", "--no-wait"])
            .env("HOME", dir.path())
            .env("GUESTHOUSE_SUPPORT_DIR", dir.path())
            .env("GUESTHOUSE_REQUIRE_SUPPORT_DIR", dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "linked {linked}: {}", String::from_utf8_lossy(&output.stderr));
        let jail = fs::read_to_string(run(&dir).join("fake-swtpm-jail.args")).unwrap();
        let jail: Vec<&str> = jail.lines().collect();
        let swtpm = helpers.join("swtpm");
        assert!(jail.windows(2).any(|pair| pair == ["--bin", swtpm.to_str().unwrap()]), "{jail:?}");
        for file in ["machine.pid", "host.pid", "swtpm.pid"] {
            if let Some(pid) = process::read_file(&run(&dir).join(file)) {
                process::terminate(&pid);
            }
        }
    }
}

#[test]
fn the_next_agent_ends_a_swtpm_whose_machine_has_gone() {
    let dir = support();
    let file = run(&dir).join("swtpm.pid");
    let mut swtpm = Sleeper::named_in(&file);
    drop(agent(&dir));
    wait_for("swtpm to end", || swtpm.0.try_wait().unwrap().is_some());
    assert!(!file.exists());
}

/// The agent was there all along, and could not clear up after the last run.
#[test]
fn a_start_ends_the_decoder_and_swtpm_the_last_run_left() {
    let dir = support();
    let agent = agent(&dir);
    let mut left = ["vdec.pid", "swtpm.pid"].map(|file| Sleeper::named_in(&run(&dir).join(file)));
    let reply = agent.handle(r#"{"v":1,"id":1,"op":"start","machine":"vm"}"#);
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    for program in &mut left {
        wait_for("what was left to end", || program.0.try_wait().unwrap().is_some());
    }
    assert!(agent.handle(r#"{"v":1,"id":2,"op":"force_off","machine":"vm"}"#).contains(r#""ok":true"#));
    wait_for("the machine to end", || agent.handle(r#"{"v":1,"id":3,"op":"list"}"#).contains(r#""off""#));
}
