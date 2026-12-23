use super::*;
use crate::machine::Kind;
use crate::monitor::stand_in::RecordingMonitor;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use serde_json::json;
use std::sync::Arc;

fn plain() -> Machine {
    Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") }
}

#[test]
fn the_note_is_the_machines_own_and_in_its_own_slot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (lab, other) = (plain(), Machine { id: "other".into(), ..plain() });
    assert!(!on_purpose(&context, &lab, None));
    write_note(&context, &lab).unwrap();
    assert!(on_purpose(&context, &lab, None) && on_purpose(&context, &lab, Some(slots::first())));
    assert!(!on_purpose(&context, &other, None), "a slot is any machine's");
    assert!(!on_purpose(&context, &lab, Some(slots::number(1))));
    remove_note(&context).unwrap();
    assert!(!on_purpose(&context, &lab, None));
    remove_note(&context).unwrap();
}

#[test]
fn a_machine_paused_on_purpose_is_not_resumed_and_one_left_paused_is() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let monitor = Arc::new(RecordingMonitor::answering(Some(json!({"return": {"status": "paused"}}))));
    context.monitor = monitor.clone();
    let lab = plain();
    assert!(left_paused(&context, &lab, None), "held, and nobody said so");
    write_note(&context, &lab).unwrap();
    assert!(!left_paused(&context, &lab, None), "held on purpose");
    monitor.set_answer(Some(json!({"return": {"status": "running"}})));
    remove_note(&context).unwrap();
    assert!(!left_paused(&context, &lab, None), "running");
    monitor.set_answer(None);
    assert!(!left_paused(&context, &lab, None), "a busy monitor says nothing");
}

#[test]
fn which_machines_can_be_paused() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let windows = |maker| Machine { kind: Kind::Windows, gpu_maker: Some(maker), ..plain() };
    let refused = |maker: GpuMaker| Some(format!("Pause has not been tested on {} cards yet.", maker.name()));
    assert_eq!(refusal(&context, &plain()), None, "no GPU");
    assert_eq!(refusal(&context, &Machine { opencore: "/oc.img".into(), ..plain() }), None, "macOS");
    assert_eq!(refusal(&context, &windows(GpuMaker::Amd)), None);
    assert_eq!(refusal(&context, &windows(GpuMaker::Nvidia)), None);
    assert_eq!(refusal(&context, &windows(GpuMaker::Intel)), refused(GpuMaker::Intel));
    let native = |machine| Machine { vmm_backend: crate::vmm_backend::VmmBackend::Native, ..machine };
    for maker in TESTED_ON {
        assert_eq!(refusal(&context, &native(windows(maker))), None, "{maker:?} on the native backend");
    }
    assert_eq!(refusal(&context, &native(plain())), None, "it has no card");
    // A Windows machine from before makers were saved is on NVIDIA's card.
    let before = Machine { kind: Kind::Windows, ..plain() };
    assert_eq!(refusal(&context, &before), None);
    // Linux guests: the forwarded GPU is NVIDIA's; one on a card of its own is that card's maker's.
    let linux = Machine { kind: Kind::Linux, gpu_preview: true, ..plain() };
    assert_eq!(refusal(&context, &linux), None);
    assert_eq!(refusal(&context, &Machine { linux_gpu: true, ..plain() }), None);
    let on_card = Machine { amd_gpu: "0000:03:00.0".into(), ..linux.clone() };
    assert_eq!(refusal(&context, &on_card), None);
    crate::setup::cards::stand_in::fake_pci(&scratch, "0000:03:00.0", 0xe20b, "0x8086", "0x030000");
    assert_eq!(refusal(&context, &on_card), refused(GpuMaker::Intel));
    // A Linux guest with its GPU preview off has no GPU.
    assert_eq!(refusal(&context, &Machine { gpu_preview: false, ..linux }), None);
    let installing = Machine { installing: true, ..plain() };
    assert_eq!(
        refusal(&context, &installing).as_deref(),
        Some("The machine is being installed, so it can't be paused.")
    );
}

#[test]
fn a_paused_machine_says_so_on_its_row_and_keeps_its_slot() {
    use crate::processes::stand_in::fake_process;
    use crate::tasks::{State, status};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let lab = plain();
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    fake_process(&context, 40, &[&qemu, "-qmp", &socket, "file=/d,format=qcow2"], &[], "");
    assert_eq!(status(&context, &lab).state, State::Running);
    write_note(&context, &lab).unwrap();
    let found = status(&context, &lab);
    assert_eq!((found.state, found.slot), (State::Paused, Some(0)));
    assert_eq!(found.state.name(), "Paused");
    // A note whose QEMU has gone is no pause.
    std::fs::remove_dir_all(context.processes.join("40")).unwrap();
    assert_eq!(status(&context, &lab).state, State::Off);
}
