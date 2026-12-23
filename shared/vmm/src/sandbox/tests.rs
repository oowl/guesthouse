// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
#[cfg(target_os = "macos")]
use std::ffi::c_char;
#[cfg(target_os = "macos")]
use std::fs;
use std::fs::File;
#[cfg(target_os = "macos")]
use std::io::ErrorKind;
#[cfg(target_os = "macos")]
use std::net::{TcpListener, TcpStream};
#[cfg(target_os = "macos")]
use std::process::Command;

#[cfg(target_os = "macos")]
const SUBPROC_ENV: &str = "GH_VMM_SANDBOX_SUBPROC";
#[cfg(target_os = "macos")]
const SUBPROC_DIR_ENV: &str = "GH_VMM_SANDBOX_DIR";

fn offline_cfg() -> MachineConfig {
    MachineConfig { no_net: true, ..MachineConfig::default() }
}

#[test]
fn eligibility_matrix_blocks_only_in_process_privileged_subsystems() {
    // On macOS, default config has in-process virtio-net NAT active; on Linux, `guesthouse-vmm`
    // never creates an in-process virtio-net device so default config is immediately eligible.
    #[cfg(not(target_os = "linux"))]
    assert_eq!(
        check_strict_eligibility(&MachineConfig::default(), false),
        Err(vec!["in-process network NAT"])
    );
    #[cfg(target_os = "linux")]
    assert_eq!(check_strict_eligibility(&MachineConfig::default(), false), Ok(()));

    // Offline VM without Kosm-Bus is immediately eligible.
    assert_eq!(check_strict_eligibility(&offline_cfg(), false), Ok(()));

    // Offline VM with input + stream Kosm-Bus services is eligible.
    let mut cfg = offline_cfg();
    cfg.kosm_bus = Some("input+stream".to_string());
    assert_eq!(check_strict_eligibility(&cfg, false), Ok(()));

    // Offline VM with in-process FS is blocked unless backed by FsdSupervisor.
    cfg.kosm_bus = Some("input+fs".to_string());
    assert_eq!(check_strict_eligibility(&cfg, false), Err(vec!["in-process fsd spawner/FSEvents"]));
    assert_eq!(check_strict_eligibility(&cfg, true), Ok(()));

    // Offline VM with in-process CoreAudio is blocked.
    cfg.kosm_bus = Some("input+audio".to_string());
    assert_eq!(check_strict_eligibility(&cfg, true), Err(vec!["in-process CoreAudio"]));

    // All three blockers active simultaneously.
    let full = MachineConfig { kosm_bus: Some("input+fs+net+audio".to_string()), ..MachineConfig::default() };
    assert_eq!(
        check_strict_eligibility(&full, false),
        Err(vec!["in-process network NAT", "in-process CoreAudio", "in-process fsd spawner/FSEvents"])
    );
    assert_eq!(
        check_strict_eligibility(&full, true),
        Err(vec!["in-process network NAT", "in-process CoreAudio"])
    );

    // Even an unvalidated config with no_net=true + kosm-net fails closed.
    let mut mis = offline_cfg();
    mis.kosm_bus = Some("net".to_string());
    assert_eq!(check_strict_eligibility(&mis, true), Err(vec!["in-process network NAT"]));
}

#[cfg(target_os = "linux")]
#[test]
fn default_linux_config_is_eligible_for_strict_confinement() {
    let cfg = MachineConfig::default();
    assert!(!cfg.no_net);
    assert!(cfg.kosm_bus.is_none());
    assert_eq!(check_strict_eligibility(&cfg, false), Ok(()));
    assert_eq!(check_strict_eligibility_with_helpers(&cfg, HelperIsolation::default()), Ok(()));
}

#[test]
fn enter_strict_if_eligible_defers_when_blockers_present() {
    #[cfg(not(target_os = "linux"))]
    let cfg = MachineConfig::default();
    #[cfg(target_os = "linux")]
    let cfg = MachineConfig { kosm_bus: Some("net".to_string()), ..MachineConfig::default() };
    let status = enter_strict_if_eligible(&cfg, false, &[]).expect("deferred must not fail");
    assert_eq!(status, SandboxStatus::Deferred { reasons: vec!["in-process network NAT"] });
}

