// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Starts and stops with the native VMM.

use super::*;

#[test]
fn native_windows_gpupv_launch_hands_sealed_memfds_and_starts_helpers_and_daemon() {
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use guesthouse_daemon::handover::Part;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let (daemon_pid, _) = pretend_programs(&scratch, &mut context);
    context.agent = Arc::new(ScriptedAgent::answering(&["up"]));

    let vmm_pid = scratch.path("vmm-pid");
    let vmm_seen_args = scratch.path("vmm-args");
    let vmm_seen_fds = scratch.path("vmm-fds");
    let helper_pids = scratch.path("helper-pids");

    // Pretend `guesthouse-kosm-helper` that creates its `--socket` path and sleeps.
    let helper_script = format!(
        "#!/bin/sh\necho $$ >> {}\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--socket' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n[ -n \"$sock\" ] && touch \"$sock\"\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        helper_pids.display()
    );
    let helper_bin = scratch.program("bin/guesthouse-kosm-helper", &helper_script);

    // Pretend `guesthouse-vmm` that records argv and checks inherited memfds at fd 12 & fd 13,
    // writing its pid last so `left_running(&vmm_pid)` guarantees both output files are complete.
    let vmm_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nreadlink /proc/$$/fd/12 /proc/$$/fd/13 > {}\necho $$ > {}\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        vmm_seen_args.display(),
        vmm_seen_fds.display(),
        vmm_pid.display()
    );
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);

    let machine = Machine { vmm_backend: VmmBackend::Native, ..gpu_machine() };
    machine.save(&context).unwrap();
    make_token(&context, &machine).unwrap();
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        kosm_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };

    let started = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins));
    left_running(&vmm_pid);
    // Clean up all spawned pretend processes regardless of assertions.
    end_pretend_program(&vmm_pid);
    end_pretend_program(&daemon_pid);
    if let Ok(pids) = fs::read_to_string(&helper_pids) {
        for pid in pids.lines().filter_map(|line| line.trim().parse::<u32>().ok()) {
            let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
        }
    }

    assert_eq!(started, Ok(()));
    let args = fs::read_to_string(&vmm_seen_args).unwrap();
    assert!(args.contains("--hyperv\non\n"), "{args}");
    assert!(args.contains("--ram-fd\n13\n"), "{args}");
    assert!(args.contains("--gpupv-iomem-fd\n12\n"), "{args}");
    assert!(args.contains("--gpupv-global-sock\n"), "{args}");
    assert!(args.contains("--gpupv-vgpu-sock\n"), "{args}");
    assert!(args.contains("--net-helper-sock\n"), "{args}");
    assert!(args.contains("--sound-sock\n"), "{args}");
    assert!(args.contains("--usb-helper-sock\n"), "{args}");
    // The daemon started first and has `frames.sock`, and a VMM given it too would not start.
    let has_socket = |name: &str| args.lines().any(|word| word.ends_with(&format!("/{name}")));
    assert!(has_socket("boot-frames.sock") && !has_socket("frames.sock"), "{args}");

    let fds: Vec<String> = fs::read_to_string(&vmm_seen_fds).unwrap().lines().map(str::to_owned).collect();
    assert_eq!(fds, [Part::Window.shown_as(slots::first()), Part::Ram.shown_as(slots::first())]);
}

#[test]
fn native_backend_without_binary_returns_clear_failure_and_starts_nothing() {
    use crate::vmm_backend::VmmBackend;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let (daemon_pid, _) = pretend_programs(&scratch, &mut context);
    let machine = Machine { vmm_backend: VmmBackend::Native, ..gpu_machine() };
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, None).unwrap_err();
    assert!(err.0.contains("guesthouse-vmm"), "{err}");
    assert_eq!(read_pid(&daemon_pid), None, "daemon must not start when native binary is missing");
}

#[test]
fn native_start_refuses_a_host_drive_it_cannot_take_before_anything_runs() {
    use crate::machine::Drive;
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vmm_pid = scratch.path("vmm-pid");
    let script = format!("#!/bin/sh\necho $$ > {}\n", vmm_pid.display());
    let vmm = scratch.program("bin/guesthouse-vmm", &script);
    // A name that leads to a file, as a hand-edited machine could have it, and one that leads nowhere.
    scratch.write("drive-ids/a-file", "not a drive");
    for (id, why) in [("a-file", "is not a drive"), ("gone", "is missing")] {
        let machine = Machine {
            kind: Kind::Plain,
            vmm_backend: VmmBackend::Native,
            sound: false,
            network_mode: crate::network::Mode::None,
            drives: vec![Drive::new(id)],
            ..Machine::new("plain", "Plain", "/d", "/v")
        };
        let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
        let bins =
            NativeVmmBinaries { vmm: vmm.clone(), kosm_helper: None, nvfwd_worker: None, virgl_worker: None };
        let refused = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins));
        assert!(refused.unwrap_err().0.contains(why), "{id}");
        assert!(!vmm_pid.exists(), "nothing was started");
    }
}

