use super::*;
use crate::actions::desktop::DESKTOP_SCRIPT;
use crate::actions::tests::{plain_task_context, with_vm_running};
use crate::agent::GuestAgent;
use crate::context::Context;
use crate::disk_image::qemu_img;
use crate::gpu_maker::GpuMaker;
use crate::machine::{Machine, load};
use crate::testing::{Scratch, with_native_backend};
use crate::vm_args::VmPlan;
use crate::vm_host::stand_in::RecordingHost;
use crate::vm_host::{Stopped, VmHost};
use std::fs;
use std::sync::Arc;

const CARD: &str = "0000:03:00.0";
const NO_ANSWER: &str = "The VM did not start: the agent never answered.";

/// Windows with its desktop up and its GPU working.
struct Guest;

impl GuestAgent for Guest {
    fn ask(&self, _end: &crate::guest_end::GuestEnd, _token: &str, script: &str, _seconds: u64) -> String {
        match script {
            DESKTOP_SCRIPT => "3\n",
            _ if script.contains("Win32_VideoController") => "gpu working 1\n",
            _ if script.contains("OpenCLDriverName") => "device key set\n",
            _ => "",
        }
        .to_owned()
    }
}

/// A host whose VM comes and goes, and which may not start the native backend.
struct Host {
    inner: RecordingHost,
    context: Context,
    native_fails: bool,
}

impl VmHost for Host {
    fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
        self.inner.start(plan, machine)?;
        self.inner.calls.lock().unwrap().push(machine.vmm_backend.as_str().to_owned());
        if self.native_fails && machine.vmm_backend == VmmBackend::Native {
            return Err(Failure::new(NO_ANSWER));
        }
        with_vm_running(&self.context);
        Ok(())
    }

    fn stop(&self, machine: &Machine, seconds: u64) -> Result<Stopped> {
        let _ = fs::remove_dir_all(self.context.processes.join("40"));
        self.inner.stop(machine, seconds)
    }

    fn release(&self) -> Result<()> {
        self.inner.release()
    }
}

struct Rig {
    _scratch: Scratch,
    context: Context,
    host: Host,
    machine: Machine,
}

/// A machine made for the native backend whose install has had its first start on QEMU, and is up there.
fn rig(native_fails: bool, change: impl Fn(&mut Machine)) -> Rig {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.agent = Arc::new(Guest);
    with_native_backend(&scratch, &context);
    crate::linux::amd::stand_in::fake_render_node(&scratch, 129, CARD, "0x8086", 0xe20b);
    crate::setup::intel::stand_in::lay_out_driver(&scratch, "intel-driver");
    let driver = scratch.path("intel-driver");
    crate::setup::intel::write_intel_setup(&context, &driver, "32.0.101.9175").unwrap();
    let folder = context.paths.machines.join("win");
    fs::create_dir_all(&folder).unwrap();
    let name = |file: &str| folder.join(file).display().to_string();
    let mut machine = Machine {
        nvme: true,
        virtio_net: true,
        tpm: false,
        ..Machine::new("win", "Win", &name("disk.qcow2"), &name("vars.fd"))
    };
    machine.use_windows_card(GpuMaker::Intel, CARD);
    change(&mut machine);
    qemu_img(&["create", "-q", "-f", "qcow2"], &[machine.disk.as_ref(), "64M".as_ref()]).unwrap();
    let mut settings = vec![9; 1 << 16];
    settings[40..44].copy_from_slice(b"_FVH");
    fs::write(&machine.vars, settings).unwrap();
    machine.save(&context).unwrap();
    made_for_native::keep(&context, &machine).unwrap();
    crate::agent::make_token(&context, &machine).unwrap();
    fs::create_dir_all(context.run_folder(None)).unwrap();
    with_vm_running(&context);
    let host = Host { inner: RecordingHost::default(), context: context.clone(), native_fails };
    Rig { _scratch: scratch, context, host, machine }
}

