use super::*;
use crate::actions::boot;
use crate::actions::desktop::DESKTOP_SCRIPT;
use crate::actions::tests::{machine, plain_task_context, with_vm_running};
use crate::agent::GuestAgent;
use crate::machine::load;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::sync::{Arc, Mutex};

const LOOK: &str = "the virtio card's script";

/// A Windows guest with its desktop up and its GPU working, which answers this module's script as told
/// and every other script with nothing.
struct Guest {
    looked: &'static str,
    staged: &'static str,
    checked: &'static str,
    asked: Mutex<Vec<String>>,
}

impl GuestAgent for Guest {
    fn ask(&self, _end: &crate::guest_end::GuestEnd, _token: &str, script: &str, _seconds: u64) -> String {
        self.asked.lock().unwrap().push(script.to_owned());
        let answer = if script.starts_with("$checkCard") && script.ends_with(LOOK) {
            self.checked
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

/// A PC with one Windows machine on the e1000e, virtio-win's drivers in its program folder, and a guest
/// that answers the script so.
fn rig(looked: &'static str, staged: &'static str, checked: &'static str) -> Rig {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write(&format!("program/guest/{SCRIPT}"), LOOK);
    for name in DRIVER_FILES {
        scratch.write(&format!("program/windows-virtio-drivers/{name}"), format!("{name} itself"));
    }
    let guest = Arc::new(Guest { looked, staged, checked, asked: Mutex::default() });
    context.agent = guest.clone();
    fs::create_dir_all(context.run_folder(None)).unwrap();
    with_vm_running(&context);
    Rig { _scratch: scratch, context, guest, host: RecordingHost::default() }
}

impl Rig {
    fn task(&self) -> Task<'_> {
        let vm = machine(&self.context);
        crate::agent::make_token(&self.context, &vm).unwrap();
        Task::new(&self.context, &self.host, "start", vm)
    }

    fn cards_started(&self) -> Vec<bool> {
        self.host.plans.lock().unwrap().iter().map(|plan| plan.network.virtio_card).collect()
    }

    fn saved(&self, task: &Task) -> Machine {
        load(&self.context, &task.machine.id).unwrap()
    }
}

const NEEDS: &str = "needs the network driver\r\n";
const UP_THERE: &str = "virtio up 10.0.3.15\r\n";

#[test]
fn a_windows_machine_gets_the_driver_and_a_virtio_card_in_the_same_start() {
    let rig = rig(NEEDS, "staged\r\n", UP_THERE);
    let mut task = rig.task();
    boot(&mut task).unwrap();
    assert_eq!(rig.cards_started(), [false, true], "started on the e1000e, then again on virtio");
    let saved = rig.saved(&task);
    assert!(saved.virtio_net && !on_trial(&rig.context, &saved), "it stays on virtio");
    assert!(!task.error.contains(BACK_ON_E1000E));
    let sent =
        rig.guest.asked.lock().unwrap().iter().find(|script| script.starts_with("$driverFiles")).cloned();
    for name in DRIVER_FILES {
        assert!(sent.as_deref().unwrap().contains(&format!("'{name}' = ")), "{name} was sent");
    }
    boot(&mut task).unwrap();
    assert_eq!(rig.cards_started(), [false, true, true], "and the next start is on virtio from the first");
    assert_eq!(rig.guest.times_asked("$driverFiles"), 1);
    assert_eq!(rig.guest.times_asked("$checkCard"), 1, "only the first start on it is a trial");
}

#[test]
fn a_windows_that_has_the_driver_already_is_sent_nothing() {
    let rig = rig("staged\r\n", "", UP_THERE);
    let mut task = rig.task();
    boot(&mut task).unwrap();
    assert_eq!(rig.cards_started(), [false, true]);
    assert_eq!(rig.guest.times_asked("$driverFiles"), 0);
}

#[test]
fn a_card_with_no_address_goes_back_to_the_e1000e_for_good_and_the_start_goes_on() {
    let rig = rig(NEEDS, "staged\r\n", "the virtio card has no IPv4 address\r\n");
    let mut task = rig.task();
    boot(&mut task).unwrap();
    assert_eq!(rig.cards_started(), [false, true, false]);
    assert!(task.error.starts_with(BACK_ON_E1000E), "{}", task.error);
    let saved = rig.saved(&task);
    assert!(!saved.virtio_net && !on_trial(&rig.context, &saved));
    let why = fs::read_to_string(refused_file(&rig.context, &saved)).unwrap();
    assert!(why.contains("no IPv4 address"), "{why}");
    boot(&mut task).unwrap();
    assert_eq!(rig.cards_started(), [false, true, false, false]);
    assert_eq!(rig.guest.times_asked("$driverFiles"), 1, "a machine that went back isn't moved again");
}

#[test]
fn a_guest_that_was_not_readied_keeps_its_card_and_is_asked_again_next_time() {
    let rig = rig(NEEDS, "FAILED virtio net: pnputil did not add it\r\n", UP_THERE);
    let mut task = rig.task();
    boot(&mut task).unwrap();
    boot(&mut task).unwrap();
    assert_eq!(rig.cards_started(), [false, false], "no VM was started again for it");
    assert_eq!(rig.guest.times_asked("$driverFiles"), 2);
    assert!(!rig.saved(&task).virtio_net);
}

#[test]
fn a_program_folder_without_the_driver_asks_the_guest_nothing() {
    let rig = rig(NEEDS, "staged\r\n", UP_THERE);
    fs::remove_file(rig.context.paths.virtio_drivers().join("netkvm.sys")).unwrap();
    let mut task = rig.task();
    assert!(!ready_windows(&mut task).unwrap());
    assert!(rig.guest.asked.lock().unwrap().is_empty());
}

#[test]
fn only_a_windows_machine_on_the_e1000e_that_never_went_back_is_moved() {
    let rig = rig(NEEDS, "staged\r\n", UP_THERE);
    let windows = machine(&rig.context);
    let not_due = [
        Machine { kind: Kind::Plain, ..windows.clone() },
        Machine { installing: true, ..windows.clone() },
        Machine { throwaway: true, ..windows.clone() },
        Machine { virtio_net: true, ..windows.clone() },
    ];
    for vm in not_due {
        assert!(!ready_windows(&mut Task::new(&rig.context, &rig.host, "start", vm)).unwrap());
    }
    fs::write(refused_file(&rig.context, &windows), "no address\n").unwrap();
    assert!(!ready_windows(&mut Task::new(&rig.context, &rig.host, "start", windows)).unwrap());
    assert!(rig.guest.asked.lock().unwrap().is_empty());
}

/// `guesthouse-vmm` has no e1000e to move from or go back to. A machine sent back to it there would not
/// start again, and stay off the faster card on QEMU for good.
#[test]
fn a_start_on_the_native_backend_neither_moves_a_machine_nor_ends_a_trial() {
    let rig = rig(NEEDS, "staged\r\n", "the virtio card is not there\r\n");
    let native = Machine { vmm_backend: VmmBackend::Native, ..machine(&rig.context) };
    let mut task = Task::new(&rig.context, &rig.host, "start", native.clone());
    assert!(!ready_windows(&mut task).unwrap() && !task.machine.virtio_net);

    let moved = Machine { virtio_net: true, ..native };
    fs::write(trial_file(&rig.context, &moved), "").unwrap();
    let mut task = Task::new(&rig.context, &rig.host, "start", moved.clone());
    assert!(!went_back(&mut task).unwrap() && task.machine.virtio_net);
    assert!(rig.guest.asked.lock().unwrap().is_empty());
    assert!(!refused_file(&rig.context, &moved).exists());
    let on_qemu = Machine { vmm_backend: VmmBackend::Qemu, ..moved };
    assert!(on_trial(&rig.context, &on_qemu), "the trial is still due there");
}

/// The app keeps its own copy of each machine from when it opened, and a setting changed there must not
/// put a Windows machine's card back. A plain machine's card is the user's own setting.
#[test]
fn a_saved_setting_keeps_a_windows_machines_card_and_a_plain_machines_is_the_users() {
    let rig = rig(NEEDS, "staged\r\n", UP_THERE);
    let windows = machine(&rig.context);
    let moved = Machine { virtio_net: true, ..windows.clone() };
    moved.save_disk_place(&rig.context).unwrap();
    Machine { cores: windows.cores + 1, ..windows.clone() }.save(&rig.context).unwrap();
    assert!(load(&rig.context, &windows.id).unwrap().virtio_net);
    let plain = Machine { kind: Kind::Plain, virtio_net: true, ..windows.clone() };
    plain.save(&rig.context).unwrap();
    Machine { virtio_net: false, ..plain }.save(&rig.context).unwrap();
    assert!(!load(&rig.context, &windows.id).unwrap().virtio_net);
}

/// A disk from before the move has no driver for the virtio card, so going back to it puts the card back.
#[test]
fn going_back_to_a_snapshot_puts_the_card_back_with_the_disk() {
    let rig = rig(NEEDS, "staged\r\n", UP_THERE);
    let mut moved = Machine { virtio_net: true, ..machine(&rig.context) };
    moved.save_disk_place(&rig.context).unwrap();
    let before = rig.context.paths.program.join("before.json");
    fs::write(&before, r#"{"name": "x", "nvme": false}"#).unwrap();
    crate::snapshot_state::restore_disk_place(&rig.context, &mut moved, before).unwrap();
    assert!(!moved.virtio_net && !load(&rig.context, &moved.id).unwrap().virtio_net);
}
