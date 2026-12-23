// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::scripts::{HELPER_PROGRAM, OLD_POLICY_EXIT, PORT_CLOSED_EXIT, RUN_KEY, RUN_NAME};
use super::*;
use crate::install::windows::{CLIPBOARD_INSTALL_FILE, clipboard_helper_files};

fn scratch(name: &str, kind: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gh-clip-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(MACHINE_FILE), format!(r#"{{"name":"m","kind":"{kind}","disk":"d.img"}}"#)).unwrap();
    dir
}

/// A Windows machine Guesthouse installed, off, nothing waiting.
fn windows<'a>() -> Facts<'a> {
    Facts { guest: Some(Guest::Windows), install_finished: true, start_task: true, ..Facts::default() }
}

#[test]
fn each_result_shape_is_read_and_the_last_one_of_each_part_counts() {
    let said = "guesthouse: virtio-serial later 0.1.302\n\
                guesthouse: clipboard-helper failed exit-1\n\
                guesthouse: virtio-serial ok 0.1.302\r\n\
                guesthouse: clipboard-helper ok sign-in\n\0\0";
    let heard = parse(said);
    assert_eq!(heard.serial, Some(Said::SerialIn { version: "0.1.302".into() }));
    assert_eq!(heard.helper, Some(Said::HelperIn { sign_in: true, version: 1 }));
    assert_eq!(
        parse("guesthouse: clipboard-helper ok ready").helper,
        Some(Said::HelperIn { sign_in: false, version: 1 })
    );
    assert_eq!(
        parse("guesthouse: virtio-serial failed 0xproblem28").serial,
        Some(Said::Failed { code: "0xproblem28".into() })
    );
    assert!(!Said::SerialLater { version: "0.1.302".into() }.is_final());
    assert!(Said::Failed { code: "x".into() }.is_final());
}

#[test]
fn anything_not_exactly_one_of_the_parts_lines_is_passed_over() {
    for line in [
        "guesthouse: virtio-serial ok",
        "guesthouse: virtio-serial ok 0.1",
        "guesthouse: virtio-serial ok 0.1.302 extra",
        "guesthouse: virtio-serial restart 0.1.302",
        "guesthouse: virtio-serial failed 0xBAD",
        "guesthouse: virtio-serial failed ../etc",
        "guesthouse: clipboard-helper ok",
        "guesthouse: clipboard-helper ok 0.1.302",
        "guesthouse: clipboard-helper ok ready now",
        "guesthouse: clipboard-helper failed",
        "guesthouse: clipboard ok ready",
        "guesthouse:  clipboard-helper ok ready",
        "say guesthouse: clipboard-helper ok ready",
        "guesthouse: graphics-driver ok 0.3.107",
    ] {
        assert_eq!(parse(line), Heard::default(), "{line}");
    }
    let long = format!("guesthouse: clipboard-helper failed {}", "a".repeat(120));
    assert_eq!(parse(&long), Heard::default());
}

#[test]
fn the_drivers_report_and_the_parts_do_not_speak_for_each_other() {
    let heard = crate::driver_update::report::parse("guesthouse: clipboard-helper failed exit-1\n", false);
    assert_eq!(heard.outcome, None);
    assert_eq!(heard.parts.helper, Some(Said::Failed { code: "exit-1".into() }));
    let driver = crate::driver_update::report::parse("guesthouse: graphics-driver ok 0.3.107\n", false);
    assert_eq!(driver.parts, Heard::default());
}

/// Whether a `@NAME@` placeholder was left in a script.
fn has_placeholder(script: &str) -> bool {
    script.split('@').skip(1).any(|after| {
        let name = after.bytes().take_while(|b| b.is_ascii_uppercase() || *b == b'_').count();
        name > 0 && after.as_bytes().get(name) == Some(&b'@')
    })
}

/// Every quoted result a script can say, its variables filled in as the script fills them.
fn results(script: &str, filled: &[(&str, &str)]) -> Vec<String> {
    script
        .lines()
        .flat_map(|line| line.split('"').skip(1).step_by(2))
        .filter(|quoted| quoted.starts_with("$Result "))
        .map(|quoted| filled.iter().fold(quoted.to_owned(), |text, (from, to)| text.replace(from, to)))
        .collect()
}

#[test]
fn every_line_the_serial_entry_can_say_is_one_the_mac_reads_and_none_restarts_windows() {
    let script = serial_script();
    assert!(script.contains("param([string]$Drive)"), "the stick's letter is given, never assumed");
    assert!(script.contains(r"$Inf = '{0}:\vioser.inf' -f $Drive"));
    assert!(script.contains("pnputil.exe /add-driver $Inf /install"));
    assert!(script.contains("-Filter 'vioser.inf_*'"), "the driver store is checked");
    assert!(script.contains("AddService") && script.contains("$device.Service -eq $service"));
    assert!(script.contains("VEN_1AF4&DEV_1043") && script.contains("VEN_1AF4&DEV_1003"));
    assert!(!has_placeholder(&script));
    let said = results(
        &script,
        &[
            ("$Result", "guesthouse: virtio-serial"),
            ("$Version", "0.1.302"),
            ("$problem", "28"),
            ("0x{0:x8}", "0x00000bc2"),
        ],
    );
    assert_eq!(said.len(), 8, "{said:?}");
    for line in said {
        assert!(!line.contains(" restart "), "{line}");
        assert!(parse(&line).serial.is_some(), "{line} is read");
    }
}

#[test]
fn every_line_the_helpers_entry_can_say_is_one_the_mac_reads() {
    let script = helper_script();
    assert!(script.contains(&format!(r"$Install = '{{0}}:\{CLIPBOARD_INSTALL_FILE}' -f $Drive")));
    assert!(!has_placeholder(&script));
    let said =
        results(&script, &[("$Result", "guesthouse: clipboard-helper"), ("$code", "1"), ("$version", "8")]);
    assert_eq!(said.len(), 11, "{said:?}");
    assert!(said.contains(&"guesthouse: clipboard-helper failed 0xoldpolicy-v8".to_owned()));
    assert!(said.contains(&"guesthouse: clipboard-helper failed 0xportclosed-v8".to_owned()));
    for line in said {
        assert!(parse(&line).helper.is_some(), "{line} is read");
    }
    assert_eq!(
        parse("guesthouse: clipboard-helper ok ready-v7").helper,
        Some(Said::HelperIn { sign_in: false, version: 7 })
    );
    assert_eq!(
        parse("guesthouse: clipboard-helper ok sign-in-v7").helper,
        Some(Said::HelperIn { sign_in: true, version: 7 })
    );
}

#[test]
fn the_helpers_entry_checks_what_the_install_script_itself_does() {
    let install = clipboard_helper_files()[1].1;
    assert!(install.contains(r"Join-Path $env:ProgramFiles 'Guesthouse'"));
    assert!(install.contains("'guesthouse-clipboard.exe'"));
    assert_eq!(HELPER_PROGRAM, r"Guesthouse\guesthouse-clipboard.exe");
    assert!(install.contains(&format!("$runKey = '{RUN_KEY}'")));
    assert!(install.contains(&format!("-Name {RUN_NAME} -Value ('\"{{0}}\"' -f $program)")));
    assert!(install.contains(&format!("exit {PORT_CLOSED_EXIT}")));
    assert!(helper_script().contains(&format!("$code -eq {PORT_CLOSED_EXIT}")));
}

#[test]
fn the_install_script_opens_the_port_the_machine_has_to_the_people_signed_in_only() {
    let install = clipboard_helper_files()[1].1;
    let helper = clipboard_helper_files()[0].1;
    let port = format!(r"\\.\Global\{}", crate::launch::CLIPBOARD_PORT);
    assert!(install.contains(&format!("$port = '{port}'")), "the port the helper opens");
    assert!(install.contains(r"$kosmPort = '\\.\KosmClipboard'"), "the Kosm-Bus stream port");
    assert!(helper.contains(&format!("PortPath = @\"{port}\"")), "the helper opens the same port");
    assert!(helper.contains(r#"KosmPortPath = @"\\.\KosmClipboard""#), "the helper falls back to Kosm-Bus");
    assert!(install.contains("$portSecurity = 'D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFW;;;IU)'"));
    assert!(install.contains("SetKernelObjectSecurity($handle"));
    assert!(install.contains("GetKernelObjectSecurity($handle"));
    assert!(!install.contains("SetClassRegistryProperty"));
    assert!(!install.contains(crate::guest_channel::PORT_NAME));
    assert_eq!(install.matches("com.ruxn.guesthouse.").count(), 1);
    let agent = crate::guest_channel::scripts::WIN_AGENT_SCRIPT;
    let grants = agent
        .split("void GrantSessionPorts()")
        .nth(1)
        .unwrap()
        .split("public static FileStream")
        .next()
        .unwrap();
    assert!(grants.contains(r#"new string[] { "clipboard", "apps", "vdec" }"#));
    assert!(!grants.contains("agent"));
    let reset = clipboard_helper_files()[2].1;
    assert!(reset.contains("D:P(A;;GA;;;SY)(A;;GA;;;BA)' + [char]0"));
    assert!(reset.contains("$descriptor.GetSddlForm('Access') -ne $legacy.GetSddlForm('Access')"));
    assert!(install.contains("-ResetPortClassOnly"));
    assert!(helper_script().contains("$code -eq 3 -and !$AfterRestart"));
    assert!(!parse("guesthouse: clipboard-helper restart ports").helper.unwrap().is_final());
}

#[test]
fn a_windows_without_the_port_class_has_no_old_policy_and_any_other_error_still_fails() {
    let reset = clipboard_helper_files()[2].1;
    let refused = reset.split_once("if (!$read) {").unwrap().1.split_once("$descriptor =").unwrap().0;
    // setupapi.h: APPLICATION_ERROR_MASK | ERROR_SEVERITY_ERROR | 0x204
    let no_class = 0x2000_0000_u32 | 0xC000_0000 | 0x204;
    assert!(refused.contains(&format!("$ERROR_KEY_DOES_NOT_EXIST = 0x{no_class:X}\n")));
    let passed = "$ERROR_FILE_NOT_FOUND,$ERROR_INVALID_DATA,$ERROR_KEY_DOES_NOT_EXIST) { return }";
    assert!(refused.find(passed).unwrap() < refused.find("throw").unwrap());
}

#[test]
fn a_failed_reset_is_told_apart_from_a_closed_port_and_tried_again() {
    let install = clipboard_helper_files()[1].1;
    assert!(install.contains(&format!("if ($reset -notin 0,3) {{ exit {OLD_POLICY_EXIT} }}")));
    assert!(install.contains(&format!("if ((Grant-Clipboard) -eq $false) {{ exit {PORT_CLOSED_EXIT} }}")));
    assert!(helper_script().contains(&format!("$code -eq {OLD_POLICY_EXIT}")));

    let dir = scratch("old-policy", "windows");
    let heard = parse("guesthouse: clipboard-helper failed 0xoldpolicy-v8");
    assert_eq!(heard.helper, Some(Said::OldPolicy { version: 8 }));
    keep_heard(&dir, &heard);
    keep_port_open(&dir);
    let kept = record(&dir);
    assert_eq!((kept.helper, kept.helper_version), (true, 8));
    assert_eq!(kept.helper_failed.as_deref(), Some("0xoldpolicy"), "an open port says nothing of it");
    assert!(wanted(&dir, Some(Guest::Windows)).contains(&Part::ClipboardHelper));
    let told = words::failed(Part::ClipboardHelper, "0xoldpolicy");
    assert!(told.contains("is in") && !told.contains("closed"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn what_the_guest_says_is_kept_per_part_and_reading_it_again_changes_nothing() {
    let dir = scratch("record", "windows");
    keep_heard(
        &dir,
        &parse("guesthouse: virtio-serial failed 0xnostore\nguesthouse: clipboard-helper ok sign-in"),
    );
    let first = record(&dir);
    assert_eq!(first.serial, None);
    assert_eq!(first.serial_failed.as_deref(), Some("0xnostore"));
    assert!(first.helper && first.sign_in);
    keep_heard(&dir, &parse("guesthouse: virtio-serial ok 0.1.302"));
    let second = record(&dir);
    assert_eq!(second.serial.as_deref(), Some("0.1.302"));
    assert_eq!(second.serial_failed, None);
    assert!(second.helper, "a part said in before stays in");
    keep_heard(&dir, &parse("guesthouse: virtio-serial ok 0.1.302"));
    assert_eq!(record(&dir), second);
    forget_sign_in(&dir);
    assert!(!record(&dir).sign_in);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn only_a_windows_machine_with_the_port_wants_the_parts_it_has_not_reported() {
    let dir = scratch("wanted", "windows");
    assert_eq!(wanted(&dir, Some(Guest::Windows)), Part::ALL);
    assert!(wanted(&dir, Some(Guest::Ubuntu)).is_empty());
    assert!(wanted(&dir, None).is_empty());
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok ready"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), Part::ALL);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok ready-v4"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), Part::ALL);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok ready-v6"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), Part::ALL);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok ready-v8"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), [Part::VirtioSerial]);
    keep_heard(&dir, &parse("guesthouse: virtio-serial ok 0.1.302"));
    assert!(wanted(&dir, Some(Guest::Windows)).is_empty());
    let other = scratch("wanted-other", "custom");
    assert!(wanted(&other, Some(Guest::Windows)).is_empty(), "a machine of the person's own has no port");
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&other);
}

#[test]
fn the_button_is_offered_and_turned_off_as_the_drivers_are() {
    let both = Part::ALL;
    let off = |facts: &Facts, carried: bool| offer(facts, &both, carried).map(|o| o.off_because);
    assert_eq!(off(&windows(), false), Some(None));
    assert_eq!(offer(&windows(), &[], false), None, "nothing wanted, no button");
    let linux = Facts { guest: Some(Guest::Ubuntu), ..windows() };
    assert_eq!(off(&linux, false), None);
    let installing = Facts { install_finished: false, ..windows() };
    assert_eq!(off(&installing, false), Some(Some(offer::INSTALL_NOT_FINISHED)));
    let waiting = Facts { pending: true, ..windows() };
    assert_eq!(off(&waiting, true), Some(Some(GOING_IN)));
    assert_eq!(off(&waiting, false), Some(Some(offer::WAITING)));
    let running = Facts { running: true, ..windows() };
    assert_eq!(off(&running, false), Some(Some(RUNNING)));
    // An older machine without the start-time task can still ask: the command is shown then.
    let older = Facts { start_task: false, ..windows() };
    assert_eq!(off(&older, false), Some(None));
}

#[test]
fn the_driver_buttons_say_when_the_clipboard_is_what_waits() {
    let facts = Facts { pending: true, pending_clipboard: true, installed: Some("0.3.107"), ..windows() };
    let offers = offer::offers(&facts);
    assert!(offers.iter().all(|o| o.off_because == Some(offer::CLIPBOARD_WAITING)));
    assert_eq!(Action::from_name("clipboard"), Some(Action::Clipboard));
    assert!(!offers.iter().any(|o| o.action == Action::Clipboard), "never a driver button");
}

#[test]
fn old_install_records_offer_only_the_new_helper_until_its_own_confirmation() {
    let dir = scratch("old-helper", "windows");
    fs::write(
        dir.join(RECORD_FILE),
        r#"{"serial":"0.1.302","helper":true,"serial_next_start":false,"sign_in":false}"#,
    )
    .unwrap();
    assert!(record(&dir).helper);
    assert_eq!(wanted(&dir, Some(Guest::Windows)), [Part::ClipboardHelper]);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok ready"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), [Part::ClipboardHelper]);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok sign-in-v2"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), [Part::ClipboardHelper]);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok sign-in-v4"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), [Part::ClipboardHelper]);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok sign-in-v6"));
    assert_eq!(wanted(&dir, Some(Guest::Windows)), [Part::ClipboardHelper]);
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok sign-in-v8"));
    assert!(record(&dir).sign_in && wanted(&dir, Some(Guest::Windows)).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_late_tools_update_restarts_the_clipboard_in_the_interactive_session() {
    let install = clipboard_helper_files()[1].1;
    let resume = install.split_once("if ($reset -eq 0 -and").unwrap().1;
    assert!(install.find("Grant-Clipboard) -eq").unwrap() < install.find("$resume =").unwrap());
    assert!(resume.contains("GHRUN.TXT"));
    assert!(resume.contains("-UserId $desktop.UserName -LogonType Interactive -RunLevel Limited"));
    assert!(resume.contains("New-ScheduledTaskAction -Execute $program"));
    assert!(resume.contains("$_.SessionId -eq $desktop.SessionId -and $_.Path -eq $program"));
    assert!(resume.contains("finally { Unregister-ScheduledTask -TaskName $resume"));
    assert!(!resume.contains("-AtLogOn"));
    assert!(clipboard_helper_files()[0].1.contains("new Mutex(true, OneASession"));
}

#[test]
fn only_a_limited_desktop_task_can_retire_plain_legacy_osmose_shortcuts() {
    let files = clipboard_helper_files();
    let script = files[3].1;
    assert!(files[1].1.contains("-Action @($prepare,$action) -Trigger"));
    assert!(helper_script().contains("$task.Actions[-1].Execute -ne $osmose"));
    for guard in [
        "WindowsBuiltInRole]::Administrator",
        "GetFolderPath('Startup')",
        "GetFolderPath('DesktopDirectory')",
        "'GuesthouseOsmose.exe'",
        "'GuesthouseAppWindows.exe'",
        "ReparsePoint",
        "$link.Arguments -or $target -notin $targets",
        r"Guesthouse\Previous Startup",
    ] {
        assert!(script.find(guard).unwrap() < script.find("[IO.File]::Move").unwrap(), "{guard}");
    }
    assert!(script.contains("$old.SessionId -eq $session -and $old.Path -eq $target"));
    assert!(!script.contains("Remove-Item"));
    assert!(!script.contains("Start-Process"));
}

#[test]
fn osmose_is_replaced_and_runs_only_as_a_signed_in_user() {
    let install = clipboard_helper_files()[1].1;
    let stop = install.find("Stop-ScheduledTask").unwrap();
    let copy = install.find("Copy-Item -LiteralPath $sourceExe -Destination $exe").unwrap();
    let start = install.find("Register-ScheduledTask").unwrap();
    assert!(stop < copy && copy < start);
    for text in [
        "$exe = Join-Path $folder 'GuesthouseOsmose.exe'",
        "Get-FileHash -LiteralPath $exe",
        "New-ScheduledTaskTrigger -AtLogOn",
        "-GroupId 'S-1-5-32-545' -RunLevel Limited",
        "New-ScheduledTaskAction -Execute $exe",
    ] {
        assert!(install.contains(text), "{text}");
    }
    assert!(!install.contains("Start-Process"));
    assert!(helper_script().contains("$task.Principal.RunLevel -ne 'Limited'"));
    assert!(parse("guesthouse: clipboard-helper ok ready-v40").helper.is_none());
}

#[test]
fn a_closed_port_is_kept_with_the_version_the_guest_said_or_none() {
    let dir = scratch("port-version", "windows");
    keep_heard(&dir, &parse("guesthouse: clipboard-helper ok ready-v8"));
    keep_heard(&dir, &parse("guesthouse: clipboard-helper failed 0xportclosed-v8"));
    let kept = record(&dir);
    assert_eq!((kept.helper_version, kept.helper_failed.as_deref()), (8, Some("0xportclosed")));
    // An entry from before versions went with it: which one it put in is not known.
    let heard = parse("guesthouse: clipboard-helper failed 0xportclosed");
    assert_eq!(heard.helper, Some(Said::PortClosed { version: None }));
    keep_heard(&dir, &heard);
    assert_eq!(record(&dir).helper_version, 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_entry_says_the_versions_this_app_asks_for_and_only_known_ones_are_read() {
    let script = helper_script();
    assert!(script.contains(&format!("$version = {HELPER_WITHOUT_OSMOSE}\n")));
    assert!(script.contains(&format!("$version = {HELPER_WITH_OSMOSE}\n")));
    // The closed port is said only once the program, its Run key and Osmose were found in place.
    assert!(script.find("0xosmose").unwrap() < script.find("0xportclosed").unwrap());
    let version = |word: &str| match parse(&format!("guesthouse: clipboard-helper {word}")).helper {
        Some(Said::HelperIn { version, .. }) => Some(version),
        _ => None,
    };
    assert_eq!(version("ok ready"), Some(1));
    for known in 2..=HELPER_WITH_OSMOSE {
        assert_eq!(version(&format!("ok ready-v{known}")), Some(known));
        assert_eq!(version(&format!("ok sign-in-v{known}")), Some(known));
    }
    let newer = format!("ok ready-v{}", HELPER_WITH_OSMOSE + 1);
    for word in ["ok ready-v0", "ok ready-v1", "ok ready-v08", "ok ready-v+8", "ok ready8", &newer] {
        assert_eq!(version(word), None, "{word}");
    }
}

#[test]
fn a_port_that_opens_later_keeps_the_version_the_guest_said_and_never_this_apps() {
    let dir = scratch("port-open", "windows");
    let clipboard = |dir: &Path| wanted(dir, Some(Guest::Windows)).contains(&Part::ClipboardHelper);

    // Nothing recorded: there is no closed port to take back, and nothing is made up.
    keep_port_open(&dir);
    assert_eq!(record(&dir), Record::default());
    assert!(clipboard(&dir));

    // One that did not say its version is in once its port opens, and still to be replaced.
    keep_heard(&dir, &parse("guesthouse: clipboard-helper failed 0xportclosed"));
    keep_port_open(&dir);
    let kept = record(&dir);
    assert!(kept.helper && kept.helper_failed.is_none());
    assert_eq!(kept.helper_version, 0, "not known");
    assert!(clipboard(&dir));

    // One that says it is the newest is not sent again.
    keep_heard(&dir, &parse("guesthouse: clipboard-helper failed 0xportclosed-v8"));
    assert!(clipboard(&dir), "not while the port is shut");
    keep_port_open(&dir);
    assert_eq!(record(&dir).helper_version, 8);
    assert!(!clipboard(&dir));
    let _ = fs::remove_dir_all(&dir);
}