fn kept_off_virtio(context: &Context, machine: &Machine) -> bool {
    let [_, kept] = crate::actions::virtio_disk_state_files(context, machine);
    kept.is_file()
}

impl Rig {
    /// What the install says at its end, and the machine it leaves.
    fn finish(&self) -> (String, Machine) {
        let mut task = Task::new(&self.context, &self.host, "install", self.machine.clone());
        after_install(&mut task);
        let saved = load(&self.context, "win").unwrap();
        assert_eq!(saved, task.machine);
        assert_eq!(made_for_native::take(&self.context, &saved), Ok(false), "it is tried once");
        (task.error, saved)
    }
}

#[test]
fn windows_goes_to_the_native_backend_after_its_first_start_on_qemu() {
    let rig = rig(false, |_| {});
    let (said, machine) = rig.finish();
    assert_eq!(said, "");
    assert_eq!(rig.host.inner.said(), ["stop 100", "start gpu", "native"]);
    assert_eq!(machine.vmm_backend, VmmBackend::Native);
    assert!(machine.disk.ends_with("/disk.raw"), "{}", machine.disk);
    assert!(!kept_off_virtio(&rig.context, &machine), "it can move to the virtio disk there");
    let kept = old_disk(&rig.context, &machine).unwrap().kept;
    assert_eq!((kept.backend, kept.disk), (VmmBackend::Qemu, rig.machine.disk.clone()));
}

#[test]
fn a_windows_that_does_not_start_there_is_back_on_qemu_and_up() {
    let rig = rig(true, |_| {});
    let (said, machine) = rig.finish();
    assert!(said.starts_with(ON_QEMU) && said.contains(NO_ANSWER), "{said}");
    assert_eq!((machine.vmm_backend, &machine.disk), (VmmBackend::Qemu, &rig.machine.disk));
    assert!(kept_off_virtio(&rig.context, &machine), "its user can switch it again");
    let calls = rig.host.inner.said();
    assert_eq!(calls[calls.len() - 2..], ["start gpu", "qemu"], "{calls:?}");
}

#[test]
fn a_machine_that_can_not_move_is_not_shut_down_for_it() {
    let rig = rig(false, |machine| machine.virtio_net = false);
    let (said, machine) = rig.finish();
    assert!(said.starts_with(ON_QEMU) && said.contains("no driver for a network card"), "{said}");
    assert!(rig.host.inner.said().is_empty(), "Windows stays up");
    assert_eq!(machine.vmm_backend, VmmBackend::Qemu);
}

#[test]
fn a_switch_that_is_refused_leaves_windows_up_on_qemu() {
    let rig = rig(false, |_| {});
    qemu_img(&["snapshot", "-c", "mine"], &[rig.machine.disk.as_ref()]).unwrap();
    let (said, machine) = rig.finish();
    assert!(said.contains("Its disk has 1 snapshot"), "{said}");
    assert_eq!(rig.host.inner.said(), ["stop 100", "start gpu", "qemu"]);
    assert_eq!((machine.vmm_backend, machine.disk), (VmmBackend::Qemu, rig.machine.disk.clone()));
}

#[test]
fn a_machine_that_had_no_first_start_says_what_to_do() {
    let rig = rig(false, |_| {});
    fs::remove_dir_all(rig.context.processes.join("40")).unwrap();
    let (said, machine) = rig.finish();
    assert_eq!(said, format!("{ON_QEMU} {NOT_STARTED}"));
    assert!(rig.host.inner.said().is_empty());
    assert_eq!(machine.vmm_backend, VmmBackend::Qemu);
}

#[test]
fn a_machine_made_for_qemu_is_left_alone() {
    let rig = rig(false, |_| {});
    assert_eq!(made_for_native::take(&rig.context, &rig.machine), Ok(true));
    assert_eq!(rig.finish().0, "");
    assert!(rig.host.inner.said().is_empty());
}
