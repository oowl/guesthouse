//! Where a native machine's serial port goes: a socket to talk to it, and the file the app reads what the
//! guest says from, which is the same one as with QEMU.

use crate::run_files::{GUEST_SERIAL, INSTALL_SERIAL};
use crate::vm_args::{Boot, VmPlan};
use std::path::PathBuf;

/// The machine's serial log. `guesthouse-vmm` empties it before the guest starts and holds it to a size.
pub(super) fn serial_log(plan: &VmPlan) -> PathBuf {
    let installs_ubuntu = matches!(plan.boot, Boot::UbuntuInstall(_));
    plan.run_folder.join(if installs_ubuntu { INSTALL_SERIAL } else { GUEST_SERIAL })
}

#[cfg(test)]
mod tests {
    use super::super::NativeVmmLaunchPlan;
    use super::super::tests::{fake_binaries, flag_value};
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::{UbuntuBoot, UbuntuInstall};

    /// A start on an AMD card waits for a line in this file, and an install's end is read from its own.
    #[test]
    fn a_native_guest_says_its_words_where_qemus_does() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let bins = fake_binaries(&scratch);
        let install = Boot::UbuntuInstall(UbuntuInstall {
            kernel: "/vm/linux".into(),
            initrd: "/vm/initrd".into(),
            iso: "/vm/ubuntu.iso".into(),
            seed: "/vm/seed.iso".into(),
        });
        let boots = [
            (Kind::Plain, Boot::Plain { iso: String::new() }),
            (Kind::Windows, Boot::Gpu),
            (Kind::Linux, Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::new() })),
            (Kind::Linux, install),
        ];
        for (kind, boot) in boots {
            let machine =
                Machine { kind, sound: false, ..Machine::new("m", "M", "/vm/disk.raw", "/vm/vars.fd") };
            let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
            let args = NativeVmmLaunchPlan::build(&plan, &machine, &bins).unwrap().args;
            let log = flag_value(&args, "--console-log").map(PathBuf::from);
            assert_eq!(log, plan.serial_log(), "{:?}", machine.kind);
            assert!(flag_value(&args, "--serial-sock").is_some());
        }
    }
}
