use super::*;
use crate::actions::boot;
use crate::actions::desktop::DESKTOP_SCRIPT;
use crate::actions::tests::{machine, plain_task_context, with_vm_running};
use crate::agent::GuestAgent;
use crate::failure::Failure;
use crate::machine::load;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::sync::{Arc, Mutex};

const LOOK: &str = "the virtio disk's script";

/// A Windows guest with its desktop up and its GPU working, which answers this module's script as told
/// and every other script with nothing.
struct Guest {
    looked: &'static str,
    staged: &'static str,
    readied: &'static str,
    asked: Mutex<Vec<String>>,
}

impl GuestAgent for Guest {
    fn ask(&self, _end: &crate::guest_end::GuestEnd, _token: &str, script: &str, _seconds: u64) -> String {
        self.asked.lock().unwrap().push(script.to_owned());
        let answer = if script.starts_with("$readyBoot") && script.ends_with(LOOK) {
            self.readied
        } else if script.starts_with("$driverFiles") && script.ends_with(LOOK) {
            self.staged
        } else if script == LOOK {
            self.looked
        } else if script == DESKTOP_SCRIPT {
            "3\n"
        } else if script.contains("Win32_VideoController") {
            "gpu working 1\n"
        } else {
            ""
        };
        answer.to_owned()
    }
}

impl Guest {
    fn times_asked(&self, start: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|script| script.ends_with(LOOK) && script.starts_with(start)).count()
    }
}

struct Rig {
    _scratch: Scratch,
    context: Context,
    guest: Arc<Guest>,
    host: RecordingHost,
}

/// A PC with one Windows machine on NVMe, virtio-win's drivers in its program folder, and a guest that
/// answers the script so.
fn rig(looked: &'static str, staged: &'static str, readied: &'static str) -> Rig {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write(&format!("program/guest/{SCRIPT}"), LOOK);
    for name in DRIVER_FILES {
        scratch.write(&format!("program/windows-virtio-drivers/{name}"), format!("{name} itself"));
    }
    let guest = Arc::new(Guest { looked, staged, readied, asked: Mutex::default() });
    context.agent = guest.clone();
    fs::create_dir_all(context.run_folder(None)).unwrap();
    with_vm_running(&context);
    Rig { _scratch: scratch, context, guest, host: RecordingHost::default() }
}

impl Rig {
    fn task(&self) -> Task<'_> {
        let vm = Machine { nvme: true, ..machine(&self.context) };
        vm.save_disk_place(&self.context).unwrap();
        crate::agent::make_token(&self.context, &vm).unwrap();
        Task::new(&self.context, &self.host, "start", vm)
    }

    /// For each VM started: whether its disk was on virtio, and whether it had the scratch disk.
    fn disks_started(&self) -> Vec<(bool, bool)> {
        let plans = self.host.plans.lock().unwrap();
        plans.iter().map(|plan| (plan.virtio_disk, plan.scratch_disk.is_some())).collect()
    }

    fn saved(&self, task: &Task) -> Machine {
        load(&self.context, &task.machine.id).unwrap()
    }
}

const NEEDS: &str = "needs the disk driver\r\n";
const STAGED_NOW: &str = "staged\r\n";
const READY_NOW: &str = "ready\r\n";

#[test]
fn a_windows_made_for_the_native_backend_stays_on_nvme_until_its_user_asks() {
    let rig = rig(NEEDS, STAGED_NOW, READY_NOW);
    let mut task = rig.task();
    crate::made_for_native::keep(&rig.context, &task.machine).unwrap();
    assert_eq!(pending(&rig.context, &task.machine), None);
    boot(&mut task).unwrap();
    assert_eq!(rig.disks_started(), [(false, false)], "one start, on NVMe");
    assert_eq!(rig.guest.times_asked(""), 0, "Windows is not readied for QEMU's virtio disk");
    assert_eq!(crate::made_for_native::take(&rig.context, &task.machine), Ok(true));
    assert_eq!(pending(&rig.context, &task.machine), None, "one that didn't get to go can still be switched");
    allow_virtio(&rig.context, &task.machine).unwrap();
    assert_eq!(pending(&rig.context, &task.machine), Some("move"), "and it moves as any other when asked");
}

#[test]
fn a_windows_machine_on_nvme_moves_to_virtio_through_a_scratch_disk_in_one_start() {
    let rig = rig(NEEDS, STAGED_NOW, READY_NOW);
    let mut task = rig.task();
    boot(&mut task).unwrap();
    assert_eq!(
        rig.disks_started(),
        [(false, false), (false, true), (true, false)],
        "on NVMe, then with the scratch disk, then on virtio"
    );
    let saved = rig.saved(&task);
    assert!(saved.virtio_disk && saved.nvme && !on_trial(&rig.context, &saved), "it stays on virtio");
    assert!(!scratch_file(&rig.context, &saved).exists(), "the scratch disk is gone");
    assert!(!task.error.contains(BACK_ON_NVME));
    boot(&mut task).unwrap();
    assert_eq!(
        rig.disks_started().last(),
        Some(&(true, false)),
        "the next start is on virtio from the first"
    );
    assert_eq!(rig.guest.times_asked("$driverFiles"), 1);
    assert_eq!(rig.guest.times_asked("$readyBoot"), 1);
}