#[test]
fn full_split_helper_isolation_enables_online_fedora_desktop_strict_eligibility() {
    let full_online = MachineConfig {
        no_net: false,
        kosm_bus: Some("input+stream+fs+net+audio".to_string()),
        ..MachineConfig::default()
    };
    let all_helpers =
        HelperIsolation { has_fs_supervisor: true, has_audio_helper: true, has_net_helper: true };

    // Full online Fedora desktop config is eligible once all three helpers are isolated.
    assert_eq!(check_strict_eligibility_with_helpers(&full_online, all_helpers), Ok(()));

    // Missing any single helper reports that exact blocker.
    assert_eq!(
        check_strict_eligibility_with_helpers(
            &full_online,
            HelperIsolation { has_net_helper: false, ..all_helpers },
        ),
        Err(vec!["in-process network NAT"])
    );
    assert_eq!(
        check_strict_eligibility_with_helpers(
            &full_online,
            HelperIsolation { has_audio_helper: false, ..all_helpers },
        ),
        Err(vec!["in-process CoreAudio"])
    );
    assert_eq!(
        check_strict_eligibility_with_helpers(
            &full_online,
            HelperIsolation { has_fs_supervisor: false, ..all_helpers },
        ),
        Err(vec!["in-process fsd spawner/FSEvents"])
    );
    assert_eq!(
        check_strict_eligibility_with_helpers(&full_online, HelperIsolation::default()),
        Err(vec!["in-process network NAT", "in-process CoreAudio", "in-process fsd spawner/FSEvents"])
    );

    // `virtio-net-pci` (no_net=false, no `net` in kosm_bus) is eligible once backed by
    // `NetHelper` (`has_net_helper = true`). On macOS it is blocked when `has_net_helper = false`;
    // on Linux there is no in-process `virtio-net` NAT so it stays eligible.
    let virtio_net = MachineConfig {
        no_net: false,
        kosm_bus: Some("input+stream+fs+audio".to_string()),
        ..MachineConfig::default()
    };
    assert_eq!(check_strict_eligibility_with_helpers(&virtio_net, all_helpers), Ok(()));
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(
            check_strict_eligibility_with_helpers(
                &virtio_net,
                HelperIsolation { has_net_helper: false, ..all_helpers },
            ),
            Err(vec!["in-process network NAT"])
        );
        let virtio_status = enter_strict_if_eligible_with_helpers(
            &virtio_net,
            HelperIsolation { has_net_helper: false, ..all_helpers },
            &[],
        )
        .expect("deferred virtio-net without require_sandbox must not fail");
        assert_eq!(virtio_status, SandboxStatus::Deferred { reasons: vec!["in-process network NAT"] });
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            check_strict_eligibility_with_helpers(
                &virtio_net,
                HelperIsolation { has_net_helper: false, ..all_helpers },
            ),
            Ok(())
        );
    }
}

