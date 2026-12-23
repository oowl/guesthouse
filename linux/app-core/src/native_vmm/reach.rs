//! How far a native machine's guest may go, and the net helpers that see to it.

use super::{
    BRIDGE_HELPER_SOCKET, Card, NET_HELPER_SOCKET, NativeForward, NativeHelperKind, NativeHelperSpec, bool01,
    effective_mac,
};
use crate::failure::{Failure, Result};
use crate::network::{self, CONTROL_MAC, DEFAULT_BRIDGE, Mode};
use crate::only_through;
use crate::vm_args::VmPlan;
use std::net::IpAddr;
use std::path::Path;

/// How far the traffic the guest starts may go, from the machine's network settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GuestReach {
    /// The NAT, by whatever route the host has.
    Anywhere,
    /// The NAT through one interface, with the names asked of a server there.
    OnlyThrough { interface: String, ipv6: bool, dns: IpAddr },
    /// No internet: the guest answers the host's forwards and that's all.
    HostOnly,
    /// The host's bridge, and beside it a private link that's as [`Self::HostOnly`].
    Bridge,
}

impl GuestReach {
    pub(super) fn of(plan: &VmPlan) -> Result<Self> {
        let through = match (plan.network.mode, &plan.network.only_through) {
            (Mode::Nat, None) => return Ok(Self::Anywhere),
            (Mode::Nat, Some(through)) => through,
            // The setting is a NAT's, and `VmPlan::new` reads it for no other.
            (Mode::None, _) => return Ok(Self::HostOnly),
            (Mode::Bridged, _) => return Ok(Self::Bridge),
        };
        // The host's own resolver would ask by the normal route, so it's never put in its place.
        let resolver = plan.network.resolver.as_deref().unwrap_or_default().trim();
        let Ok(dns) = resolver.parse::<IpAddr>() else {
            return Err(Failure(format!(
                "No DNS server can be found that works through {}. {}",
                through.interface,
                only_through::NO_DNS_HELP
            )));
        };
        Ok(Self::OnlyThrough { interface: through.interface.clone(), ipv6: through.ipv6, dns })
    }

    /// The setting, for a sentence that says it can't be kept.
    pub(super) fn setting(&self) -> String {
        match self {
            Self::Anywhere => "NAT".to_owned(),
            Self::OnlyThrough { interface, .. } => format!("{interface} as the only way out"),
            Self::HostOnly => "no internet".to_owned(),
            Self::Bridge => "the bridge".to_owned(),
        }
    }
}

fn net_helper_spec(
    kind: NativeHelperKind,
    helper_bin: &Path,
    run_dir: &Path,
    socket_name: &str,
    card: (&str, u16, u16),
    more: Vec<String>,
) -> NativeHelperSpec {
    let socket = run_dir.join(socket_name);
    let (mac, queues, mtu) = card;
    let mut args = vec![
        kind.subcommand().to_owned(),
        "--detached".to_owned(),
        "--socket".to_owned(),
        socket.display().to_string(),
        "--mac".to_owned(),
        mac.to_owned(),
        "--queues".to_owned(),
        queues.to_string(),
        "--mtu".to_owned(),
        mtu.to_string(),
        "--host-loopback".to_owned(),
        "0".to_owned(),
    ];
    args.extend(more);
    NativeHelperSpec {
        kind,
        program: helper_bin.to_path_buf(),
        args,
        env: Vec::new(),
        socket,
        log_file: run_dir.join(kind.log_name()),
        cache_dir: None,
    }
}

