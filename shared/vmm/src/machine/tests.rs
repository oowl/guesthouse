// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod cli;

use super::*;
use std::net::Ipv4Addr;

#[test]
fn extra_disk_bdf_starts_at_slot_6_and_skips_pvg_slot() {
    // Linux default Profil B slot 0x10.
    assert_eq!(extra_disk_bdf(0, 0x10).unwrap(), PciBdf::new(0, 6, 0));
    assert_eq!(extra_disk_bdf(9, 0x10).unwrap(), PciBdf::new(0, 0x0f, 0));
    assert_eq!(extra_disk_bdf(10, 0x10).unwrap(), PciBdf::new(0, 0x11, 0));
    assert_eq!(extra_disk_bdf(24, 0x10).unwrap(), PciBdf::new(0, 0x1f, 0));
    assert!(extra_disk_bdf(25, 0x10).is_err());

    // Windows default Profil B slot 0x06 -> first extra disk shifts to 00:07.0.
    assert_eq!(extra_disk_bdf(0, 0x06).unwrap(), PciBdf::new(0, 7, 0));
    assert_eq!(extra_disk_bdf(24, 0x06).unwrap(), PciBdf::new(0, 0x1f, 0));
    assert!(extra_disk_bdf(25, 0x06).is_err());
}

#[test]
fn pci_slot_plan_never_collides_with_any_pvg_slot_in_1_to_31() {
    use std::collections::HashSet;

    for pvg_slot in 1..=31u8 {
        let cfg = MachineConfig {
            code_path: PathBuf::from("/fw/code.fd"),
            vars_path: PathBuf::from("/vm/vars.fd"),
            disks: vec![
                DiskSpec::from_path(PathBuf::from("/vm/d0.img")),
                DiskSpec::from_path(PathBuf::from("/vm/d1.img")),
                DiskSpec::from_path(PathBuf::from("/vm/d2.img")),
            ],
            ram_swap_mb: 512,
            balloon: true,
            pvg_slot,
            ..MachineConfig::default()
        };
        let plan = PciSlotPlan::from_config(&cfg).unwrap();
        let mut seen = HashSet::new();
        seen.insert(0u8); // host bridge
        assert!(seen.insert(plan.pvg_slot), "pvg_slot {pvg_slot} collided with host bridge");
        for bdf in
            [plan.net_bdf, plan.primary_disk_bdf, plan.ram_swap_bdf, Some(plan.rng_bdf), plan.balloon_bdf]
                .into_iter()
                .flatten()
                .chain(plan.extra_disk_bdfs.iter().copied())
        {
            assert_ne!(bdf.dev, pvg_slot, "device {:?} collided with pvg_slot {pvg_slot}", bdf);
            assert!(seen.insert(bdf.dev), "duplicate PCI slot {:?} for pvg_slot {pvg_slot}", bdf);
        }
    }
}

#[test]
fn no_net_flag_omits_virtio_net_slot_and_rejects_kosm_net_conflict() {
    let base = [
        "--guest",
        "windows",
        "--run-dir",
        "/tmp/run",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--kosm-bus",
        "input+stream",
    ];

    // Default (no --no-net): attaches virtio-net-pci at 00:01.0.
    let CliParseOutcome::Run(cfg_default) = MachineConfig::parse_args(base).unwrap() else {
        panic!("expected Run");
    };
    assert!(!cfg_default.no_net);
    let plan_default = PciSlotPlan::from_config(&cfg_default).unwrap();
    assert_eq!(plan_default.net_bdf, Some(PciBdf::new(0, 1, 0)));

    // --no-net 1: omits 00:01.0 virtio-net-pci completely.
    let mut offline_args = base.to_vec();
    offline_args.extend(["--no-net", "1"]);
    let CliParseOutcome::Run(cfg_offline) = MachineConfig::parse_args(offline_args).unwrap() else {
        panic!("expected Run");
    };
    assert!(cfg_offline.no_net);
    let plan_offline = PciSlotPlan::from_config(&cfg_offline).unwrap();
    assert_eq!(plan_offline.net_bdf, None);

    // --no-net 1 combined with --kosm-bus containing 'net' is rejected cleanly.
    let conflict = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/run",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/fw/vars.fd",
        "--kosm-bus",
        "input+net",
        "--no-net",
        "1",
    ]);
    assert!(conflict.is_err());
}

