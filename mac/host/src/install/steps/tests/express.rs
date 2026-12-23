// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

fn express_info(world: &World) -> InstallInfo {
    let source = Source::File { path: world.big_iso() };
    let mut info = InstallInfo::new("m", &Plan::for_guest(Guest::Windows), source);
    info.windows_express = true;
    info
}

#[test]
fn retry_after_a_launch_error_answers_the_dvd_prompt_only_on_the_empty_disk() {
    let world = World::new("express-launch");
    let mut control = Control::quick(Guest::Windows);
    control.real_pause_ms = 0;
    control.start_error = Some("launch failed".into());
    control.read = vec![(0, 0), (2000, 128 << 20)];
    let mut failed =
        run(&world, Guest::Windows, Source::Download, &mut control, false, Some(express_info(&world)));
    assert_eq!(failed.failure.as_ref().unwrap().reason, "launch failed");
    assert!(failed.retry());
    control.start_error = None;
    let done = run(&world, Guest::Windows, Source::Download, &mut control, false, Some(failed));
    assert_eq!(done.state, Phase::Done, "{:?}", done.failure);
    assert!(!control.pressed.is_empty());
    assert_eq!(control.discs.len(), 1);
    fs::remove_dir_all(world.root).unwrap();
}

#[test]
fn interrupted_cleanup_keeps_the_repair_stick_until_the_result_is_saved() {
    let world = World::new("express-save");
    let folder = world.machines.join("m");
    let mut info = express_info(&world);
    for step in [Step::Fetch, Step::MakeDisk, Step::InstallSystem, Step::InstallDriver] {
        info.finish_step(step);
    }
    info.start_step(Step::FirstStart, 0);
    let stick = folder.join("stick.img");
    let state_path = folder.join(crate::install::state::STATE_FILE);
    set_keys(&folder, &[("stick", Some("stick.img")), ("installer_driver", Some("0.3.240"))]).unwrap();
    fs::write(&stick, b"repair").unwrap();
    fs::create_dir(&state_path).unwrap();
    let steps = RealSteps {
        setup: world.setup(Guest::Windows, false),
        transport: &mut Network,
        control: &mut Control::quick(Guest::Windows),
    };
    assert!(steps.complete_express(&info).is_err());
    assert_eq!(fs::read(&stick).unwrap(), b"repair");
    assert_eq!(machine_file(&world)["stick"], "stick.img");
    fs::remove_dir(state_path).unwrap();
    info.finish_step(Step::FirstStart);
    crate::install::state::save(&folder, &info).unwrap();
    finish_express_cleanup(&folder).unwrap();
    assert!(!stick.exists());
    set_keys(&folder, &[("stick", Some("stick.img"))]).unwrap();
    fs::write(&stick, b"later update").unwrap();
    finish_express_cleanup(&folder).unwrap();
    assert_eq!(fs::read(&stick).unwrap(), b"later update");
    fs::remove_dir_all(world.root).unwrap();
}