#[test]
fn require_sandbox_refuses_deferred_and_release_disabled_and_formats_reports() {
    let mut cfg = MachineConfig {
        no_net: false,
        kosm_bus: Some("input+net+audio".to_string()),
        require_sandbox: true,
        ..MachineConfig::default()
    };
    let err = enter_strict_if_eligible_with_helpers(&cfg, HelperIsolation::default(), &[])
        .expect_err("--require-sandbox 1 must refuse deferred config");
    assert!(err.contains("in-process network NAT"), "missing net reason: {err}");
    assert!(err.contains("in-process CoreAudio"), "missing audio reason: {err}");

    // With net_helper present, only CoreAudio remains and must still fail startup.
    let err_audio = enter_strict_if_eligible_with_helpers(
        &cfg,
        HelperIsolation { has_net_helper: true, has_audio_helper: false, has_fs_supervisor: false },
        &[],
    )
    .expect_err("remaining audio blocker must fail startup");
    assert!(!err_audio.contains("network"), "net helper should clear net blocker: {err_audio}");
    assert!(err_audio.contains("in-process CoreAudio"), "missing audio reason: {err_audio}");

    // Release builds must refuse DisabledByEnv when require_sandbox is true; debug allows it.
    assert!(enforce_require_sandbox_inner(true, false, SandboxStatus::DisabledByEnv).is_err());
    assert_eq!(
        enforce_require_sandbox_inner(true, true, SandboxStatus::DisabledByEnv),
        Ok(SandboxStatus::DisabledByEnv)
    );
    assert_eq!(
        enforce_require_sandbox_inner(true, false, SandboxStatus::Applied { unlink_rules: 3 }),
        Ok(SandboxStatus::Applied { unlink_rules: 3 })
    );

    // Verify SandboxReport mapping and startup stderr log lines.
    let rep_applied = SandboxReport::from_status(&SandboxStatus::Applied { unlink_rules: 2 });
    assert_eq!(rep_applied, SandboxReport { state: "applied", reasons: vec![] });
    assert_eq!(rep_applied.startup_log_line(Some(2)), "guesthouse-vmm: sandbox=applied unlink_rules=2");

    let rep_dev = SandboxReport::from_status(&SandboxStatus::DisabledByEnv);
    assert_eq!(rep_dev, SandboxReport { state: "disabled_dev", reasons: vec![] });
    assert_eq!(rep_dev.startup_log_line(None), "guesthouse-vmm: sandbox=disabled_dev");

    cfg.require_sandbox = false;
    let deferred = enter_strict_if_eligible_with_helpers(&cfg, HelperIsolation::default(), &[]).unwrap();
    let rep_def = SandboxReport::from_status(&deferred);
    assert_eq!(rep_def.state, "deferred");
    assert_eq!(rep_def.reasons, vec!["in-process network NAT", "in-process CoreAudio"]);
    assert_eq!(
        rep_def.startup_log_line(None),
        "guesthouse-vmm: sandbox=deferred reasons=[in-process network NAT, in-process CoreAudio]"
    );

    // Optional sandbox skip matrix: only triggers when require_sandbox == false.
    assert_eq!(optional_sandbox_skip(true, true, Some(0)), None);
    assert_eq!(optional_sandbox_skip(true, false, Some(3)), None);
    assert_eq!(optional_sandbox_skip(false, true, Some(10)), Some(SandboxStatus::DisabledByEnv));
    assert_eq!(
        optional_sandbox_skip(false, false, Some(3)),
        Some(SandboxStatus::Deferred { reasons: vec!["kernel Landlock ABI < 4"] })
    );
    assert_eq!(optional_sandbox_skip(false, false, Some(4)), None);
    assert_eq!(optional_sandbox_skip(false, false, None), None);
}

