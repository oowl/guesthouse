//! The shared folder of a native machine, served where a guest finds it on QEMU too: over WebDAV at
//! [`share_address`](crate::agent::share_address), which the guest needs nothing of ours for.

use super::NativeHelperSpec;
use super::reach::GuestReach;
use crate::context::Context;
use crate::machine::Machine;
use crate::share::{Access, FOLDER_OPENS_WITHIN, SHARE_ADDRESS};
use crate::vm_args::{Boot, VmPlan};
use crate::vmm_backend::find_native_vmm_binaries;
use std::time::Duration;

/// Where the folder's server listens in the run folder, for the net helper alone.
const SHARE_SOCKET: &str = "share.sock";
const HTTP_PORT: u16 = 80;
/// What the folder's server is told the folder in.
const FOLDER_SETTING: &str = "SHARE";
/// The first Landlock with a right to connect to a unix socket. The net helper keeps to that one socket
/// with it, and in its jail refuses to have any without.
const SOCKET_RIGHT_ABI: u32 = 9;

const NO_JAIL: &str = "this PC's kernel is too old to jail the way to it (Landlock ABI 9)";

/// How long any helper may take to listen on its socket.
const HELPER_LISTENS_WITHIN: Duration = Duration::from_secs(5);

impl NativeHelperSpec {
    /// How long the helper is waited for. One that a folder is served beside only starts once that is open.
    pub(crate) fn ready_within(&self) -> Duration {
        let shares = self.env.iter().any(|(name, _)| name == FOLDER_SETTING);
        HELPER_LISTENS_WITHIN + if shares { FOLDER_OPENS_WITHIN } else { Duration::ZERO }
    }
}

/// Says why the net helper can't bring the guest to the folder, if it can't.
pub(super) fn problem(plan: &VmPlan, reach: &GuestReach, has_helper: bool, jailed: bool) -> Option<String> {
    plan.share.as_ref()?;
    unreachable(reach, has_helper, jailed, landlock_abi()).map(in_words)
}

fn in_words(why: &str) -> String {
    let unjailed = if why == NO_JAIL { "turn on Start without a jail (start-unjailed), " } else { "" };
    format!(
        "The native backend can't give this guest its shared folder: {why}. Turn the shared folder off, \
         {unjailed}or use the QEMU backend."
    )
}

/// The same for a machine that is to go to the native backend.
pub(crate) fn share_problem(context: &Context, machine: &Machine) -> Option<String> {
    let plan = VmPlan::new(context, machine, Boot::Plain { iso: String::new() }, context.slot, 0);
    let helper = find_native_vmm_binaries(&context.paths).is_some_and(|found| found.kosm_helper.is_some());
    problem(&plan, &GuestReach::of(&plan).ok()?, helper, !machine.start_without_jail)
}

fn unreachable(reach: &GuestReach, has_helper: bool, jailed: bool, abi: u32) -> Option<&'static str> {
    if !has_helper {
        return Some("guesthouse-kosm-helper was not found beside guesthouse-vmm");
    }
    match reach {
        // The helper's jail there has no way to connect to anything, which is what keeps the promise.
        GuestReach::HostOnly => Some("its network has no internet, which here leaves out the folder too"),
        GuestReach::Bridge => Some("it is on a bridge, where the folder has no address"),
        GuestReach::Anywhere | GuestReach::OnlyThrough { .. } => {
            (jailed && abi < SOCKET_RIGHT_ABI).then_some(NO_JAIL)
        }
    }
}

/// The tests are to say the same on every kernel.
fn landlock_abi() -> u32 {
    if cfg!(test) { SOCKET_RIGHT_ABI } else { guesthouse_jail::landlock::abi() }
}