#[test]
fn native_plain_launch_answers_via_vmm_sock_and_early_helper_failure_cleans_up() {
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use crate::vmm_control::VMM_CONTROL_SOCKET;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(QuickClock::default());

    // Part A: early helper exit cleans up any helper started before it and fails cleanly.
    let first_pid = scratch.path("first-helper-pid");
    let failing_helper = format!(
        "#!/bin/sh\nif [ \"$1\" = net-helper ]; then\n  sock=''\n  prev=''\n  for arg in \"$@\"; do\n    if [ \"$prev\" = '--socket' ]; then sock=\"$arg\"; fi\n    prev=\"$arg\"\n  done\n  touch \"$sock\"\n  echo $$ > {}\n  exec sleep {PRETEND_LIFE_SECONDS}\nfi\nexit 1\n",
        first_pid.display()
    );
    let helper_bin = scratch.program("bin/failing-helper", &failing_helper);
    let vmm_bin = scratch.program("bin/noop-vmm", &format!("#!/bin/sh\nexec sleep {PRETEND_LIFE_SECONDS}\n"));
    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: true,
        ..Machine::new("vm", "VM", "/d", "/v")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let bins = NativeVmmBinaries {
        vmm: vmm_bin.clone(),
        kosm_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    assert!(err.0.contains("sound-helper") && err.0.contains("exited early"), "{err}");
    let left = left_running(&first_pid);
    end_pretend_program(&first_pid);
    assert_eq!(left, None, "earlier helper must be terminated when a later helper fails");

    // Part B: plain offline native launch succeeds once `<run>/vmm.sock` answers `status`.
    context.clock = Arc::new(crate::clock::RealClock::default());
    let offline = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("plain", "Plain", "/d", "/v")
    };
    let offline_plan = VmPlan::new(&context, &offline, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let vmm_sock = offline_plan.run_folder.join(VMM_CONTROL_SOCKET);
    let vmm_pid = scratch.path("plain-vmm-pid");
    let ready_flag = scratch.path("plain-vmm-ready");
    let vmm_script = format!(
        "#!/bin/sh\necho $$ > {}\ntouch {}\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        vmm_pid.display(),
        ready_flag.display()
    );
    let plain_vmm_bin = scratch.program("bin/plain-vmm", &vmm_script);
    let server_sock = vmm_sock.clone();
    let ready_for_server = ready_flag.clone();
    let responder = thread::spawn(move || {
        // Wait until `start_native` cleared stale sockets and spawned `plain-vmm`.
        while !ready_for_server.exists() {
            thread::sleep(Duration::from_millis(5));
        }
        let listener = UnixListener::bind(&server_sock).unwrap();
        if let Ok((mut stream, _)) = listener.accept() {
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = reader.read_line(&mut line);
            let _ = stream.write_all(
                b"{\"ok\":true,\"running\":true,\"paused\":false,\"online_vcpus\":2,\"total_vcpus\":2}\n",
            );
        }
    });
    let bins =
        NativeVmmBinaries { vmm: plain_vmm_bin, kosm_helper: None, nvfwd_worker: None, virgl_worker: None };
    let started = LocalHost::new(&context).start_with_resolution(&offline_plan, &offline, None, Some(bins));
    let _ = responder.join();
    end_pretend_program(&vmm_pid);
    assert_eq!(started, Ok(()));
}

#[test]
fn native_launch_clears_env_writes_private_forwards_and_protects_symlinked_logs() {
    use crate::native_vmm::{KOSM_NET_PID_FILE, NATIVE_FORWARDS_FILE, NativeForwardsNote, VMM_NOTE_FILE};
    use crate::network::{GUEST_AGENT_PORT, GUEST_FILES_PORT, Protocol};
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let (daemon_pid, _) = pretend_programs(&scratch, &mut context);
    context.agent = Arc::new(ScriptedAgent::answering(&["up"]));
    context.make_run_folder(None).unwrap();

    // Plant symlinks at helper log and native-forwards.json to verify `O_NOFOLLOW` + unlink protection.
    let run = context.run_folder(None);
    let victim_log = scratch.write("victim.log", "do-not-touch");
    let victim_fwds = scratch.write("victim-fwds.json", "keep-me");
    std::os::unix::fs::symlink(&victim_log, run.join("kosm-net.log")).unwrap();
    std::os::unix::fs::symlink(&victim_fwds, run.join(NATIVE_FORWARDS_FILE)).unwrap();

    let vmm_pid = scratch.path("vmm-env-pid");
    let vmm_env = scratch.path("vmm-env.txt");
    let net_env = scratch.path("net-env.txt");
    let audio_env = scratch.path("audio-env.txt");
    let helper_pids = scratch.path("env-helper-pids");

    let helper_script = format!(
        "#!/bin/sh\necho $$ >> {}\nif [ \"$1\" = net-helper ]; then env > {}; fi\nif [ \"$1\" = sound-helper ]; then env > {}; fi\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--socket' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n[ -n \"$sock\" ] && touch \"$sock\"\necho 'helper-log-line'\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        helper_pids.display(),
        net_env.display(),
        audio_env.display()
    );
    let helper_bin = scratch.program("bin/guesthouse-kosm-helper", &helper_script);
    let vmm_script = format!(
        "#!/bin/sh\nenv > {}\necho $$ > {}\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        vmm_env.display(),
        vmm_pid.display()
    );
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);

    // `start_without_jail: false` -> `require_sandbox == true`.
    let machine = Machine {
        vmm_backend: VmmBackend::Native,
        start_without_jail: false,
        ..Machine::new("win-env", "Win Env", "/vm/win.raw", "/vm/vars.fd")
    };
    machine.save(&context).unwrap();
    make_token(&context, &machine).unwrap();
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        kosm_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };

    let started = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins));
    left_running(&vmm_pid);
    end_pretend_program(&vmm_pid);
    end_pretend_program(&daemon_pid);
    if let Ok(pids) = fs::read_to_string(&helper_pids) {
        for pid in pids.lines().filter_map(|line| line.trim().parse::<u32>().ok()) {
            let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
        }
    }

    assert_eq!(started, Ok(()));
    assert_eq!(fs::read_to_string(&victim_log).unwrap(), "do-not-touch", "symlinked log victim untouched");
    assert_eq!(fs::read_to_string(&victim_fwds).unwrap(), "keep-me", "symlinked forwards victim untouched");

    // Verify `native-forwards.json` is owner-only `0600` regular file with private forwards & net-helper pid.
    let fwds_path = run.join(NATIVE_FORWARDS_FILE);
    let fwds_meta = fs::symlink_metadata(&fwds_path).unwrap();
    assert!(fwds_meta.is_file());
    assert_eq!(fwds_meta.permissions().mode() & 0o777, 0o600);
    let note: NativeForwardsNote = serde_json::from_slice(&fs::read(&fwds_path).unwrap()).unwrap();
    assert!(note.net_helper_pid.is_some());
    assert!(note.net_helper_start_time.is_some());
    assert!(note.forwards.iter().any(|f| f.protocol == Protocol::Tcp && f.guest_port == GUEST_AGENT_PORT));
    assert!(note.forwards.iter().any(|f| f.protocol == Protocol::Tcp && f.guest_port == GUEST_FILES_PORT));

    // App-owned PID notes in `<notes>` exist with `0600`.
    let notes = context.notes_folder(None);
    assert_eq!(
        fs::symlink_metadata(notes.join(KOSM_NET_PID_FILE)).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::symlink_metadata(notes.join(VMM_NOTE_FILE)).unwrap().permissions().mode() & 0o777, 0o600);

    // Cleared environments: no ambient HOME or GUESTHOUSE_JAIL leak when `require_sandbox == true`.
    let vmm_env_text = fs::read_to_string(&vmm_env).unwrap();
    let net_env_text = fs::read_to_string(&net_env).unwrap();
    let audio_env_text = fs::read_to_string(&audio_env).unwrap();
    assert!(!vmm_env_text.contains("HOME="), "VMM inherited parent env: {vmm_env_text}");
    assert!(!vmm_env_text.contains("GUESTHOUSE_JAIL="), "VMM inherited GUESTHOUSE_JAIL: {vmm_env_text}");
    assert!(!net_env_text.contains("HOME="), "net-helper inherited parent env: {net_env_text}");
    assert!(
        !net_env_text.contains("GUESTHOUSE_JAIL="),
        "net-helper inherited GUESTHOUSE_JAIL: {net_env_text}"
    );
    assert!(!audio_env_text.contains("HOME="), "sound-helper inherited parent env: {audio_env_text}");
    assert!(
        !audio_env_text.contains("GUESTHOUSE_JAIL="),
        "sound-helper inherited GUESTHOUSE_JAIL: {audio_env_text}"
    );
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        assert!(
            audio_env_text.contains(&format!("XDG_RUNTIME_DIR={xdg}")),
            "sound-helper should receive allowlisted XDG_RUNTIME_DIR: {audio_env_text}"
        );
        assert!(
            !net_env_text.contains("XDG_RUNTIME_DIR="),
            "net-helper must not inherit XDG_RUNTIME_DIR: {net_env_text}"
        );
    }
}

