//! What is offered beside the switch, on real disks, and that a switch then does what was offered.

use super::*;
use crate::actions::{Task, virtio_disk_state_files};
use crate::backend_switch::{FORGET_TASK, PUT_BACK_TASK, SWITCH_TASK, forget_old, put_back, switch};
use crate::disk_image::qemu_img;
use crate::library::make_disk;
use crate::machine::load;
use crate::testing::{Scratch, scratch_context, with_native_backend};
use crate::vm_host::stand_in::RecordingHost;

fn made(scratch: &Scratch, context: &Context, kind: Kind) -> Machine {
    let folder = context.paths.machines.join("vm");
    std::fs::create_dir_all(&folder).unwrap();
    let vars = scratch.write("vm.fd", "firmware").display().to_string();
    let disk = folder.join("disk.qcow2").display().to_string();
    let machine = Machine { kind, nvme: true, virtio_net: true, ..Machine::new("vm", "VM", &disk, &vars) };
    machine.save(context).unwrap();
    make_disk(context, &machine, 1).unwrap();
    machine
}

fn refusal(context: &Context, machine: &Machine) -> String {
    match offer(context, machine).unwrap().standing {
        Standing::Refused(why) => why,
        other => panic!("{other:?}"),
    }
}

#[test]
fn it_is_offered_only_where_the_machine_has_another_backend() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = made(&scratch, &context, Kind::Plain);
    assert_eq!(offer(&context, &machine), None, "this build has no guesthouse-vmm");
    // One that is on it all the same can go back.
    let native = Machine { vmm_backend: VmmBackend::Native, ..machine.clone() };
    assert!(offer(&context, &native).is_some());
    with_native_backend(&scratch, &context);
    assert_eq!(offer(&context, &machine), Some(Offer { standing: Standing::Ready, kept: None }));
    let mac = Machine { opencore: "/m/opencore.qcow2".into(), ..machine.clone() };
    assert_eq!(offer(&context, &mac), None);
    let ubuntu = Machine { kind: Kind::Linux, ..machine };
    assert_eq!(refusal(&context, &ubuntu), crate::native_limits::NO_UBUNTU);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, SWITCH_TASK, ubuntu);
    assert_eq!(switch(&mut task, VmmBackend::Native).unwrap_err().0, crate::native_limits::NO_UBUNTU);
}

#[test]
fn what_is_in_the_way_is_said_before_the_switch_is_asked_for() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = made(&scratch, &context, Kind::Windows);
    assert_eq!(offer(&context, &machine).unwrap().standing, Standing::Ready);
    assert!(refusal(&context, &Machine { installing: true, ..machine.clone() }).contains("not finished"));
    let no_card = Machine { virtio_net: false, ..machine.clone() };
    assert!(refusal(&context, &no_card).contains("no driver for a network card"));
    qemu_img(&["snapshot", "-c", "mine"], &[machine.disk.as_ref()]).unwrap();
    assert!(refusal(&context, &machine).starts_with("Its disk has 1 snapshot, which would be lost."));
    assert!(plan(&context, &machine).unwrap_err().0.starts_with("Its disk has 1 snapshot"));
}

#[test]
fn a_windows_on_a_virtio_disk_leaves_it_first() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = Machine { virtio_disk: true, ..made(&scratch, &context, Kind::Windows) };
    machine.save_disk_place(&context).unwrap();
    assert_eq!(offer(&context, &machine).unwrap().standing, Standing::OnVirtio);
    let throwaway = Machine { throwaway: true, ..machine.clone() };
    assert_eq!(refusal(&context, &throwaway), THROWAWAY_ON_VIRTIO);
    assert_eq!(leave_virtio_disk(&context, &throwaway).unwrap_err().0, THROWAWAY_ON_VIRTIO);
    leave_virtio_disk(&context, &machine).unwrap();
    assert_eq!(offer(&context, &machine).unwrap().standing, Standing::LeavingVirtio);
    // The start that moved it, which has not been seen to work yet.
    let moved = Machine { virtio_disk: false, ..machine };
    let [trial, _] = virtio_disk_state_files(&context, &moved);
    std::fs::write(&trial, "").unwrap();
    assert_eq!(refusal(&context, &moved), FIRST_START_DUE);
    std::fs::remove_file(trial).unwrap();
    assert_eq!(offer(&context, &moved).unwrap().standing, Standing::Ready);
}

#[test]
fn what_is_kept_after_a_switch_can_be_gone_back_to_or_forgotten() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = made(&scratch, &context, Kind::Windows);
    let words = plan(&context, &machine).unwrap();
    assert!(words.starts_with("Its disk is written again") && words.contains("new network card"), "{words}");
    let host = RecordingHost::default();
    let task = |action: &str| Task::new(&context, &host, action, load(&context, "vm").unwrap());
    switch(&mut task(SWITCH_TASK), other(&machine)).unwrap();
    let native = load(&context, "vm").unwrap();
    assert_eq!((native.vmm_backend, other(&native)), (VmmBackend::Native, VmmBackend::Qemu));

    let kept = offer(&context, &native).unwrap().kept.unwrap();
    assert_eq!((kept.backend, kept.disk.as_str()), (VmmBackend::Qemu, machine.disk.as_str()));
    assert_eq!(kept.files.iter().map(|(file, _)| file.as_str()).collect::<Vec<_>>(), [machine.disk.as_str()]);
    put_back(&mut task(PUT_BACK_TASK), &kept.disk).unwrap();
    let back = load(&context, "vm").unwrap();
    assert_eq!((back.vmm_backend, back.disk.as_str()), (VmmBackend::Qemu, machine.disk.as_str()));

    let kept = offer(&context, &back).unwrap().kept.unwrap();
    assert_eq!((kept.backend, kept.disk.as_str()), (VmmBackend::Native, native.disk.as_str()));
    forget_old(&mut task(FORGET_TASK), &kept.asked).unwrap();
    assert_eq!(offer(&context, &back).unwrap().kept, None);
    assert!(std::path::Path::new(&native.disk).exists(), "nothing is deleted");
}