/// The helper with the host's forwards. It's the guest's NAT, or on a bridge or with no internet
/// the private link, which lets the guest reach nothing by itself.
pub(super) fn build_net_helper(
    helper_bin: &Path,
    run_dir: &Path,
    plan: &VmPlan,
    reach: &GuestReach,
    card: Card,
    forwards: &[NativeForward],
) -> NativeHelperSpec {
    let mut more = Vec::new();
    match reach {
        GuestReach::Anywhere => {}
        GuestReach::OnlyThrough { interface, ipv6, dns } => {
            for (flag, value) in
                [("--only-through", interface.clone()), ("--dns", dns.to_string()), ("--ipv6", bool01(*ipv6))]
            {
                more.extend([flag.to_owned(), value]);
            }
        }
        GuestReach::HostOnly | GuestReach::Bridge => more.extend(["--restrict".to_owned(), "1".to_owned()]),
    }
    for fwd in forwards {
        more.push("--hostfwd".to_owned());
        more.push(format!("{}:{}:{}", fwd.protocol.word(), fwd.host_port, fwd.guest_port));
    }
    let mac = if *reach == GuestReach::Bridge { CONTROL_MAC } else { effective_mac(plan) };
    let (queues, mtu) = card.shape(false);
    let card = (mac, queues, mtu);
    net_helper_spec(NativeHelperKind::Net, helper_bin, run_dir, NET_HELPER_SOCKET, card, more)
}