#[test]
fn native_jailed_swtpm_is_terminated_when_a_later_helper_fails() {
    use crate::native_vmm::{SWTPM_LOG, TPM_SOCKET, TPM_SUBDIR};
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(QuickClock::default());
    context.paths.firmware.code_secure = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    context.make_run_folder(None).unwrap();

    // Plant a symlink at `<run>/tpm` pointing to a `0755` directory outside `<run>` to verify
    // `start_native` / `spawn_native_tpm` replaces it with a private `0700` directory.
    let run = context.run_folder(None);
    let victim_tpm_dir = scratch.path("victim-tpm-dir");
    fs::create_dir_all(&victim_tpm_dir).unwrap();
    fs::set_permissions(&victim_tpm_dir, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&victim_tpm_dir, run.join(TPM_SUBDIR)).unwrap();

    let swtpm_pid = scratch.path("swtpm-pid");
    let swtpm_args_file = scratch.path("swtpm-args");
    let helper_script = format!(
        "#!/bin/sh\nif [ \"$1\" = swtpm-jail ]; then\n  printf '%s\\n' \"$@\" > {}\n  sock=''\n  prev=''\n  for arg in \"$@\"; do\n    if [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n    prev=\"$arg\"\n  done\n  [ -n \"$sock\" ] && touch \"$sock\"\n  echo $$ > {}\n  exec sleep {PRETEND_LIFE_SECONDS}\nfi\nexit 1\n",
        swtpm_args_file.display(),
        swtpm_pid.display()
    );
    let helper_bin = scratch.program("bin/guesthouse-kosm-helper", &helper_script);
    let vmm_bin =
        scratch.program("bin/guesthouse-vmm", &format!("#!/bin/sh\nexec sleep {PRETEND_LIFE_SECONDS}\n"));

    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        tpm: true,
        sound: true,
        network_mode: crate::network::Mode::None,
        ..Machine::new("tpm-early", "TPM Early", "/vm/disk.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        kosm_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };

    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    assert!(err.0.contains("net-helper") && err.0.contains("exited early"), "{err}");

    let tpm_dir = run.join(TPM_SUBDIR);
    let tpm_dir_meta = fs::symlink_metadata(&tpm_dir).unwrap();
    assert!(tpm_dir_meta.is_dir() && !tpm_dir_meta.file_type().is_symlink());
    assert_eq!(tpm_dir_meta.permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&victim_tpm_dir).unwrap().permissions().mode() & 0o777, 0o755);

    let args = fs::read_to_string(&swtpm_args_file).unwrap();
    assert!(args.contains("swtpm-jail\n--detached\n"), "{args}");
    assert!(args.contains(&format!("--sock\n{}\n", tpm_dir.join(TPM_SOCKET).display())), "{args}");
    assert!(args.contains(&format!("--log\n{}\n", tpm_dir.join(SWTPM_LOG).display())), "{args}");
    assert!(!args.contains("--daemon\n"), "{args}");

    let left = left_running(&swtpm_pid);
    end_pretend_program(&swtpm_pid);
    assert_eq!(left, None, "jailed swtpm must be terminated when a later helper fails");
}