#[test]
fn express_verifies_tools_before_releasing_the_stick_and_retries_without_reinstalling() {
    let mut world = World::new("express-tools");
    world.password = None;
    let mut control = Control::quick(Guest::Windows);
    control.real_pause_ms = 0;
    control.helper_offline = true;
    let mut info =
        run(&world, Guest::Windows, Source::Download, &mut control, false, Some(express_info(&world)));
    assert_eq!(
        info.failure.as_ref().and_then(|f| f.code.as_deref()),
        Some("tools_offline"),
        "{:?}",
        info.failure
    );
    let folder = world.machines.join("m");
    let xml = &control.discs[0].1;
    assert!(xml.contains("<AcceptEula>false</AcceptEula>") && !xml.contains("netkvm.inf"));
    assert!(xml.contains("BypassNRO /t REG_DWORD /d 1 /f"));
    assert!(!xml.contains("<InstallFrom>"));
    for forbidden in [
        "<UserAccounts>",
        "<AutoLogon>",
        "<Password>",
        "<ProductKey>",
        "HideEULAPage",
        "BypassRAMCheck",
        "nick",
    ] {
        assert!(!xml.contains(forbidden), "{forbidden}");
    }
    for file in [
        "autounattend.xml",
        "netkvm.inf",
        "vioser.inf",
        "guesthouse-agent.ps1",
        "guesthouse-start.ps1",
        driver::SETUP,
    ] {
        assert!(control.stick_files.iter().any(|name| name == file), "{file}");
    }
    assert!(folder.join("stick.img").exists());
    assert!(!folder.join("answers.iso").exists());
    assert_eq!(machine_file(&world)["stick"], "stick.img");
    fs::write(folder.join("disk.img"), b"keep this system").unwrap();
    control.helper_offline = false;
    assert!(info.retry());
    let done = run(&world, Guest::Windows, Source::Download, &mut control, false, Some(info));
    assert_eq!(done.state, Phase::Done, "{:?}", done.failure);
    assert_eq!(fs::read(folder.join("disk.img")).unwrap(), b"keep this system");
    assert_eq!(control.discs.len(), 1);
    assert_eq!(control.started, ["m"]);
    assert_eq!(
        crate::guest_channel::reported_helper(&folder),
        Some(crate::guest_channel::WINDOWS_HELPER_VERSION)
    );
    assert_eq!(crate::driver_version::reported_version(&folder).as_deref(), Some("0.3.240"));
    assert_eq!(driver_update::request::start_task(&folder), Some(1));
    let check = done.windows_tools.unwrap();
    assert_eq!(check.ssh, crate::guest_channel::health::State::Missing);
    assert_eq!(crate::install::state::load(&folder).unwrap().windows_tools, Some(check));
    assert!(!folder.join("stick.img").exists());
    for key in ["installer", "answer_disc", "installer_language", "installer_driver", "stick"] {
        assert!(machine_file(&world).get(key).is_none());
    }
    fs::remove_dir_all(world.root).unwrap();
}

#[test]
fn express_resume_during_windows_setup_keeps_disk_firmware_and_boot_order() {
    let world = World::new("express-resume");
    let mut info = express_info(&world);
    for step in [Step::Fetch, Step::MakeDisk] {
        info.finish_step(step);
    }
    info.start_step(Step::InstallSystem, 0);
    let folder = world.machines.join("m");
    set_keys(&folder, &[("answer_disc", Some("answers.iso")), ("stick", Some("stick.img"))]).unwrap();
    for file in ["disk.img", "vars.fd", "answers.iso", "stick.img"] {
        fs::write(folder.join(file), b"in progress").unwrap();
    }
    let mut control = Control::quick(Guest::Windows);
    control.real_pause_ms = 0;
    // The guest was shut down at OOBE. Never boot the destructive installer again.
    control.read = vec![(0, 0), (2000, 128 << 20)];
    let done = run(&world, Guest::Windows, Source::Download, &mut control, false, Some(info));
    assert_eq!(done.state, Phase::Done, "{:?}", done.failure);
    assert!(control.discs.is_empty() && control.pressed.is_empty());
    assert_eq!(control.started, ["m"]);
    for file in ["disk.img", "vars.fd"] {
        assert_eq!(fs::read(folder.join(file)).unwrap(), b"in progress");
    }
    fs::remove_dir_all(world.root).unwrap();
}

#[test]
fn express_rejects_a_changed_cached_package_and_redownloads_before_boot() {
    let world = World::new("express-cache");
    let mut control = Control::quick(Guest::Windows);
    control.real_pause_ms = 0;
    let mut info = express_info(&world);
    let mut steps = RealSteps {
        setup: world.setup(Guest::Windows, false),
        transport: &mut Network,
        control: &mut control,
    };
    steps.fetch(&info, &mut |_| true).unwrap();
    info.finish_step(Step::Fetch);
    let package = driver::kept_package(&steps.setup.downloads).unwrap();
    fs::write(package.join(driver::SETUP), b"incomplete").unwrap();
    let mut failed = run(&world, Guest::Windows, Source::Download, &mut control, false, Some(info));
    assert_eq!(failed.failure.as_ref().unwrap().code.as_deref(), Some("driver_cache"));
    assert!(control.started.is_empty());
    assert!(failed.retry());
    assert_eq!(failed.next_step(), Some(Step::Fetch));
    let done = run(&world, Guest::Windows, Source::Download, &mut control, false, Some(failed));
    assert_eq!(done.state, Phase::Done, "{:?}", done.failure);
    fs::remove_dir_all(world.root).unwrap();
}