#[test]
fn a_windows_with_the_driver_on_a_device_already_moves_with_no_scratch_disk() {
    let rig = rig(READY_NOW, "", READY_NOW);
    let mut task = rig.task();
    boot(&mut task).unwrap();
    assert_eq!(rig.disks_started(), [(false, false), (true, false)]);
    assert_eq!(rig.guest.times_asked("$driverFiles"), 0);
}

#[test]
fn a_start_on_virtio_that_fails_goes_back_to_nvme_for_good_and_goes_on() {
    let rig = rig(NEEDS, STAGED_NOW, READY_NOW);
    *rig.host.virtio_disk_failure.lock().unwrap() =
        Some(Failure::new("The VM did not start: the agent never answered."));
    let mut task = rig.task();
    boot(&mut task).unwrap();
    assert_eq!(rig.disks_started(), [(false, false), (false, true), (true, false), (false, false)]);
    assert!(task.error.starts_with(BACK_ON_NVME), "{}", task.error);
    let saved = rig.saved(&task);
    assert!(!saved.virtio_disk && saved.nvme && !on_trial(&rig.context, &saved));
    let why = fs::read_to_string(refused_file(&rig.context, &saved)).unwrap();
    assert!(why.contains("the agent never answered"), "{why}");
    boot(&mut task).unwrap();
    assert_eq!(rig.disks_started().len(), 5, "a machine that went back isn't moved again");
}

#[test]
fn a_windows_that_did_not_put_the_driver_on_the_scratch_disk_stays_on_nvme() {
    let rig =
        rig(NEEDS, STAGED_NOW, "FAILED virtio disk: Windows did not put viostor on the scratch disk\r\n");
    let mut task = rig.task();
    boot(&mut task).unwrap();
    assert_eq!(rig.disks_started(), [(false, false), (false, true)], "no VM was started on virtio");
    let saved = rig.saved(&task);
    assert!(!saved.virtio_disk && !scratch_file(&rig.context, &saved).exists());
    assert!(!refused_file(&rig.context, &saved).exists(), "and the next start tries again");
}

#[test]
fn the_scratch_disk_is_read_only_on_virtio_and_the_moved_disk_boots_from_virtio() {
    let rig = rig(NEEDS, STAGED_NOW, READY_NOW);
    let windows = Machine { nvme: true, ..machine(&rig.context) };
    fs::write(scratch_file(&rig.context, &windows), "").unwrap();
    let arguments =
        crate::actions::plan_for(&rig.context, &windows, crate::vm_args::Boot::Gpu).qemu_arguments();
    assert!(arguments.iter().any(|word| word.contains("node-name=scratch,read-only=on")), "{arguments:?}");
    assert!(arguments.iter().any(|word| word == "virtio-blk-pci,drive=scratch"), "{arguments:?}");
    assert!(arguments.iter().any(|word| word.starts_with("nvme,")), "its own disk is still on NVMe");
    let moved = Machine { virtio_disk: true, ..windows };
    fs::remove_file(scratch_file(&rig.context, &moved)).unwrap();
    let arguments =
        crate::actions::plan_for(&rig.context, &moved, crate::vm_args::Boot::Gpu).qemu_arguments();
    assert!(arguments.iter().any(|word| word == "virtio-blk-pci,drive=hd0,bootindex=1"), "{arguments:?}");
    assert!(!arguments.iter().any(|word| word.contains("scratch")));
}

/// Going back to a snapshot whose note says nothing of virtio leaves the disk there on an unsure trial.
/// A Windows from before the move fails it: the disk goes back to NVMe, nothing keeps it there, and the
/// same start begins the move again.
#[test]
fn an_unsure_trial_that_fails_goes_back_to_nvme_and_moves_again() {
    let rig =
        rig(NEEDS, STAGED_NOW, "FAILED virtio disk: Windows did not put viostor on the scratch disk\r\n");
    *rig.host.virtio_disk_failure.lock().unwrap() =
        Some(Failure::new("The VM did not start: the agent never answered."));
    let mut task = rig.task();
    task.machine.virtio_disk = true;
    task.machine.save_disk_place(&rig.context).unwrap();
    try_after_going_back(&rig.context, &task.machine).unwrap();
    boot(&mut task).unwrap();
    assert_eq!(
        rig.disks_started(),
        [(true, false), (false, false), (false, true)],
        "on virtio, then on NVMe, then with the scratch disk for the move"
    );
    let saved = rig.saved(&task);
    assert!(!saved.virtio_disk && !on_trial(&rig.context, &saved));
    assert!(!refused_file(&rig.context, &saved).exists(), "the next start moves it again");
}