#[test]
fn native_end_kosm_helpers_escalates_from_sigterm_to_sigkill() {
    use crate::native_vmm::KOSM_NET_PID_FILE;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.clock = Arc::new(QuickClock::default());
    context.make_run_folder(None).unwrap();

    // Spawn a stubborn child that ignores SIGTERM (must be killed via SIGKILL escalation).
    let mut stubborn = Command::new("sh")
        .args(["-c", &format!("trap '' TERM; exec sleep {PRETEND_LIFE_SECONDS}")])
        .spawn()
        .unwrap();
    // Give `sh` a moment to install its SIGTERM trap before noting and stopping.
    thread::sleep(Duration::from_millis(50));
    let stat = fs::read_to_string(format!("/proc/{}/stat", stubborn.id())).unwrap();
    let started = guesthouse_jail::launch::start_time(&stat).unwrap();
    let note_file = context.notes_folder(None).join(KOSM_NET_PID_FILE);
    fs::write(&note_file, format!("{} {started}\n", stubborn.id())).unwrap();

    let plain = Machine { kind: Kind::Plain, ..Machine::new("vm", "VM", "/d", "/v") };
    LocalHost::new(&context).stop(&plain, 1).unwrap();

    let end = Instant::now() + NOTICE_WITHIN;
    let mut ended = false;
    while Instant::now() < end {
        if stubborn.try_wait().unwrap().is_some() {
            ended = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !ended {
        let _ = stubborn.kill();
    }
    let _ = stubborn.wait();
    assert!(ended, "end_kosm_helpers must escalate to SIGKILL for helpers ignoring SIGTERM");
    assert!(!note_file.exists(), "stale helper pid note should be removed once helpers exit");
}

#[test]
fn native_nvidia_nvfwd_worker_clears_env_protects_symlinks_and_cleans_up_on_early_failure() {
    use crate::linux::card::ForwardedCard;
    use crate::native_vmm::{
        KOSM_NET_PID_FILE, NVFWD_CALLS_LOG, NVFWD_PID_FILE, NVFWD_SHOW_DISPLAY, NVFWD_SHOW_SOCKET,
        NVFWD_WORKER_LOG,
    };
    use crate::vm_args::UbuntuBoot;
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(QuickClock::default());
    context.make_run_folder(None).unwrap();

    // Plant symlinks at stale nvfwd files so we verify unlink protection without mutating victims.
    let run = context.run_folder(None);
    let victim_log = scratch.write("nvfwd-victim.log", "untouched-log");
    let victim_calls = scratch.write("nvfwd-victim-calls.log", "untouched-calls");
    let victim_show_sock = scratch.write("nvfwd-victim-show.sock", "untouched-show-sock");
    let victim_show_disp = scratch.write("nvfwd-victim-show.display", "untouched-show-display");
    std::os::unix::fs::symlink(&victim_log, run.join(NVFWD_WORKER_LOG)).unwrap();
    std::os::unix::fs::symlink(&victim_calls, run.join(NVFWD_CALLS_LOG)).unwrap();
    std::os::unix::fs::symlink(&victim_show_sock, run.join(NVFWD_SHOW_SOCKET)).unwrap();
    std::os::unix::fs::symlink(&victim_show_disp, run.join(NVFWD_SHOW_DISPLAY)).unwrap();

    let net_pid = scratch.path("nv-net-pid");
    let nvfwd_pid = scratch.path("nv-worker-pid");
    let nvfwd_args = scratch.path("nv-worker-args");
    let nvfwd_env = scratch.path("nv-worker-env");
    let vmm_args = scratch.path("nv-vmm-args");

    let helper_script = format!(
        "#!/bin/sh\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--socket' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n[ -n \"$sock\" ] && touch \"$sock\"\necho $$ > {}\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        net_pid.display()
    );
    let helper_bin = scratch.program("bin/guesthouse-kosm-helper", &helper_script);

    let nvfwd_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nenv > {}\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\necho $$ > {}\n[ -n \"$sock\" ] && touch \"$sock\"\necho 'nvfwd-started'\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        nvfwd_args.display(),
        nvfwd_env.display(),
        nvfwd_pid.display()
    );
    let nvfwd_bin = scratch.program("bin/guesthouse-nvfwd-worker", &nvfwd_script);

    // Fake `guesthouse-vmm` records args and fails immediately to exercise full worker teardown.
    let vmm_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho 'simulated vmm startup failure' >&2\nexit 1\n",
        vmm_args.display()
    );
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);

    let machine = Machine {
        kind: Kind::Linux,
        vmm_backend: VmmBackend::Native,
        sound: false,
        start_without_jail: false,
        ..Machine::new("ubuntu-nv", "Ubuntu NV", "/vm/ubuntu.raw", "/vm/vars.fd")
    };
    let boot = Boot::Ubuntu(UbuntuBoot::WithGpu {
        image: PathBuf::from("/images/driver.iso"),
        allow_list: PathBuf::from("/p/allow.txt"),
        sensor_daemon: PathBuf::from("/q/nvfwd-sensord"),
        card: ForwardedCard {
            pci: "0000:02:00.0".into(),
            minor: 0,
            render_node: Some("renderD128".into()),
            memory_mib: Some(8192),
        },
    });
    let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        kosm_helper: Some(helper_bin),
        nvfwd_worker: Some(nvfwd_bin),
        virgl_worker: None,
    };

    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    let nvfwd_left = left_running(&nvfwd_pid);
    let net_left = left_running(&net_pid);
    end_pretend_program(&nvfwd_pid);
    end_pretend_program(&net_pid);

    assert!(err.0.contains("simulated vmm startup failure"), "{err}");
    assert_eq!(nvfwd_left, None, "nvfwd-worker must be terminated on early VMM failure");
    assert_eq!(net_left, None, "net-helper must be terminated on early VMM failure");

    // Stale symlink victims were never overwritten, and PID notes were cleared.
    assert_eq!(fs::read_to_string(&victim_log).unwrap(), "untouched-log");
    assert_eq!(fs::read_to_string(&victim_calls).unwrap(), "untouched-calls");
    assert_eq!(fs::read_to_string(&victim_show_sock).unwrap(), "untouched-show-sock");
    assert_eq!(fs::read_to_string(&victim_show_disp).unwrap(), "untouched-show-display");
    let notes = context.notes_folder(None);
    assert!(!notes.join(NVFWD_PID_FILE).exists());
    assert!(!notes.join(KOSM_NET_PID_FILE).exists());

    // Cleared environment on `guesthouse-nvfwd-worker`.
    let env_text = fs::read_to_string(&nvfwd_env).unwrap();
    assert!(!env_text.lines().any(|l| l.starts_with("HOME=")), "nvfwd-worker leaked HOME: {env_text}");
    assert!(
        !env_text.lines().any(|l| l.starts_with("GUESTHOUSE_JAIL=")),
        "nvfwd-worker leaked GUESTHOUSE_JAIL: {env_text}"
    );
    assert!(
        !env_text.lines().any(|l| l.starts_with("VK_DRIVER_FILES=")),
        "nvfwd-worker leaked VK_DRIVER_FILES: {env_text}"
    );

    let worker_args = fs::read_to_string(&nvfwd_args).unwrap();
    assert!(worker_args.contains("--allow\n/p/allow.txt\n"), "{worker_args}");
    assert!(worker_args.contains("--card\n0000:02:00.0\n"), "{worker_args}");
    assert!(worker_args.contains("--card-minor\n0\n"), "{worker_args}");
    assert!(worker_args.contains("--render-node\n/dev/dri/renderD128\n"), "{worker_args}");
    assert!(worker_args.contains("--sensord\n/q/nvfwd-sensord\n"), "{worker_args}");
    assert!(worker_args.contains(&format!("--max-vram\n{}\n", 6u64 << 30)), "{worker_args}");
    assert!(worker_args.contains("--detached\n"), "{worker_args}");
    assert!(worker_args.contains("--require-sandbox\n1\n"), "{worker_args}");

    let recorded_vmm_args = fs::read_to_string(&vmm_args).unwrap();
    assert!(recorded_vmm_args.contains("--smm\noff\n"), "{recorded_vmm_args}");
    assert!(recorded_vmm_args.contains("--nvfwd-sock\n"), "{recorded_vmm_args}");
    assert!(recorded_vmm_args.contains("--nvfwd-win-gb\n64\n"), "{recorded_vmm_args}");
    assert!(recorded_vmm_args.contains("--require-sandbox\n1\n"), "{recorded_vmm_args}");
}