/// Has the net helper bring the guest to the folder, and the folder's server run for as long as the
/// helper does. The helper is started by the server's program, which becomes it: see `bin/share.rs`.
pub(super) fn serve_beside(net: &mut NativeHelperSpec, plan: &VmPlan, jailed: bool) {
    let Some(folder) = &plan.share else { return };
    let socket = plan.run_folder.join(SHARE_SOCKET).display().to_string();
    net.args.extend(["--guestfwd".to_owned(), format!("{SHARE_ADDRESS}:{HTTP_PORT}:{socket}")]);
    if !jailed && landlock_abi() < SOCKET_RIGHT_ABI {
        // The user starts the machine without a jail, and the helper would insist on one it can't have.
        net.args.extend(["--require-sandbox".to_owned(), "0".to_owned()]);
    }
    let helper = std::mem::replace(&mut net.program, plan.share_program.clone());
    let before = ["--socket".to_owned(), socket, "--".to_owned(), helper.display().to_string()];
    net.args.splice(..0, before);
    // Out of the command line, which other users of the PC can read.
    let access = if plan.share_read_only { Access::ReadOnly } else { Access::ReadWrite };
    net.env.extend([
        (FOLDER_SETTING.to_owned(), folder.clone()),
        ("SHARE_KEY".to_owned(), plan.share_key.clone()),
        ("SHARE_ACCESS".to_owned(), access.word().to_owned()),
    ]);
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fake_binaries, flag_value};
    use super::super::{NativeHelperKind, NativeVmmLaunchPlan};
    use super::*;
    use crate::machine::Kind;
    use crate::network::Mode;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn a_kernel_too_old_for_the_jail_leaves_a_way_without_one_and_a_network_without_the_folder_does_not() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine { share: "/home/me/shared".into(), ..Machine::new("m", "M", "/d.raw", "/v") };
        let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
        assert_eq!(unreachable(&GuestReach::Anywhere, true, true, SOCKET_RIGHT_ABI - 1), Some(NO_JAIL));
        assert_eq!(unreachable(&GuestReach::Anywhere, true, false, SOCKET_RIGHT_ABI - 1), None);
        let said = in_words(NO_JAIL);
        assert!(said.contains("start-unjailed") && said.contains("QEMU"), "{said}");
        assert!(!problem(&plan, &GuestReach::Bridge, true, true).unwrap().contains("start-unjailed"));
    }

    #[test]
    fn the_folder_is_served_where_a_guest_on_qemu_finds_it_and_its_key_is_in_no_command_line() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        for read_only in [false, true] {
            let machine = Machine {
                kind: Kind::Plain,
                sound: false,
                share: "/home/me/shared".into(),
                share_read_only: read_only,
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            std::fs::create_dir_all(machine.folder(&context)).unwrap();
            let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
            let native = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap();
            let net = native.helpers.iter().find(|helper| helper.kind == NativeHelperKind::Net).unwrap();
            let socket = plan.run_folder.join("share.sock").display().to_string();
            assert_eq!(net.program, plan.share_program);
            for helper in &native.helpers {
                let opens_first = helper.kind == NativeHelperKind::Net;
                assert_eq!(helper.ready_within() > FOLDER_OPENS_WITHIN, opens_first, "{:?}", helper.kind);
            }
            let helper = bins.kosm_helper.as_ref().unwrap().display().to_string();
            assert_eq!(net.args[..5], ["--socket", &socket, "--", &helper, "net-helper"]);
            assert_eq!(
                flag_value(&net.args, "--guestfwd").map(str::to_owned),
                Some(format!("10.0.2.4:80:{socket}"))
            );
            let env =
                |name: &str| net.env.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
            assert_eq!(env("SHARE"), Some("/home/me/shared"));
            assert_eq!(env("SHARE_ACCESS"), Some(if read_only { "read-only" } else { "read-write" }));
            let key = env("SHARE_KEY").unwrap();
            assert!(!key.is_empty() && crate::agent::share_address(key).starts_with("http://10.0.2.4/"));
            let said = native.helpers.iter().flat_map(|helper| &helper.args).chain(&native.args);
            assert!(said.into_iter().all(|word| !word.contains(key)));
        }
    }

    #[test]
    fn a_guest_that_can_not_reach_its_folder_is_not_started_with_an_address_nobody_serves() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        for mode in [Mode::None, Mode::Bridged] {
            let machine = Machine {
                kind: Kind::Plain,
                sound: false,
                network_mode: mode,
                share: "/home/me/shared".into(),
                ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd")
            };
            let start = |machine: &Machine, boot| {
                let plan = VmPlan::new(&context, machine, boot, slots::first(), 0);
                NativeVmmLaunchPlan::build(&plan, machine, &bins)
            };
            let plain = || Boot::Plain { iso: String::new() };
            let refused = start(&machine, plain()).unwrap_err();
            assert!(refused.0.contains("shared folder") && refused.0.contains("QEMU"), "{refused}");
            start(&Machine { share: String::new(), ..machine.clone() }, plain()).unwrap();
            // Its agent says so itself once Windows is up, and the machine is of use without.
            let windows = start(&Machine { kind: Kind::Windows, ..machine }, Boot::Gpu).unwrap();
            assert!(windows.helpers.iter().all(|helper| flag_value(&helper.args, "--guestfwd").is_none()));
        }
    }

    #[test]
    fn a_jailed_helper_needs_a_kernel_that_can_hold_it_to_one_socket() {
        let anywhere = GuestReach::Anywhere;
        assert_eq!(unreachable(&anywhere, true, true, 9), None);
        assert!(unreachable(&anywhere, true, true, 8).unwrap().contains("kernel"));
        assert_eq!(unreachable(&anywhere, true, false, 0), None, "it is not jailed");
        assert!(unreachable(&anywhere, false, false, 9).is_some());
    }
}
