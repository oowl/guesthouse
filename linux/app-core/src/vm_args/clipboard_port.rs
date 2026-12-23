//! The clipboard's serial port in a Linux guest: a virtio-serial device with one port, whose host
//! end QEMU listens for on a socket in the run folder. The guest's clipboard helper opens
//! `/dev/virtio-ports/com.ruxn.guesthouse.clipboard` and speaks `guesthouse-clipboard-core` JSON
//! lines with `guesthouse-screen`.

use super::arguments::words;
use super::{Boot, VmPlan};

/// QEMU listens here, in the run folder, for the screen viewer.
pub const CLIPBOARD_SOCKET: &str = "clipboard.sock";
/// QEMU's name for the socket chardev.
pub const CLIPBOARD_CHARDEV: &str = "clipboard";
/// The port's name in the guest (`/dev/virtio-ports/com.ruxn.guesthouse.clipboard`), matching the
/// Mac host's Linux guest clipboard port.
pub const CLIPBOARD_PORT_NAME: &str = "com.ruxn.guesthouse.clipboard";
const CLIPBOARD_SERIAL_DEVICE: &str = "clipboard-serial";
/// Dedicated PCI slot away from `plugin-serial` (`0x1c`), `agent-serial` (`0x1d`), the private
/// link's card (`0x1e`), and macOS's HDA (`0x1b`), so existing guest devices never move.
const CLIPBOARD_SERIAL_SLOT: &str = "0x1a";

impl VmPlan {
    /// Linux guests (managed Ubuntu and user-installed Linux/plain VMs).
    pub(crate) fn has_clipboard_port(&self) -> bool {
        matches!(self.boot, Boot::Ubuntu(_) | Boot::OwnLinux { .. } | Boot::Plain { .. })
    }

    pub(super) fn clipboard_port_arguments(&self) -> Vec<String> {
        if !self.has_clipboard_port() {
            return Vec::new();
        }
        words(&[
            "-device",
            &format!(
                "virtio-serial-pci,id={CLIPBOARD_SERIAL_DEVICE},bus=pcie.0,addr={CLIPBOARD_SERIAL_SLOT}"
            ),
            "-chardev",
            &self.listening_socket(CLIPBOARD_CHARDEV, CLIPBOARD_SOCKET),
            "-device",
            &format!(
                "virtserialport,bus={CLIPBOARD_SERIAL_DEVICE}.0,chardev={CLIPBOARD_CHARDEV},name={CLIPBOARD_PORT_NAME}"
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::UbuntuBoot;
    use std::path::PathBuf;

    fn arguments(machine: &Machine, boot: Boot) -> Vec<String> {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        VmPlan::new(&context, machine, boot, slots::first(), 0).qemu_arguments()
    }

    fn has_port(arguments: &[String]) -> bool {
        arguments.iter().any(|word| word.contains(CLIPBOARD_PORT_NAME))
    }

    #[test]
    fn linux_and_plain_guests_get_the_clipboard_port_and_windows_does_not() {
        let win = Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd");
        assert!(!has_port(&arguments(&win, Boot::Gpu)));

        let ubuntu = Machine { kind: Kind::Linux, ..win.clone() };
        let no_gpu = Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::from("/r/reason") });
        assert!(has_port(&arguments(&ubuntu, no_gpu)));

        let plain = Machine { kind: Kind::Plain, ..win };
        assert!(has_port(&arguments(&plain, Boot::Plain { iso: String::new() })));
    }

    #[test]
    fn the_clipboard_port_uses_its_own_slot_and_socket() {
        let ubuntu = Machine { kind: Kind::Linux, ..Machine::new("ubuntu", "Ubuntu", "/m/disk.qcow2", "") };
        let args =
            arguments(&ubuntu, Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::from("/r/reason") }));
        let devices: Vec<&String> =
            args.windows(2).filter(|pair| pair[0] == "-device").map(|pair| &pair[1]).collect();
        let at = format!("addr={CLIPBOARD_SERIAL_SLOT}");
        let in_slot: Vec<&&String> = devices.iter().filter(|d| d.contains(&at)).collect();
        assert_eq!(in_slot.len(), 1, "{in_slot:?}");
        assert!(in_slot[0].starts_with("virtio-serial-pci,"));
        let chardev = args.iter().find(|w| w.starts_with("socket,id=clipboard,")).unwrap();
        assert!(chardev.contains(&format!("/{CLIPBOARD_SOCKET},server=on,wait=off")), "{chardev}");
    }