#[test]
fn native_virgl_worker_creates_private_cache_sets_vendor_env_and_stops_cleanly() {
    use crate::gpu_maker::GpuMaker;
    use crate::linux::amd::{AmdCard, AmdMode};
    use crate::native_vmm::{VIRGL_PID_FILE, VIRGL_SHADER_CACHE_DIR};
    use crate::vm_args::{AmdBoot, UbuntuBoot};
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use crate::vmm_control::VMM_CONTROL_SOCKET;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.make_run_folder(None).unwrap();

    // Plant a symlink at `<run>/cache` pointing to a `0755` directory outside `<run>` to verify
    // `ensure_private_dir` unlinks it and never modifies the victim's permissions.
    let run = context.run_folder(None);
    let victim_dir = scratch.path("victim-cache-dir");
    fs::create_dir_all(&victim_dir).unwrap();
    fs::set_permissions(&victim_dir, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&victim_dir, run.join(VIRGL_SHADER_CACHE_DIR)).unwrap();

    let virgl_pid = scratch.path("virgl-pid");
    let virgl_args = scratch.path("virgl-args");
    let virgl_env = scratch.path("virgl-env");
    let vmm_pid = scratch.path("virgl-vmm-pid");
    let vmm_args = scratch.path("virgl-vmm-args");
    let ready_flag = scratch.path("virgl-vmm-ready");

    let virgl_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nenv > {}\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\necho $$ > {}\n[ -n \"$sock\" ] && touch \"$sock\"\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        virgl_args.display(),
        virgl_env.display(),
        virgl_pid.display()
    );
    let virgl_bin = scratch.program("bin/guesthouse-virgl-worker", &virgl_script);

    let vmm_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho $$ > {}\ntouch {}\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        vmm_args.display(),
        vmm_pid.display(),
        ready_flag.display()
    );
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);

    let machine = Machine {
        kind: Kind::Linux,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("ubuntu-intel", "Ubuntu Intel", "/vm/ubuntu.raw", "/vm/vars.fd")
    };
    let amd_boot = AmdBoot {
        maker: GpuMaker::Intel,
        card: AmdCard {
            pci: "0000:03:00.0".into(),
            render_node: PathBuf::from("/dev/dri/renderD129"),
            name: "Intel Arc".into(),
            device: 0xe20b,
        },
        mode: AmdMode::Venus,
        setup_image: None,
    };
    let plan = VmPlan::new(&context, &machine, Boot::Ubuntu(UbuntuBoot::Amd(amd_boot)), slots::first(), 0);
    let vmm_sock = plan.run_folder.join(VMM_CONTROL_SOCKET);

    let server_sock = vmm_sock.clone();
    let ready_for_server = ready_flag.clone();
    let responder = thread::spawn(move || {
        while !ready_for_server.exists() {
            thread::sleep(Duration::from_millis(5));
        }
        let listener = UnixListener::bind(&server_sock).unwrap();
        if let Ok((mut stream, _)) = listener.accept() {
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = reader.read_line(&mut line);
            let _ = stream.write_all(
                b"{\"ok\":true,\"running\":true,\"paused\":false,\"online_vcpus\":2,\"total_vcpus\":2}\n",
            );
        }
    });

    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        kosm_helper: Some(pretend_net_helper(&scratch, &scratch.path("virgl-net-helper-pid"))),
        nvfwd_worker: None,
        virgl_worker: Some(virgl_bin),
    };
    let started = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins));
    let _ = responder.join();
    assert_eq!(started, Ok(()));

    // `<run>/cache` must now be a real `0700` directory, and the symlink target stayed `0755`.
    let cache_dir = run.join(VIRGL_SHADER_CACHE_DIR);
    let cache_meta = fs::symlink_metadata(&cache_dir).unwrap();
    assert!(cache_meta.is_dir() && !cache_meta.file_type().is_symlink());
    assert_eq!(cache_meta.permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&victim_dir).unwrap().permissions().mode() & 0o777, 0o755);

    // Cleared env with ONLY Intel Venus allow-list vars.
    let env_text = fs::read_to_string(&virgl_env).unwrap();
    let has_env = |key: &str| env_text.lines().any(|l| l.starts_with(&format!("{key}=")));
    let env_line = |key: &str| env_text.lines().find(|l| l.starts_with(&format!("{key}=")));
    assert!(!has_env("HOME"), "virgl-worker leaked HOME: {env_text}");
    assert!(!has_env("GUESTHOUSE_JAIL"), "virgl-worker leaked GUESTHOUSE_JAIL: {env_text}");
    let vk_line = env_line("VK_DRIVER_FILES").expect("missing VK_DRIVER_FILES");
    assert!(vk_line.contains("intel_icd") && !vk_line.contains("radeon_icd"), "{vk_line}");
    assert!(has_env("__EGL_VENDOR_LIBRARY_FILENAMES"), "{env_text}");
    assert_eq!(env_line("XDG_CACHE_HOME"), Some(format!("XDG_CACHE_HOME={}", cache_dir.display()).as_str()));
    let rs_line = env_line("RENDER_SERVER_EXEC_PATH").expect("missing RENDER_SERVER_EXEC_PATH");
    assert!(rs_line.ends_with("/virgl_render_server"), "{rs_line}");

    // VMM received virgl flags + Intel/Venus fw_cfg, forced `--smm off`, and omitted `--frame-sock`.
    let recorded_vmm_args = fs::read_to_string(&vmm_args).unwrap();
    assert!(recorded_vmm_args.contains("--smm\noff\n"), "{recorded_vmm_args}");
    assert!(recorded_vmm_args.contains("--virgl-sock\n"), "{recorded_vmm_args}");
    assert!(recorded_vmm_args.contains("--virgl-hostmem-mb\n8192\n"), "{recorded_vmm_args}");
    assert!(
        recorded_vmm_args.contains("--fw-cfg-string\nopt/guesthouse/amd-mode=venus\n"),
        "{recorded_vmm_args}"
    );
    assert!(
        recorded_vmm_args.contains("--fw-cfg-string\nopt/guesthouse/gpu-maker=intel\n"),
        "{recorded_vmm_args}"
    );
    assert!(!recorded_vmm_args.contains("--frame-sock\n"), "VMM must omit --frame-sock: {recorded_vmm_args}");

    // `<notes>/virgl.pid` is `0600` and recognized by `processes::kosm_helper_pids` against real `/proc`.
    let virgl_note = context.notes_folder(None).join(VIRGL_PID_FILE);
    assert_eq!(fs::symlink_metadata(&virgl_note).unwrap().permissions().mode() & 0o777, 0o600);
    let live_virgl_pid = read_pid(&virgl_pid).unwrap();
    assert!(
        crate::processes::kosm_helper_pids(&context, None).contains(&live_virgl_pid),
        "live virgl-worker pid {live_virgl_pid} must be detected via verified note"
    );

    // Clean up fake VMM, then verify `LocalHost::stop` terminates `virgl-worker` and clears its note.
    end_pretend_program(&vmm_pid);
    context.clock = Arc::new(QuickClock::default());
    LocalHost::new(&context).stop(&machine, 1).unwrap();
    let virgl_left = left_running(&virgl_pid);
    end_pretend_program(&virgl_pid);
    assert_eq!(virgl_left, None, "stop must terminate virgl-worker");
    assert!(!virgl_note.exists(), "stop must remove stale virgl.pid note");
}

