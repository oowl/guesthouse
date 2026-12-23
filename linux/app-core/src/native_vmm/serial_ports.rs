//! The virtio-serial controller of a native machine and the ports on it, for the same uses as QEMU's:
//!
//! - Windows has the controller from its install on. The guest's service runs the agent only while it sees
//!   one, or the Kosm-Bus hub, which every native machine has: either does, and so do both.
//! - A Linux or plain guest has the clipboard's port (`vm_args/clipboard_port.rs`).
//! - The plugins have theirs (`vm_args/plugin_ports.rs`).
//!
//! QEMU has a controller for each of them. Here all ports are on one, so that a plugin's first port
//! brings no new device. A guest finds a port by its name. `guesthouse-vmm` listens on each port's socket in the
//! run folder, as QEMU does.

use crate::vm_args::{Boot, CLIPBOARD_PORT_NAME, CLIPBOARD_SOCKET, VmPlan};
use guesthouse_plugins_core::PortKind;

/// The guest's name for each port, and its socket's in the run folder.
fn ports(plan: &VmPlan) -> Vec<(String, String)> {
    let clipboard = plan.has_clipboard_port().then(|| (CLIPBOARD_PORT_NAME.into(), CLIPBOARD_SOCKET.into()));
    let plugins = plan.plugin_ports.iter().filter(|planned| planned.port.kind == PortKind::Serial);
    clipboard
        .into_iter()
        .chain(plugins.map(|planned| (planned.port.serial_name(&planned.plugin), planned.socket_file())))
        .collect()
}

/// The sockets a start with this plan makes, which an earlier run may have left something in place of.
pub(crate) fn sockets(plan: &VmPlan) -> impl Iterator<Item = String> {
    ports(plan).into_iter().map(|(_, socket)| socket)
}

/// `guesthouse-vmm`'s flags for them, each with its value.
pub(super) fn arguments(plan: &VmPlan) -> Vec<(&'static str, String)> {
    let mut arguments = Vec::new();
    if matches!(plan.boot, Boot::Install { .. } | Boot::Gpu) {
        arguments.push(("--virtio-serial", "1".to_owned()));
    }
    arguments.extend(ports(plan).into_iter().map(|(name, socket)| {
        ("--virtio-serial-port", format!("{name}={}", plan.run_folder.join(socket).display()))
    }));
    arguments
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::NativeVmmLaunchPlan;
    use super::super::tests::{fake_binaries, flag_value, flag_values};
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::plugins::PlannedPort;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use guesthouse_plugins_core::GuestPort;

    pub(in crate::native_vmm) fn plugin_port(name: &str, kind: PortKind, guest: Option<u16>) -> PlannedPort {
        PlannedPort { plugin: "echo".into(), port: GuestPort { name: name.into(), kind, guest } }
    }

    #[test]
    fn windows_has_the_controller_from_its_install_on_and_linux_the_clipboards_port() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let install = Boot::Install { iso: "/w.iso".into(), answer: "/m/answer.iso".into() };
        for (kind, boot) in [
            (Kind::Windows, install),
            (Kind::Windows, Boot::Gpu),
            (Kind::Plain, Boot::Plain { iso: String::new() }),
        ] {
            let machine =
                Machine { kind, sound: false, ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd") };
            let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
            let args = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap().args;
            let ports = flag_values(&args, "--virtio-serial-port");
            if kind == Kind::Windows {
                assert_eq!(flag_value(&args, "--virtio-serial"), Some("1"));
                assert!(ports.is_empty(), "{ports:?}");
            } else {
                let socket = plan.run_folder.join(CLIPBOARD_SOCKET);
                assert_eq!(ports, [format!("{CLIPBOARD_PORT_NAME}={}", socket.display())]);
                assert_eq!(flag_value(&args, "--virtio-serial"), None);
            }
        }
    }

    #[test]
    fn a_plugins_serial_port_is_on_its_socket_and_its_tcp_port_is_not_one() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine { sound: false, ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd") };
        let mut plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
        let serial = plugin_port("control", PortKind::Serial, None);
        plan.plugin_ports = vec![serial.clone(), plugin_port("bulk", PortKind::Tcp, Some(43241))];
        let native = NativeVmmLaunchPlan::build(&plan, &machine, &fake_binaries(&scratch)).unwrap();
        let socket = plan.run_folder.join(serial.socket_file());
        let wanted = format!("com.ruxn.guesthouse.plugin.echo.control={}", socket.display());
        assert_eq!(flag_values(&native.args, "--virtio-serial-port"), [wanted]);
        assert_eq!(sockets(&plan).collect::<Vec<_>>(), [serial.socket_file()]);
    }
}
