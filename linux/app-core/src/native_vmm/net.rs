//! Which network card a native machine's guest gets. It's one card for each connection, never one of each
//! make: a second card would only be a second address on the same network, or one with no driver that
//! Windows keeps asking about.

use super::{NativeForward, bool01, effective_mac};
use crate::machine::{Kind, Machine};
use crate::network::CONTROL_MAC;
use crate::vm_args::VmPlan;
use std::path::PathBuf;

/// The make of a guest's network cards. Both go through the same net helper, so a guest may reach the
/// same with either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Card {
    /// virtio's, which every Linux has a driver for, and a Windows that QEMU moved to it.
    Virtio,
    /// Our own on the Kosm-Bus, for a guest with our driver.
    KosmNet,
}

const KOSM_NET_QUEUES: u16 = 2;
const KOSM_NET_MTU: u16 = 32_768;
/// A bridge's, and what a guest takes a virtio card for that names none.
const USUAL_MTU: u16 = 1500;

impl Card {
    /// A Windows machine's `virtio_net` says that its Windows has the driver. A plain machine's says which
    /// card QEMU gives it, and the other one there is Intel's, which `guesthouse-vmm` hasn't got.
    pub(super) fn of(machine: &Machine, has_helper: bool) -> Self {
        let no_driver = machine.kind == Kind::Windows && !machine.virtio_net;
        // A virtio card has no network without the helper. Kosm-Net has one in `guesthouse-vmm` itself, for
        // a machine started without a jail.
        if no_driver || !has_helper { Self::KosmNet } else { Self::Virtio }
    }

    /// The queue pairs and the MTU.
    pub(super) fn shape(self, bridged: bool) -> (u16, u16) {
        match self {
            Self::KosmNet if !bridged => (KOSM_NET_QUEUES, KOSM_NET_MTU),
            Self::KosmNet | Self::Virtio => (1, USUAL_MTU),
        }
    }
}

/// The network's words for `guesthouse-vmm`.
pub(super) fn arguments(
    plan: &VmPlan,
    card: Card,
    is_bridged: bool,
    forwards: &[NativeForward],
    net_sock: &Option<PathBuf>,
    link_sock: &Option<PathBuf>,
) -> Vec<(&'static str, String)> {
    let (queues, mtu) = card.shape(is_bridged);
    let mut words = vec![("--mac", effective_mac(plan).to_owned())];
    // Beside a bridge they're the private link's.
    for fwd in forwards.iter().filter(|_| !is_bridged) {
        words.push(("--hostfwd", format!("{}:{}:{}", fwd.protocol.word(), fwd.host_port, fwd.guest_port)));
    }
    words.push(("--mtu", mtu.to_string()));
    if let Some(sock) = net_sock {
        words.push(("--net-helper-sock", sock.display().to_string()));
    }
    // The private link is a card of its own, as with QEMU, and of the first one's make.
    if let Some(sock) = link_sock {
        words.push(("--link-net-helper-sock", sock.display().to_string()));
        words.push(("--link-net-mac", CONTROL_MAC.to_owned()));
    }
    if card == Card::KosmNet {
        words.push(("--net-queues", queues.to_string()));
    }
    words.push(("--net-host-loopback", bool01(false)));
    words
}

/// Why this machine would have no network on the native backend, if it wouldn't. Windows brings a driver
/// for neither card, and without its network the start would wait for an agent it can't reach.
pub(crate) fn card_problem(machine: &Machine) -> Option<String> {
    if machine.kind != Kind::Windows || machine.virtio_net {
        return None;
    }
    let fix = if machine.installing {
        "Install Windows on the QEMU backend"
    } else {
        "Start this machine on the QEMU backend, which moves it to the virtio network card"
    };
    Some(format!(
        "Windows has no driver for a network card of the native backend. {fix}, and then switch back."
    ))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fake_binaries, flag_value, flag_values};
    use super::super::{NativeHelperKind, NativeVmmLaunchPlan};
    use super::*;
    use crate::network::Mode;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::{Boot, UbuntuBoot};

    fn machine(kind: Kind, virtio_net: bool) -> Machine {
        Machine { kind, virtio_net, sound: false, ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd") }
    }

    #[test]
    fn a_guest_gets_the_card_it_has_a_driver_for_and_only_that_one() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let plain = || Boot::Plain { iso: String::new() };
        let ubuntu = || Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: "/r/reason".into() });
        for (machine, boot, virtio) in [
            (machine(Kind::Windows, true), Boot::Gpu, true),
            (machine(Kind::Windows, false), Boot::Gpu, false),
            (machine(Kind::Linux, false), ubuntu(), true),
            (machine(Kind::Plain, true), plain(), true),
            (machine(Kind::Plain, false), plain(), true),
        ] {
            for mode in [Mode::Nat, Mode::None, Mode::Bridged] {
                let machine = Machine { network_mode: mode, ..machine.clone() };
                let plan = VmPlan::new(&context, &machine, boot.clone(), slots::first(), 0);
                let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
                let bus = flag_value(&native.args, "--kosm-bus").unwrap();
                let bridged = plan.network.mode == Mode::Bridged;
                let what = format!("{:?} {mode:?}", machine.kind);
                assert_eq!(bus.split('+').any(|service| service == "net"), !virtio, "{what}");
                assert_eq!(flag_value(&native.args, "--no-net"), None);
                assert_eq!(flag_value(&native.args, "--mac"), Some(effective_mac(&plan)));
                assert_eq!(flag_value(&native.args, "--link-net-mac").is_some(), bridged, "{what}");

                // Each card has a helper that expects a card of its shape.
                let mtu = flag_value(&native.args, "--mtu").unwrap();
                assert_eq!(mtu == "1500", virtio || bridged, "{what}");
                for helper in &native.helpers {
                    let link = bridged && helper.kind == NativeHelperKind::Net;
                    if matches!(helper.kind, NativeHelperKind::Net | NativeHelperKind::Bridge) {
                        let queues = if virtio || !(link || !bridged) { "1" } else { "2" };
                        assert_eq!(flag_value(&helper.args, "--queues"), Some(queues), "{what}");
                    }
                }
                let sockets = [
                    flag_values(&native.args, "--net-helper-sock"),
                    flag_values(&native.args, "--link-net-helper-sock"),
                ];
                assert_eq!(sockets.concat().len(), 1 + usize::from(bridged), "{what}");
            }
        }
    }

    #[test]
    fn a_windows_with_no_driver_is_told_so_before_it_starts() {
        assert_eq!(card_problem(&machine(Kind::Windows, true)), None);
        assert_eq!(card_problem(&machine(Kind::Plain, false)), None);
        assert_eq!(card_problem(&machine(Kind::Linux, false)), None);
        let windows = machine(Kind::Windows, false);
        assert!(card_problem(&windows).unwrap().contains("moves it to the virtio"));
        let new = Machine { installing: true, ..windows };
        assert!(card_problem(&new).unwrap().contains("Install Windows on the QEMU"));
    }

    /// The card's network is the helper's, so without one it would be a card with a dead end.
    #[test]
    fn no_virtio_card_is_given_without_the_helper() {
        for kind in [Kind::Plain, Kind::Linux, Kind::Windows] {
            assert_eq!(Card::of(&machine(kind, true), false), Card::KosmNet);
        }
    }
}