#[test]
fn native_gpu_workers_escalate_from_sigterm_to_sigkill_on_stop() {
    use crate::native_vmm::{NVFWD_PID_FILE, VIRGL_PID_FILE};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.clock = Arc::new(QuickClock::default());
    context.make_run_folder(None).unwrap();

    for note_name in [NVFWD_PID_FILE, VIRGL_PID_FILE] {
        let mut stubborn = Command::new("sh")
            .args(["-c", &format!("trap '' TERM; exec sleep {PRETEND_LIFE_SECONDS}")])
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(50));
        let stat = fs::read_to_string(format!("/proc/{}/stat", stubborn.id())).unwrap();
        let started = guesthouse_jail::launch::start_time(&stat).unwrap();
        let note_file = context.notes_folder(None).join(note_name);
        fs::write(&note_file, format!("{} {started}\n", stubborn.id())).unwrap();

        let linux = Machine { kind: Kind::Linux, ..Machine::new("u", "U", "/d", "/v") };
        LocalHost::new(&context).stop(&linux, 1).unwrap();

        let end = Instant::now() + NOTICE_WITHIN;
        let mut ended = false;
        while Instant::now() < end {
            if stubborn.try_wait().unwrap().is_some() {
                ended = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !ended {
            let _ = stubborn.kill();
        }
        let _ = stubborn.wait();
        assert!(ended, "{note_name}: end_kosm_helpers must escalate to SIGKILL");
        assert!(!note_file.exists(), "{note_name}: stale note must be removed");
    }
}

#[test]
fn native_smm_policy_keeps_linux_nogpu_auto_and_windows_tpm_on() {
    use crate::vm_args::UbuntuBoot;
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let (daemon_pid, _) = pretend_programs(&scratch, &mut context);
    context.paths.firmware.code_secure = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    context.agent = Arc::new(ScriptedAgent::answering(&["up"]));

    // 1. Linux `UbuntuBoot::NoGpu` keeps `--smm auto`.
    let linux_vmm_args = scratch.path("linux-nogpu-vmm-args");
    let linux_vmm_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho 'simulated stop' >&2\nexit 1\n",
        linux_vmm_args.display()
    );
    let linux_vmm_bin = scratch.program("bin/linux-nogpu-vmm", &linux_vmm_script);
    let linux_machine = Machine {
        kind: Kind::Linux,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("ubuntu-nogpu", "Ubuntu NoGPU", "/vm/ubuntu.raw", "/vm/vars.fd")
    };
    let linux_plan = VmPlan::new(
        &context,
        &linux_machine,
        Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::from("/r/reason") }),
        slots::first(),
        0,
    );
    let kosm_helper = Some(pretend_net_helper(&scratch, &scratch.path("linux-nogpu-helper-pid")));
    let linux_bins =
        NativeVmmBinaries { vmm: linux_vmm_bin, kosm_helper, nvfwd_worker: None, virgl_worker: None };
    let err = LocalHost::new(&context)
        .start_with_resolution(&linux_plan, &linux_machine, None, Some(linux_bins))
        .unwrap_err();
    assert!(err.0.contains("simulated stop"), "{err}");
    let recorded_linux_args = fs::read_to_string(&linux_vmm_args).unwrap();
    assert!(recorded_linux_args.contains("--smm\nauto\n"), "{recorded_linux_args}");

    // 2. Windows + TPM + GPU-PV stays strictly `--smm on`.
    let win_vmm_pid = scratch.path("win-tpm-vmm-pid");
    let win_vmm_args = scratch.path("win-tpm-vmm-args");
    let helper_pids = scratch.path("win-tpm-helper-pids");
    let helper_script = format!(
        "#!/bin/sh\necho $$ >> {}\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--socket' ] || [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n[ -n \"$sock\" ] && touch \"$sock\"\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        helper_pids.display()
    );
    let helper_bin = scratch.program("bin/guesthouse-kosm-helper", &helper_script);
    let win_vmm_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho $$ > {}\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        win_vmm_args.display(),
        win_vmm_pid.display()
    );
    let win_vmm_bin = scratch.program("bin/guesthouse-vmm", &win_vmm_script);
    let win_machine = Machine {
        kind: Kind::Windows,
        vmm_backend: VmmBackend::Native,
        start_without_jail: false,
        tpm: true,
        sound: false,
        ..Machine::new("win-tpm", "Win TPM", "/vm/win.raw", "/vm/vars.fd")
    };
    win_machine.save(&context).unwrap();
    make_token(&context, &win_machine).unwrap();
    let win_plan = VmPlan::new(&context, &win_machine, Boot::Gpu, slots::first(), 0);
    let win_bins = NativeVmmBinaries {
        vmm: win_vmm_bin,
        kosm_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let started =
        LocalHost::new(&context).start_with_resolution(&win_plan, &win_machine, None, Some(win_bins));
    left_running(&win_vmm_pid);
    end_pretend_program(&win_vmm_pid);
    end_pretend_program(&daemon_pid);
    if let Ok(pids) = fs::read_to_string(&helper_pids) {
        for pid in pids.lines().filter_map(|line| line.trim().parse::<u32>().ok()) {
            let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
        }
    }
    assert_eq!(started, Ok(()));
    let recorded_win_args = fs::read_to_string(&win_vmm_args).unwrap();
    let expected_tpm_sock =
        win_plan.run_folder.join(crate::native_vmm::TPM_SUBDIR).join(crate::native_vmm::TPM_SOCKET);
    assert!(recorded_win_args.contains("--smm\non\n"), "{recorded_win_args}");
    assert!(recorded_win_args.contains("--hyperv\non\n"), "{recorded_win_args}");
    assert!(
        recorded_win_args.contains(&format!("--tpm-socket\n{}\n", expected_tpm_sock.display())),
        "{recorded_win_args}"
    );
}