    fn devices(arguments: &[String]) -> Vec<&str> {
        arguments.windows(2).filter(|pair| pair[0] == "-device").map(|pair| pair[1].as_str()).collect()
    }

    fn assert_distinct_pcie_slots(arguments: &[String]) {
        let mut used = std::collections::BTreeMap::new();
        for device in devices(arguments) {
            let mut bus = "pcie.0";
            let mut addr = None;
            for part in device.split(',') {
                if let Some(value) = part.strip_prefix("bus=") {
                    bus = value;
                } else if let Some(value) = part.strip_prefix("addr=") {
                    addr = Some(value.to_ascii_lowercase());
                }
            }
            if bus == "pcie.0"
                && let Some(slot) = addr
                && let Some(previous) = used.insert(slot.clone(), device)
            {
                panic!("PCI slot {slot} on pcie.0 used by both `{previous}` and `{device}`");
            }
        }
    }

    fn with_gpu() -> UbuntuBoot {
        UbuntuBoot::WithGpu {
            image: PathBuf::from("/images/driver.iso"),
            allow_list: PathBuf::from("/p/linux/allow.txt"),
            sensor_daemon: PathBuf::from("/q/nvfwd-sensord"),
            card: crate::linux::card::ForwardedCard {
                pci: "0000:01:00.0".into(),
                minor: 0,
                render_node: Some("renderD128".into()),
                memory_mib: Some(12288),
            },
        }
    }

    #[test]
    fn bridged_and_passt_linux_guests_do_not_collide_with_the_private_link_slot() {
        use crate::network::{Forward, Mode, Protocol};

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let base = Machine {
            kind: Kind::Plain,
            linux_gpu: true,
            clipboard: false,
            network_mode: Mode::Bridged,
            bridge: "br10".into(),
            virtio_net: true,
            mac: "52:54:00:59:51:e4".into(),
            ..Machine::new("cachyos", "CachyOS", "/m/disk.qcow2", "/m/vars.fd")
        };
        let with_forwards = Machine {
            forwards: vec![Forward::new(Protocol::Tcp, 2223, 22), Forward::new(Protocol::Udp, 7792, 7791)],
            ..base.clone()
        };
        let e1000e_bridged = Machine { virtio_net: false, ..base.clone() };
        let own_gpu = Boot::OwnLinux { iso: String::new(), gpu: with_gpu() };
        let own_no_gpu =
            Boot::OwnLinux { iso: String::new(), gpu: UbuntuBoot::NoGpu { reason_file: "/r/reason".into() } };
        let plain = Boot::Plain { iso: String::new() };

        for (machine, boot) in [
            (&base, own_gpu.clone()),
            (&with_forwards, own_gpu.clone()),
            (&base, own_no_gpu),
            (&base, plain.clone()),
            (&e1000e_bridged, plain.clone()),
        ] {
            let args = VmPlan::new(&context, machine, boot, slots::first(), 0).qemu_arguments();
            let list = devices(&args);
            assert!(list.contains(&"virtio-serial-pci,id=clipboard-serial,bus=pcie.0,addr=0x1a"), "{list:?}");
            assert!(
                list.iter()
                    .any(|d| d.starts_with("e1000e,netdev=link,") && d.ends_with(",bus=pcie.0,addr=0x1e")),
                "{list:?}"
            );
            assert_distinct_pcie_slots(&args);
        }

        let nat = Machine { network_mode: Mode::Nat, ..base };
        for boot in [own_gpu, plain] {
            let mut plan = VmPlan::new(&context, &nat, boot, slots::first(), 0);
            plan.network.passt = true;
            let args = plan.qemu_arguments();
            let list = devices(&args);
            assert!(list.contains(&"virtio-serial-pci,id=clipboard-serial,bus=pcie.0,addr=0x1a"), "{list:?}");
            assert!(
                list.iter()
                    .any(|d| d.starts_with("e1000e,netdev=link,") && d.ends_with(",bus=pcie.0,addr=0x1e")),
                "{list:?}"
            );
            assert_distinct_pcie_slots(&args);
        }
    }