#[test]
fn enter_strict_fails_closed_on_missing_parent_without_entering_sandbox() {
    let missing = Path::new("/nonexistent-guesthouse-vmm-sandbox-dir/vmm.sock");
    // Clear env override check only if debug env wasn't explicitly set to off.
    if jail_wanted() {
        let err = enter_strict(&[missing]).expect_err("missing parent must fail closed");
        #[cfg(target_os = "macos")]
        assert!(err.contains("Seatbelt"), "unexpected error: {err}");
        #[cfg(target_os = "linux")]
        assert!(err.contains("Landlock"), "unexpected error: {err}");
        // Process remains unconfined because plan construction failed before apply.
        assert!(File::open("/etc/passwd").is_ok());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn enter_strict_enforces_seatbelt_in_subprocess() {
    let exe = std::env::current_exe().expect("current_exe");

    // Subprocess 1: real strict Seatbelt enforcement.
    let dir1 = tempfile::tempdir().expect("tempdir");
    let out = Command::new(&exe)
        .args(["--exact", "sandbox::tests::enter_strict_subprocess_helper", "--nocapture"])
        .env(SUBPROC_ENV, "enforce")
        .env(SUBPROC_DIR_ENV, dir1.path())
        .env_remove(guesthouse_jail::macos::VARIABLE)
        .output()
        .expect("spawn sandbox enforce subprocess");
    assert!(
        out.status.success(),
        "enforce subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dir1.path().join("vmm.pid").exists(), "permitted vmm.pid should have been unlinked");
    assert!(dir1.path().join("other.pid").exists(), "sibling other.pid must not have been unlinked");

    // Subprocess 2: debug-only GUESTHOUSE_JAIL=off returns DisabledByEnv.
    if cfg!(debug_assertions) {
        let dir2 = tempfile::tempdir().expect("tempdir");
        let out_off = Command::new(&exe)
            .args(["--exact", "sandbox::tests::enter_strict_subprocess_helper", "--nocapture"])
            .env(SUBPROC_ENV, "disabled")
            .env(SUBPROC_DIR_ENV, dir2.path())
            .env(guesthouse_jail::macos::VARIABLE, guesthouse_jail::macos::OFF)
            .output()
            .expect("spawn sandbox disabled subprocess");
        assert!(
            out_off.status.success(),
            "disabled subprocess failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out_off.stdout),
            String::from_utf8_lossy(&out_off.stderr)
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn enter_strict_subprocess_helper() {
    let Ok(mode) = std::env::var(SUBPROC_ENV) else {
        return;
    };

    let raw_dir = PathBuf::from(std::env::var_os(SUBPROC_DIR_ENV).expect("SUBPROC_DIR_ENV"));
    let real_dir = fs::canonicalize(&raw_dir).expect("canonicalize dir");
    let own_file = real_dir.join("vmm.pid");
    let other_file = real_dir.join("other.pid");
    fs::write(&own_file, "42\n").expect("write own_file");
    fs::write(&other_file, "99\n").expect("write other_file");

    if mode == "disabled" {
        let status = enter_strict(&[own_file.as_path()]).expect("enter_strict disabled");
        assert_eq!(status, SandboxStatus::DisabledByEnv);
        assert!(File::open("/etc/passwd").is_ok());
        return;
    }

    assert_eq!(mode, "enforce");
    // Bind a real loopback TCP listener before entering Seatbelt so connect gets EPERM.
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");

    // Pass the raw (potentially symlinked `/tmp/...`) path to verify parent resolution.
    let raw_own = raw_dir.join("vmm.pid");
    let status = enter_strict(&[raw_own.as_path()]).expect("enter_strict applied");
    assert_eq!(status, SandboxStatus::Applied { unlink_rules: 1 });

    // Negative probes: /etc/passwd read, TCP connect, posix_spawn, sibling unlink all denied.
    let passwd = File::open("/etc/passwd");
    assert!(matches!(passwd, Err(ref e) if e.kind() == ErrorKind::PermissionDenied), "{passwd:?}");

    let tcp = TcpStream::connect(addr);
    assert!(matches!(tcp, Err(ref e) if e.kind() == ErrorKind::PermissionDenied), "{tcp:?}");

    let bin = c"/usr/bin/true";
    let argv: [*mut c_char; 2] = [bin.as_ptr().cast_mut(), std::ptr::null_mut()];
    let envp: [*mut c_char; 1] = [std::ptr::null_mut()];
    let mut pid: libc::pid_t = -1;
    // SAFETY: NUL-terminated static path and null-terminated argv/envp arrays.
    let rc = unsafe {
        libc::posix_spawn(
            &raw mut pid,
            bin.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    assert_eq!(rc, libc::EPERM, "posix_spawn(/usr/bin/true) must fail with EPERM, got {rc}");

    let other_rm = fs::remove_file(&other_file);
    assert!(matches!(other_rm, Err(ref e) if e.kind() == ErrorKind::PermissionDenied), "{other_rm:?}");

    // Positive probe: unlinking permitted own_file (by its resolved spelling) succeeds.
    fs::remove_file(&own_file).expect("unlinking permitted own_file must succeed");
    drop(listener);
}

#[cfg(target_os = "linux")]
#[test]
fn windows_hyperv_vmbus_gpupv_config_is_strict_sandbox_eligible() {
    let cfg = MachineConfig {
        guest: crate::machine::GuestOs::Windows,
        ram_fd: Some(13),
        gpupv_iomem_fd: Some(12),
        gpupv_global_sock: Some(PathBuf::from("/tmp/run/global.sock")),
        gpupv_vgpu_sock: Some(PathBuf::from("/tmp/run/vgpu.sock")),
        kosm_bus: Some("input+stream+fs+net+audio".to_string()),
        fs_supervisor_sock: Some(PathBuf::from("/tmp/run/fsd-sup.sock")),
        audio_helper_sock: Some(PathBuf::from("/tmp/run/audio-sup.sock")),
        net_helper_sock: Some(PathBuf::from("/tmp/run/net-sup.sock")),
        require_sandbox: true,
        ..MachineConfig::default()
    };
    assert!(cfg.hyperv_enabled());
    assert!(cfg.gpupv_enabled());
    let helpers = HelperIsolation { has_fs_supervisor: true, has_audio_helper: true, has_net_helper: true };
    assert_eq!(check_strict_eligibility_with_helpers(&cfg, helpers), Ok(()));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_nvfwd_and_virgl_gpu_worker_configs_are_strict_sandbox_eligible() {
    let full_helpers =
        HelperIsolation { has_fs_supervisor: true, has_audio_helper: true, has_net_helper: true };

    // Linux guest with out-of-process `guesthouse-nvfwd-worker` (`--nvfwd-sock`) stays 100%
    // `enter_strict` eligible (zero GPU devices inside `guesthouse-vmm`).
    let nvfwd_cfg = MachineConfig {
        guest: crate::machine::GuestOs::Linux,
        nvfwd_sock: Some(PathBuf::from("/tmp/run/nvfwd.sock")),
        nvfwd_win_gb: 64,
        fw_cfg_strings: vec![("opt/guesthouse/tag".to_string(), "nv".to_string())],
        kosm_bus: Some("input+stream+fs+net+audio".to_string()),
        fs_supervisor_sock: Some(PathBuf::from("/tmp/run/fsd-sup.sock")),
        audio_helper_sock: Some(PathBuf::from("/tmp/run/audio-sup.sock")),
        net_helper_sock: Some(PathBuf::from("/tmp/run/net-sup.sock")),
        require_sandbox: true,
        ..MachineConfig::default()
    };
    assert_eq!(check_strict_eligibility_with_helpers(&nvfwd_cfg, full_helpers), Ok(()));

    // Standalone `--nvfwd-sock` without Kosm-Bus is immediately eligible with default helpers.
    let nvfwd_minimal = MachineConfig {
        guest: crate::machine::GuestOs::Linux,
        nvfwd_sock: Some(PathBuf::from("/tmp/run/nvfwd.sock")),
        require_sandbox: true,
        ..MachineConfig::default()
    };
    assert_eq!(check_strict_eligibility(&nvfwd_minimal, false), Ok(()));

    // Linux guest with out-of-process `guesthouse-virgl-worker` (`--virgl-sock`) stays 100%
    // `enter_strict` eligible (zero `/dev/dri/*` descriptors inside `guesthouse-vmm`).
    let virgl_cfg = MachineConfig {
        guest: crate::machine::GuestOs::Linux,
        virgl_sock: Some(PathBuf::from("/tmp/run/virgl.sock")),
        virgl_hostmem_mb: 8192,
        fw_cfg_strings: vec![
            ("opt/guesthouse/amd-mode".to_string(), "native".to_string()),
            ("opt/guesthouse/gpu-maker".to_string(), "intel".to_string()),
        ],
        kosm_bus: Some("input+stream+fs+net+audio".to_string()),
        fs_supervisor_sock: Some(PathBuf::from("/tmp/run/fsd-sup.sock")),
        audio_helper_sock: Some(PathBuf::from("/tmp/run/audio-sup.sock")),
        net_helper_sock: Some(PathBuf::from("/tmp/run/net-sup.sock")),
        require_sandbox: true,
        ..MachineConfig::default()
    };
    assert_eq!(check_strict_eligibility_with_helpers(&virgl_cfg, full_helpers), Ok(()));

    let virgl_minimal = MachineConfig {
        guest: crate::machine::GuestOs::Linux,
        virgl_sock: Some(PathBuf::from("/tmp/run/virgl.sock")),
        require_sandbox: true,
        ..MachineConfig::default()
    };
    assert_eq!(check_strict_eligibility(&virgl_minimal, false), Ok(()));
}

#[cfg(target_os = "linux")]
#[test]
fn enter_strict_fails_closed_when_multi_threaded_on_linux() {
    if !jail_wanted() {
        return;
    }
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let b2 = std::sync::Arc::clone(&barrier);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done2 = std::sync::Arc::clone(&done);
    let helper = std::thread::spawn(move || {
        b2.wait();
        while !done2.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    barrier.wait();
    let err = enter_strict(&[]).expect_err("multi-threaded Linux enter_strict must fail closed");
    let ns =
        try_unshare_vmm_namespaces().expect("multi-threaded try_unshare_vmm_namespaces must degrade cleanly");
    done.store(true, std::sync::atomic::Ordering::Release);
    helper.join().unwrap();
    assert!(err.contains("multi-threaded"), "unexpected error: {err}");
    assert!(
        matches!(ns, NamespaceIsolation::Unavailable { ref reason } if reason.contains("multi-threaded")),
        "expected Unavailable(multi-threaded), got {ns:?}"
    );
}
