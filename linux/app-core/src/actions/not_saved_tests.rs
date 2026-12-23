//! A native VM that ended without saving everything, at a stop somebody asked for.

use super::*;
use crate::clock::Clock;
use crate::processes::stand_in::fake_process;
use crate::testing::{Scratch, scratch_context};
use crate::vm_args::OUTPUT_FILE;
use crate::vm_host::LocalHost;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const PID: u32 = 60;

/// The VM is gone after the first wait for it.
struct GoneAfterAWait {
    process: PathBuf,
    now: AtomicU64,
}

impl Clock for GoneAfterAWait {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now.load(Ordering::Relaxed))
    }

    fn sleep(&self, time: Duration) {
        self.now.fetch_add(time.as_millis() as u64, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&self.process);
    }
}

/// What `action` leaves of a VM that ends with this output, and why it failed.
fn after(action: &str, output: &str) -> (Option<String>, String) {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock =
        Arc::new(GoneAfterAWait { process: context.processes.join(PID.to_string()), now: AtomicU64::new(0) });
    let run = context.run_folder(None);
    context.make_run_folder(None).unwrap();
    std::fs::write(run.join(OUTPUT_FILE), output).unwrap();
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", run.display());
    fake_process(&context, PID, &[&qemu, "-qmp", &socket], &[], "");
    let host = LocalHost::new(&context);
    let disk = scratch.path("gone.raw").display().to_string();
    let machine = Machine { kind: Kind::Plain, ..Machine::new("vm", "VM", &disk, "/v") };
    let mut task = Task::new(&context, &host, action, machine);
    assert!(task.pid().is_some());
    let done = run_action(&mut task, &[]);
    assert!(task.pid().is_none(), "it is off");
    (done.err().map(|failure| failure.0), task.error)
}

#[test]
fn a_vm_that_did_not_save_everything_is_not_started_again_and_says_so() {
    let saved = "guesthouse-vmm: VM stopped (guest power off)\n";
    let not_saved = format!("{saved}{}\n", crate::stopped::tests::GAVE_UP);
    for action in ["stop", "restart"] {
        let (failed, _) = after(action, &not_saved);
        assert_eq!(failed.as_deref(), Some(crate::stopped::NOT_SAVED), "{action}");
    }
    let turned_off = (None, crate::stopped::NOT_SAVED.to_owned());
    assert_eq!(after("force", &not_saved), turned_off, "it is off as asked, and says so");
    assert_eq!(after("stop", saved), (None, String::new()));
    // The start is tried after a clean end, and says what it lacks here.
    let (failed, _) = after("restart", saved);
    assert!(failed.is_some_and(|why| why != crate::stopped::NOT_SAVED));
}

#[test]
fn an_install_that_did_not_save_everything_is_no_install() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let host = crate::vm_host::stand_in::RecordingHost::default();
    let task = Task::new(&context, &host, "install", Machine::new("vm", "VM", "/d", ""));
    ubuntu::wait_for_poweroff(&task).unwrap();
    std::fs::write(task.run_file(OUTPUT_FILE), format!("{}\n", crate::stopped::tests::GAVE_UP)).unwrap();
    assert_eq!(ubuntu::wait_for_poweroff(&task).unwrap_err().0, crate::stopped::NOT_SAVED);
}

/// However it came to its end, and whatever the task would start it again for.
#[test]
fn only_another_task_starts_a_vm_again_that_did_not_save_everything() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let backend = crate::vmm_backend::VmmBackend::Native;
    let machine = Machine { vmm_backend: backend, ..Machine::new("vm", "VM", "/d.raw", "/v") };
    let plan = plan_for(&context, &machine, Boot::Plain { iso: String::new() });
    // It gets as far as looking for the backend's program, which is not there.
    let start = |host: &LocalHost| host.start_with_resolution(&plan, &machine, None, None).unwrap_err().0;
    let host = LocalHost::new(&context);
    assert!(start(&host).contains("was not found"));
    let output = context.run_folder(None).join(OUTPUT_FILE);
    std::fs::write(output, format!("{}\n", crate::stopped::tests::GAVE_UP)).unwrap();
    assert_eq!(start(&host), crate::stopped::NOT_SAVED);
    assert!(start(&LocalHost::new(&context)).contains("was not found"));
}
