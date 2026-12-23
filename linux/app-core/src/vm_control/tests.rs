//! Which of the two runs a slot's VM, by what the last one to start there left.

use super::*;
use crate::monitor::QmpMonitor;
use crate::monitor::stand_in::RecordingMonitor;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::vmm_control::stand_in::MockVmmServer;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

struct Slots {
    context: Context,
    qemu: Arc<RecordingMonitor>,
    _scratch: Scratch,
}

/// Two slots' folders, and a QEMU that says its guest runs whenever it is asked.
fn slots_folders() -> Slots {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let qemu = Arc::new(RecordingMonitor::answering(Some(json!({"return": {"status": "running"}}))));
    context.monitor = qemu.clone();
    for slot in [1, 2] {
        context.make_run_folder(Some(slots::number(slot))).unwrap();
    }
    Slots { context, qemu, _scratch: scratch }
}

impl Slots {
    fn socket(&self, slot: u8, name: &str) -> PathBuf {
        self.context.run_folder(Some(slots::number(slot))).join(name)
    }

    /// A file nobody listens on, as a VMM that was killed leaves it.
    fn left_over(&self, slot: u8, name: &str) {
        drop(UnixListener::bind(self.socket(slot, name)).unwrap());
    }

    fn native(&self, slot: u8) -> MockVmmServer {
        MockVmmServer::start(self.socket(slot, VMM_CONTROL_SOCKET))
    }

    fn vm(&self, slot: u8) -> Box<dyn VmmControl + '_> {
        vm_in_slot(&self.context, Some(slots::number(slot)))
    }

    /// The commands QEMU got since the last look.
    fn qemu_heard(&self) -> Vec<String> {
        std::mem::take(&mut *self.qemu.commands.lock().unwrap()).into_iter().map(|c| c.name).collect()
    }
}

#[test]
fn a_slot_is_asked_through_what_runs_its_vm_and_no_other() {
    let slots = slots_folders();
    let native = slots.native(1);
    let _monitor = UnixListener::bind(slots.socket(2, MAIN_SOCKET)).unwrap();
    slots.vm(1).reset().unwrap();
    assert_eq!(slots.qemu_heard(), [""; 0]);
    slots.vm(2).reset().unwrap();
    assert_eq!(slots.qemu_heard(), ["system_reset"]);
    assert_eq!(native.recorded(), [json!({"op": "reset"})]);
}

#[test]
fn a_file_left_by_the_vm_before_does_not_say_who_runs_there() {
    let slots = slots_folders();
    slots.left_over(1, VMM_CONTROL_SOCKET);
    let _monitor = UnixListener::bind(slots.socket(1, MAIN_SOCKET)).unwrap();
    slots.vm(1).cont().unwrap();
    assert_eq!(slots.qemu_heard(), ["cont"]);

    slots.left_over(2, MAIN_SOCKET);
    let native = slots.native(2);
    slots.vm(2).cont().unwrap();
    assert_eq!(slots.qemu_heard(), [""; 0]);
    assert_eq!(native.recorded(), [json!({"op": "cont"})]);
}

#[test]
fn with_nothing_running_nothing_answers() {
    let mut slots = slots_folders();
    slots.context.monitor = Arc::new(QmpMonitor);
    for left in [&[][..], &[MAIN_SOCKET], &[VMM_CONTROL_SOCKET], &[MAIN_SOCKET, VMM_CONTROL_SOCKET]] {
        for name in left {
            let _ = std::fs::remove_file(slots.socket(1, name));
            slots.left_over(1, name);
        }
        for answer in [slots.vm(1).ping(), slots.vm(1).stop().map(drop), slots.vm(1).reset()] {
            assert_eq!(answer.unwrap_err().kind(), io::ErrorKind::NotConnected, "{left:?}");
        }
        assert_eq!(slots.context.run_state(Some(slots::number(1))), None, "{left:?}");
        for name in left {
            std::fs::remove_file(slots.socket(1, name)).unwrap();
        }
    }
}

#[test]
fn a_slot_that_changes_between_the_two_is_asked_the_new_way_from_the_next_start_on() {
    let slots = slots_folders();
    let native = slots.native(1);
    let before = slots.vm(1);
    before.ping().unwrap();
    drop(native);

    // As a start with QEMU does, whose monitor comes up after.
    std::fs::remove_file(slots.socket(1, VMM_CONTROL_SOCKET)).unwrap();
    let monitor = UnixListener::bind(slots.socket(1, MAIN_SOCKET)).unwrap();
    assert_eq!(before.reset().unwrap_err().kind(), io::ErrorKind::NotConnected);
    assert_eq!(slots.qemu_heard(), [""; 0], "what was meant for the VM before is not said to this one");
    slots.vm(1).reset().unwrap();
    assert_eq!(slots.qemu_heard(), ["system_reset"]);

    drop(monitor);
    std::fs::remove_file(slots.socket(1, MAIN_SOCKET)).unwrap();
    let native = slots.native(1);
    slots.vm(1).reset().unwrap();
    assert_eq!(native.recorded(), [json!({"op": "reset"})]);
    assert_eq!(slots.qemu_heard(), [""; 0]);
}

#[test]
fn with_both_listening_the_trait_and_the_monitor_ask_the_same_one() {
    let slots = slots_folders();
    let native = slots.native(1);
    let _monitor = UnixListener::bind(slots.socket(1, MAIN_SOCKET)).unwrap();
    slots.vm(1).cont().unwrap();
    assert_eq!(slots.qemu_heard(), ["cont"]);
    assert!(native.recorded().is_empty());
}

#[test]
fn where_the_guest_stands_is_said_in_qemus_words_whatever_runs_it() {
    let slots = slots_folders();
    let state = |slot| slots.context.run_state(Some(slots::number(slot)));
    assert_eq!(state(2).as_deref(), Some("running"));
    assert_eq!(slots.qemu_heard(), ["query-status"]);

    let native = slots.native(1);
    assert_eq!(state(1).as_deref(), Some("running"));
    slots.vm(1).stop().unwrap();
    assert!(is_paused(&state(1).unwrap()));
    slots.vm(1).cont().unwrap();
    native.ending.store(true, Ordering::SeqCst);
    // A guest that has shut down was not left paused, and nothing resumes it.
    assert!(!is_paused(&state(1).unwrap()));
    assert_eq!(slots.qemu_heard(), [""; 0]);
}

#[test]
fn qemu_is_not_asked_for_what_it_has_no_way_to_do_here() {
    let slots = slots_folders();
    let vm = slots.vm(1);
    assert_eq!(vm.quit().unwrap_err().kind(), io::ErrorKind::Unsupported);
    assert!(vm.change_disc(Some("/disc.iso"), false).is_err());
    assert!(vm.ask_guest_to_eject().is_err());
    assert!(vm.audio_mixer(None).is_err());
    assert_eq!(slots.qemu_heard(), [""; 0]);
}