#[test]
fn t_rundir_1_refuses_0755_run_dir_enforces_0600_sock_and_shm_cloexec() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::sync::Arc;

    use crate::control::ControlServer;
    use crate::layout::{RAM_BASE, host_page_size};
    use crate::mem::GuestMemory;
    use crate::traits::{AccelStats, BlockStats, VmControlTarget, VmStatus};

    // 1. Existing 0755 run_dir MUST be refused by both `validate_or_create_run_dir` and `Machine::run`.
    let base = tempfile::tempdir_in("/tmp").unwrap();
    let bad_dir = base.path().join("permissive-run");
    fs::create_dir(&bad_dir).unwrap();
    fs::set_permissions(&bad_dir, Permissions::from_mode(0o755)).unwrap();

    let err = validate_or_create_run_dir(&bad_dir).unwrap_err();
    assert!(err.contains("insecure permissions") && err.contains("0755"), "unexpected err: {err}");

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        let cfg = MachineConfig {
            run_dir: bad_dir.clone(),
            code_path: base.path().join("code.fd"),
            vars_path: base.path().join("vars.fd"),
            ..MachineConfig::default()
        };
        let run_err = Machine::run(cfg).unwrap_err();
        assert!(
            run_err.contains("insecure permissions") && run_err.contains("0755"),
            "Machine::run must refuse 0755 run_dir before touching hypervisor, got: {run_err}"
        );
    }

    // 2. Symlink run_dir MUST also be refused; missing run_dir is created 0700 and accepted.
    let good_dir = base.path().join("strict-run");
    validate_or_create_run_dir(&good_dir).unwrap();
    let good_mode = fs::symlink_metadata(&good_dir).unwrap().mode() & 0o777;
    assert_eq!(good_mode, 0o700, "newly created run_dir must be 0700");
    validate_or_create_run_dir(&good_dir).unwrap();

    let link_dir = base.path().join("link-run");
    symlink(&good_dir, &link_dir).unwrap();
    assert!(validate_or_create_run_dir(&link_dir).is_err(), "symlink run_dir must be refused");

    // 3. `vmm.sock` created inside run_dir has mode 0600.
    struct DummyTarget;
    impl VmControlTarget for DummyTarget {
        fn status(&self) -> VmStatus {
            VmStatus { running: true, paused: false, online_vcpus: 1, total_vcpus: 1, exit_reason: None }
        }
        fn stop(&self) -> Result<(), String> {
            Ok(())
        }
        fn cont(&self) -> Result<(), String> {
            Ok(())
        }
        fn powerdown(&self) -> Result<(), String> {
            Ok(())
        }
        fn reset(&self) -> Result<(), String> {
            Ok(())
        }
        fn quit(&self) {}
        fn send_key(&self, _qcode: &str) -> Result<(), String> {
            Ok(())
        }
        fn block_stats(&self) -> BlockStats {
            BlockStats::default()
        }
        fn audio_mixer(&self, _desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
            Ok((0, false))
        }
        fn accel_stats(&self) -> AccelStats {
            AccelStats::default()
        }
    }

    let sock_path = good_dir.join("vmm.sock");
    let mut srv = ControlServer::start(sock_path.clone(), Arc::new(DummyTarget)).unwrap();
    let sock_mode = fs::symlink_metadata(&sock_path).unwrap().mode() & 0o777;
    assert_eq!(sock_mode, 0o600, "vmm.sock must have 0600 permissions");
    srv.shutdown();

    // 4. POSIX SHM guest RAM FD has FD_CLOEXEC set.
    let mem = GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap();
    // SAFETY: `mem.as_raw_fd()` is a live open descriptor.
    let fd_flags = unsafe { libc::fcntl(mem.as_raw_fd(), libc::F_GETFD) };
    assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0, "SHM FD must have FD_CLOEXEC set");
}