#[test]
fn express_refuses_to_report_success_with_missing_driver_or_update_task() {
    let world = World::new("express-incomplete");
    for missing in [
        "start task",
        "update task ready",
        "graphics-driver version",
        "clipboard-helper",
        "network ready",
        "virtio-serial",
    ] {
        let mut control = Control::quick(Guest::Windows);
        control.real_pause_ms = 0;
        for (_, line) in &mut control.says {
            *line = line.replace(missing, "missing");
        }
        let info =
            run(&world, Guest::Windows, Source::Download, &mut control, true, Some(express_info(&world)));
        assert_eq!(info.failure.unwrap().code.as_deref(), Some("tools_setup"), "{missing}");
        assert_eq!(machine_file(&world)["stick"], "stick.img");
    }
    fs::remove_dir_all(world.root).unwrap();
}

/// As a first logon said it whose Windows, driver and network were all up after the restart.
#[test]
fn express_takes_a_helper_whose_port_was_closed_as_it_went_in_and_tells_of_one_that_stays_closed() {
    use driver_update::clipboard_parts::{record, words};
    for (answers, said, version, failure) in [
        (true, "clipboard-helper failed 0xportclosed-v8", 8, None),
        (false, "clipboard-helper failed 0xportclosed-v8", 8, None),
        // From a stick an older app made: which version it is stays unknown, whatever answers.
        (true, "clipboard-helper failed 0xportclosed", 0, None),
        // In as well, and an answer on the port does not settle what is left to check.
        (true, "clipboard-helper failed 0xoldpolicy-v8", 8, None),
        // One that is not in is no closed port, whatever answers.
        (true, "clipboard-helper failed exit-1", 0, Some("tools_setup")),
    ] {
        let world = World::new("express-port");
        let mut control = Control::quick(Guest::Windows);
        control.real_pause_ms = 0;
        control.clipboard_answers = answers;
        for (_, line) in &mut control.says {
            *line = line.replace("clipboard-helper ok ready", said);
        }
        let done =
            run(&world, Guest::Windows, Source::Download, &mut control, false, Some(express_info(&world)));
        assert_eq!(
            done.failure.as_ref().and_then(|f| f.code.as_deref()),
            failure,
            "{said}: {:?}",
            done.failure
        );
        if failure.is_none() {
            let folder = world.machines.join("m");
            let kept = record(&folder);
            let old_policy = said.contains("0xoldpolicy");
            assert_eq!((kept.helper, kept.helper_failed.is_none()), (answers, answers && !old_policy));
            assert_eq!(kept.helper_version, version);
            assert!(
                words::failed(driver_update::clipboard_parts::Part::ClipboardHelper, "0xportclosed")
                    .contains("keeps its port closed")
            );
        }
        fs::remove_dir_all(world.root).unwrap();
    }
}

#[test]
fn express_repair_uses_only_the_latest_logon_and_preserves_a_confirmed_update_task_on_skip() {
    let world = World::new("express-repair");
    let mut control = Control::quick(Guest::Windows);
    control.real_pause_ms = 0;
    control.says[0].1 = format!(
        "guesthouse: system installed\nguesthouse: driver installed\nguesthouse: first start ok\n{}",
        windows::marker::SYSTEM_INSTALLED
    );
    control.says[1].1 =
        "guesthouse: start task 1\nguesthouse: update task ready\nguesthouse: driver failed 0xnostore".into();
    let mut info =
        run(&world, Guest::Windows, Source::Download, &mut control, true, Some(express_info(&world)));
    assert_eq!(info.failure.as_ref().unwrap().code.as_deref(), Some("0xnostore"));
    assert!(info.open_without_driver());
    let done = run(&world, Guest::Windows, Source::Download, &mut control, true, Some(info));
    assert_eq!(done.state, Phase::Done);
    let folder = world.machines.join("m");
    assert_eq!(driver_update::request::start_task(&folder), Some(1));
    assert!(done.windows_tools.is_none());
    assert!(crate::driver_version::reported_version(&folder).is_none());
    assert!(crate::guest_channel::reported_helper(&folder).is_none());
    fs::remove_dir_all(world.root).unwrap();
}