pub(super) fn build_bridge_helper(
    helper_bin: &Path,
    run_dir: &Path,
    plan: &VmPlan,
    card: Card,
) -> NativeHelperSpec {
    let bridge = if plan.network.bridge.is_empty() { DEFAULT_BRIDGE } else { &plan.network.bridge };
    let more = ["--bridge", bridge, "--bridge-helper", network::bridge_helper()].map(str::to_owned).to_vec();
    let (queues, mtu) = card.shape(true);
    let card = (effective_mac(plan), queues, mtu);
    net_helper_spec(NativeHelperKind::Bridge, helper_bin, run_dir, BRIDGE_HELPER_SOCKET, card, more)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fake_binaries, flag_value, flag_values};
    use super::super::{KOSM_NET_PID_FILE, NativeVmmLaunchPlan};
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::network::{Forward, GUEST_AGENT_PORT, Protocol};
    use crate::only_through::OnlyThrough;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::Boot;

    /// The forwards a helper is given, as its words.
    fn helper_forwards(spec: &NativeHelperSpec) -> Vec<String> {
        flag_values(&spec.args, "--hostfwd").into_iter().map(str::to_owned).collect()
    }

    fn forward_words(native: &NativeVmmLaunchPlan) -> Vec<String> {
        native
            .forwards
            .iter()
            .map(|fwd| format!("{}:{}:{}", fwd.protocol.word(), fwd.host_port, fwd.guest_port))
            .collect()
    }

    #[test]
    fn a_bridged_windows_guest_has_a_private_link_beside_the_bridge() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let machine = Machine {
            kind: Kind::Windows,
            sound: false,
            network_mode: Mode::Bridged,
            bridge: "br10".into(),
            mac: "52:54:00:11:22:33".into(),
            forwards: vec![Forward::new(Protocol::Tcp, 2222, 22)],
            ..Machine::new("win-net", "Win Net", "/vm/win.raw", "/vm/vars.fd")
        };
        let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
        let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
        let find = |kind| native.helpers.iter().find(|spec| spec.kind == kind).unwrap();

        // The first card is on the bridge with the machine's own address, and knows of no forward.
        let bridge = find(NativeHelperKind::Bridge);
        assert_eq!(flag_value(&bridge.args, "--bridge"), Some("br10"));
        assert_eq!(flag_value(&bridge.args, "--mac"), Some("52:54:00:11:22:33"));
        assert!(helper_forwards(bridge).is_empty());
        assert_eq!(flag_value(&native.args, "--mac"), Some("52:54:00:11:22:33"));
        assert_eq!(flag_value(&native.args, "--net-helper-sock"), bridge.socket.to_str());

        // The second has QEMU's address for it, every forward, and nothing but those.
        let link = find(NativeHelperKind::Net);
        assert_eq!(flag_value(&link.args, "--restrict"), Some("1"));
        assert_eq!(flag_value(&link.args, "--bridge"), None);
        assert_eq!(flag_value(&link.args, "--mac"), Some(CONTROL_MAC));
        assert_eq!(flag_value(&native.args, "--link-net-mac"), Some(CONTROL_MAC));
        assert_eq!(flag_value(&native.args, "--link-net-helper-sock"), link.socket.to_str());
        assert_eq!(helper_forwards(link), forward_words(&native));
        assert!(native.forwards.iter().any(|fwd| fwd.host_port == 2222 && fwd.guest_port == 22));
        assert!(native.forwards.iter().any(|fwd| fwd.guest_port == GUEST_AGENT_PORT));

        // The app knows the process that has the agent's port by this socket and note.
        assert_eq!(link.socket, plan.run_folder.join(NET_HELPER_SOCKET));
        assert_eq!(link.kind.pid_file_name(), KOSM_NET_PID_FILE);
        assert_ne!(bridge.socket, link.socket);
        assert_ne!(bridge.log_file, link.log_file);
        assert_ne!(bridge.kind.pid_file_name(), link.kind.pid_file_name());
        assert!(native.require_sandbox);
    }

    #[test]
    fn a_windows_guest_with_no_internet_still_has_its_forwards_on_one_card() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let machine = Machine {
            kind: Kind::Windows,
            sound: false,
            network_mode: Mode::None,
            ..Machine::new("win-none", "Win None", "/vm/win.raw", "/vm/vars.fd")
        };
        let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
        let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
        let nets: Vec<_> =
            native.helpers.iter().filter(|spec| spec.kind.subcommand() == "net-helper").collect();
        let [net] = nets[..] else { panic!("one net helper: {nets:?}") };
        assert_eq!(flag_value(&net.args, "--restrict"), Some("1"));
        assert_eq!(flag_value(&net.args, "--mac"), Some(effective_mac(&plan)));
        assert_eq!(helper_forwards(net), forward_words(&native));
        assert!(native.forwards.iter().any(|fwd| fwd.guest_port == GUEST_AGENT_PORT));
        assert_eq!(flag_value(&native.args, "--net-helper-sock"), net.socket.to_str());
        assert_eq!(flag_value(&native.args, "--link-net-helper-sock"), None);
    }

    #[test]
    fn a_machine_held_to_an_interface_tells_the_helper_and_nobody_else_gets_a_route() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let machine = Machine { sound: false, ..Machine::new("vpn", "VPN", "/vm/win.raw", "/vm/vars.fd") };
        let mut plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
        plan.network.resolver = Some("10.64.0.1".into());
        for ipv6 in [false, true] {
            plan.network.only_through = Some(OnlyThrough { interface: "wg0".into(), ipv6 });
            let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
            let net = native.helpers.iter().find(|spec| spec.kind == NativeHelperKind::Net).unwrap();
            assert_eq!(flag_value(&net.args, "--only-through"), Some("wg0"));
            assert_eq!(flag_value(&net.args, "--dns"), Some("10.64.0.1"));
            assert_eq!(flag_value(&net.args, "--ipv6"), Some(if ipv6 { "1" } else { "0" }));
            assert_eq!(flag_value(&net.args, "--host-loopback"), Some("0"));
            assert_eq!(flag_value(&net.args, "--restrict"), None);
            assert_eq!(helper_forwards(net), forward_words(&native));
            // The VMM has the helper for all of its network, and none of its own.
            assert_eq!(flag_value(&native.args, "--net-helper-sock"), net.socket.to_str());
            assert_eq!(flag_value(&native.args, "--link-net-helper-sock"), None);
        }

        // A plain NAT is told of neither.
        plan.network.only_through = None;
        let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
        for flag in ["--only-through", "--restrict", "--dns", "--ipv6"] {
            assert_eq!(flag_value(&native.helpers[0].args, flag), None, "{flag}");
        }
    }
}