    #[test]
    fn fixed_pci_slots_never_collide_with_plugins_or_windows() {
        use crate::network::Mode;
        use guesthouse_plugins_core::{MachinePlugins, folder_sha256};

        const MANIFEST: &str = "api = 1\nid = \"echo\"\nname = \"Echo\"\nversion = \"1.0.0\"\nrun = \"external\"\n\
            capabilities = [\"guest-port\"]\n\
            [[guest_port]]\nname = \"control\"\nkind = \"serial\"\n";

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        scratch.write("download/plugin.toml", MANIFEST);
        let entry = crate::plugins::install(&context, &scratch.path("download")).unwrap();
        let hash = folder_sha256(&entry.folder).unwrap();

        let attach_plugin = |machine: &Machine| {
            machine.save(&context).unwrap();
            let mut record = MachinePlugins::read(&machine.folder(&context));
            record.agree(&entry.manifest, &hash);
            record.write(&machine.folder(&context)).unwrap();
        };

        let linux = Machine {
            kind: Kind::Plain,
            linux_gpu: true,
            network_mode: Mode::Bridged,
            virtio_net: true,
            mac: "52:54:00:59:51:e4".into(),
            ..Machine::new("cachyos", "CachyOS", "/m/disk.qcow2", "/m/vars.fd")
        };
        attach_plugin(&linux);
        let linux_args = VmPlan::new(
            &context,
            &linux,
            Boot::OwnLinux { iso: String::new(), gpu: with_gpu() },
            slots::first(),
            0,
        )
        .qemu_arguments();
        let linux_devices = devices(&linux_args);
        assert!(linux_devices.contains(&"virtio-serial-pci,id=clipboard-serial,bus=pcie.0,addr=0x1a"));
        assert!(linux_devices.contains(&"virtio-serial-pci,id=plugin-serial,bus=pcie.0,addr=0x1c"));
        assert!(
            linux_devices.iter().any(|d| d.contains("netdev=link,") && d.ends_with(",bus=pcie.0,addr=0x1e"))
        );
        assert_distinct_pcie_slots(&linux_args);

        let ubuntu = Machine { kind: Kind::Linux, ..Machine::new("ubuntu", "Ubuntu", "/m/disk.qcow2", "") };
        attach_plugin(&ubuntu);
        let ubuntu_args = VmPlan::new(
            &context,
            &ubuntu,
            Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: "/r/reason".into() }),
            slots::first(),
            0,
        )
        .qemu_arguments();
        let ubuntu_devices = devices(&ubuntu_args);
        assert!(ubuntu_devices.contains(&"virtio-serial-pci,id=clipboard-serial,bus=pcie.0,addr=0x1a"));
        assert!(ubuntu_devices.contains(&"virtio-serial-pci,id=plugin-serial,bus=pcie.0,addr=0x1c"));
        assert_distinct_pcie_slots(&ubuntu_args);

        let win = Machine {
            network_mode: Mode::Bridged,
            mac: "52:54:00:aa:bb:cc".into(),
            ..Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd")
        };
        attach_plugin(&win);
        let win_args = VmPlan::new(&context, &win, Boot::Gpu, slots::first(), 0).qemu_arguments();
        let win_devices = devices(&win_args);
        assert!(win_devices.contains(&"virtio-serial-pci,id=plugin-serial,bus=pcie.0,addr=0x1c"));
        assert!(
            win_devices.iter().any(|d| d.contains("netdev=link,") && d.ends_with(",bus=pcie.0,addr=0x1e"))
        );
        assert_distinct_pcie_slots(&win_args);
    }
}
