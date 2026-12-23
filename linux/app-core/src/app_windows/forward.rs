//! The way in to the helper: a forward of its own on the machine, from a loopback port of this PC that
//! QEMU picks, to the port the helper listens on in the guest, as the files helper has one. It goes through QEMU's own network, as
//! the agent's and the files helper's do, because that is the one thing that can run a connection to
//! the guest in every network mode. It is made only for a machine that has app windows on.

use crate::context::Context;
use crate::machine::Machine;
use crate::native_vmm::NativeForward;
use crate::network::{GUEST_APP_WINDOWS_PORT, Protocol};
use crate::processes::running_vms;
use crate::vmm_control::read_native_forwards;
use guesthouse_daemon::slot::Slot;

/// QEMU's own word for the forward, from a loopback port it picks.
pub fn forward_word() -> String {
    crate::vm_args::picked_port_forward(GUEST_APP_WINDOWS_PORT)
}

/// Whether the running machine has the forward. QEMU has it among its words, and with the native backend
/// the network helper has it, which the run folder's note of the forwards says. `Some(false)` is a machine that was started
/// before app windows was switched on, or by a build before it: nothing on this PC can reach its
/// helper until it is started again. `None` when no VM of the machine can be found to look at, or the
/// note can't be read.
pub fn running_machine_has_forward(context: &Context, machine: &Machine, slot: Option<Slot>) -> Option<bool> {
    let wanted = forward_word();
    let vms = running_vms(context);
    let qemu = vms.get(&slot.unwrap_or(context.slot).number()).filter(|qemu| qemu.runs(machine))?;
    if qemu.is_native_vmm() {
        let note = read_native_forwards(&context.run_folder(slot)).ok()??;
        let is_it = |forward: &NativeForward| {
            forward.protocol == Protocol::Tcp && forward.guest_port == GUEST_APP_WINDOWS_PORT
        };
        return Some(note.forwards.iter().any(is_it));
    }
    Some(qemu.words.iter().any(|word| String::from_utf8_lossy(word).contains(&wanted)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_vmm::{NATIVE_FORWARDS_FILE, NativeForwardsNote};
    use crate::processes::stand_in::fake_process;
    use crate::testing::{Scratch, scratch_context};
    use std::fs;

    const DISK: &str = "/vm/a.raw";

    fn machine() -> Machine {
        Machine::new("a", "A", DISK, "/v")
    }

    fn note(forwards: &[(Protocol, u16)]) -> Vec<u8> {
        let forwards = forwards
            .iter()
            .map(|&(protocol, guest_port)| NativeForward { protocol, host_port: 40_000, guest_port })
            .collect();
        let note = NativeForwardsNote { net_helper_pid: None, net_helper_start_time: None, forwards };
        serde_json::to_vec(&note).unwrap()
    }

    #[test]
    fn a_native_machines_forward_is_the_one_its_run_folder_notes() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let run = context.run_folder(None);
        fs::create_dir_all(&run).unwrap();
        let folder = run.display().to_string();
        let words = ["/opt/guesthouse-vmm", "--run-dir", &folder, "--disk", DISK, "--memory-mb", "4096"];
        fake_process(&context, 300, &words, &[], "");
        let has = || running_machine_has_forward(&context, &machine(), None);
        let noted = |what: &[u8]| fs::write(run.join(NATIVE_FORWARDS_FILE), what).unwrap();

        assert_eq!(has(), None, "no note says nothing of the forward");
        noted(b"not a note");
        assert_eq!(has(), None);
        noted(&note(&[(Protocol::Tcp, 8765), (Protocol::Udp, GUEST_APP_WINDOWS_PORT)]));
        assert_eq!(has(), Some(false));
        noted(&note(&[(Protocol::Tcp, 8765), (Protocol::Tcp, GUEST_APP_WINDOWS_PORT)]));
        assert_eq!(has(), Some(true));
        let other = Machine::new("b", "B", "/vm/b.raw", "/v");
        assert_eq!(running_machine_has_forward(&context, &other, None), None);
    }
}
