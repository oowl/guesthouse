use super::*;
use crate::actions::desktop::{BOOT_LINE, DESKTOP_SCRIPT, SERIAL_FILE};
use crate::actions::identity_restart::RESTART_SCRIPT;
use crate::actions::tests::{machine, plain_task_context, with_driver_files, with_vm_running};
use crate::actions::{boot, run_action};
use crate::agent::GuestAgent;
use crate::context::Context;
use crate::guest_driver_store::{disc_path, record_version, recorded_version};
use crate::host_drives::system_drive::tests::chosen;
use crate::log::read_log;
use crate::remote_access::{Access, Service, write_access};
use crate::testing::Scratch;
use crate::vm_host::Stopped;
use crate::vm_host::stand_in::RecordingHost;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const VERSION: &str = "32.0.16.1742";
const RETAIL: &str = "617.42";
const BOTH_OFF: &str = "hibernation off\r\nfast startup off\r\n";
/// Every script of the guest's folder, so a start that would send one can.
const GUEST_SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/windows");
const PLACES: [&str; 2] = [r"C:\Program Files\Guesthouse\", r"C:\ProgramData\Guesthouse\"];

/// A Windows that answers by what it is asked, and keeps what that was in a word or two.
struct Windows {
    /// What it says of hibernation, each time it's asked.
    sleep: Mutex<Vec<&'static str>>,
    /// What the driver's copy says of itself, first and once Windows has restarted.
    store: Mutex<Vec<&'static str>>,
    /// What the comparison of the driver's files says.
    files: &'static str,
    display: &'static str,
    signed_in: bool,
    serial: PathBuf,
    asked: Mutex<Vec<(String, String)>>,
}

impl Windows {
    fn answer(&self, script: &str) -> (String, String) {
        let next = |answers: &Mutex<Vec<&'static str>>| {
            let mut left = answers.lock().unwrap();
            if left.len() > 1 { left.remove(0) } else { left.first().copied().unwrap_or_default() }
        };
        let say = |what: &str, answer: &str| (what.to_owned(), answer.to_owned());
        if script.contains("HiberbootEnabled") {
            say("hibernation?", next(&self.sleep))
        } else if script == RESTART_SCRIPT {
            OpenOptions::new().append(true).open(&self.serial).unwrap().write_all(BOOT_LINE).unwrap();
            say("restart", "restarting")
        } else if script.contains("function Protect-Folder") {
            let alone = script.starts_with(ALSO_STARTS_PC) && !script.contains("function Move-LeftPassword");
            say(if alone { "own folders" } else { "folders and sign-in" }, "")
        } else if script.contains("function Test-LivesInOld") {
            let alone = script.starts_with(ALSO_STARTS_PC);
            say(if alone { "own tools" } else { "tools and the older folder" }, "tools current")
        } else if let Some(sent) = script.strip_prefix("[IO.File]::WriteAllBytes('") {
            let path = sent.split('\'').next().unwrap();
            let own = PLACES.iter().find_map(|place| path.strip_prefix(place));
            let what = own.map_or_else(|| format!("PUT {path}"), |name| format!("own {name}"));
            say(&what, "file placed")
        } else if script.contains("'store launched'") {
            say(if script.contains("Register-ScheduledTask") { "copy with a task" } else { "copy" }, {
                "store launched"
            })
        } else if script.starts_with("Get-Content") {
            say("copy?", next(&self.store))
        } else if script == "'agent up'" {
            say("agent?", "agent up")
        } else if script == DESKTOP_SCRIPT {
            say("desktop?", if self.signed_in { "3" } else { "0" })
        } else if script.contains("Win32_ComputerSystem") {
            say("anyone?", if self.signed_in { "" } else { "nobody signed in" })
        } else if script.contains("function Get-Difference") && script.contains(" -Compare ") {
            say("files?", self.files)
        } else if script.contains("Win32_VideoController") {
            say("gpu?", "gpu working 1")
        } else if script.contains("DEVPKEY") {
            say("display driver?", self.display)
        } else if script.contains("Invoke-SessionScript") {
            let name = script.split("Guesthouse\\").nth(2).unwrap().split('\'').next().unwrap();
            let apply = name == "apply-display.ps1";
            say(name, if apply { "screen basic 1920x1080 64 hdr 0" } else { "screen 1920x1080" })
        } else if script.contains("WebClient") {
            say(if script.starts_with(ALSO_STARTS_PC) { "share" } else { "share and its limit" }, "mapped")
        } else {
            (format!("OTHER {}", script.chars().take(300).collect::<String>()), String::new())
        }
    }
}

impl GuestAgent for Windows {
    fn ask(&self, _end: &crate::guest_end::GuestEnd, _token: &str, script: &str, _seconds: u64) -> String {
        let (what, answer) = self.answer(script);
        self.asked.lock().unwrap().push((what, script.to_owned()));
        answer
    }
}

struct Rig {
    context: Context,
    machine: Machine,
    windows: Arc<Windows>,
    host: RecordingHost,
}

/// A machine with everything set that a start does something about in the Windows of an image, whose
/// Windows has the driver's copy already.
fn rig(scratch: &Scratch, change: impl FnOnce(&mut Windows)) -> Rig {
    let mut context = plain_task_context(scratch);
    for entry in fs::read_dir(GUEST_SCRIPTS).unwrap().flatten() {
        if entry.path().is_file() {
            let to = scratch.write(&format!("program/guest/{}", entry.file_name().display()), "");
            fs::copy(entry.path(), to).unwrap();
        }
    }
    scratch.write(&format!("program/guest/{}", super::super::guest_tools::FILES[0]), "the service");
    let compare = fs::read_to_string(scratch.path("program/guest/nv-files.ps1")).unwrap();
    with_driver_files(scratch, &context);
    scratch.write("program/guest/nv-files.ps1", compare);
    let inf = driver_folder(&context).join("nv_dispi.inf");
    let files = fs::read_to_string(&inf).unwrap();
    fs::write(&inf, format!("[Version]\nDriverVer = 01/01/2026, {VERSION}\n{files}")).unwrap();
    let disc = disc_path(&context, VERSION);
    fs::create_dir_all(disc.parent().unwrap()).unwrap();
    fs::write(disc, "disc").unwrap();
    let run_folder = context.run_folder(None);
    fs::create_dir_all(&run_folder).unwrap();
    let serial = run_folder.join(SERIAL_FILE);
    fs::write(&serial, BOOT_LINE).unwrap();
    with_vm_running(&context);
    let mut windows = Windows {
        sleep: Mutex::new(vec![BOTH_OFF]),
        store: Mutex::new(vec!["store current 32.0.16.1742"]),
        files: "differs 0",
        display: "device missing",
        signed_in: true,
        serial,
        asked: Mutex::default(),
    };
    change(&mut windows);
    let windows = Arc::new(windows);
    context.agent = windows.clone();
    let machine = Machine {
        system_drive: chosen(),
        share: scratch.path("shared").display().to_string(),
        auto_snapshot: Some(true),
        ..machine(&context)
    };
    fs::create_dir_all(&machine.share).unwrap();
    fs::create_dir_all(machine.windows_folder(&context)).unwrap();
    machine.save(&context).unwrap();
    crate::agent::make_token(&context, &machine).unwrap();
    let mut access = Access::default();
    access.set(Service::RemoteDesktop, true);
    write_access(&context, &machine, &access).unwrap();
    record_version(&context, &machine, VERSION).unwrap();
    Rig { context, machine, windows, host: RecordingHost::default() }
}

impl Rig {
    fn boot(&self) -> (Result<()>, String) {
        let mut task = Task::new(&self.context, &self.host, "start", self.machine.clone());
        let booted = boot(&mut task);
        (booted, task.error)
    }

    /// What was asked, in order.
    fn asked(&self) -> Vec<String> {
        self.windows.asked.lock().unwrap().iter().map(|(what, _)| what.clone()).collect()
    }

    fn forget_the_copy(&self) {
        fs::remove_file(crate::guest_driver_store::record_file(&self.context, &self.machine)).unwrap();
    }
}

/// The whole of what a start does in a Windows on a drive, in order. Anything a start does more, now or
/// later, fails here until somebody has thought about it.
#[test]
fn a_start_asks_about_hibernation_first_and_then_only_looks_after_its_own() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |_| {});
    let (booted, error) = rig.boot();
    assert_eq!((booted, error.as_str()), (Ok(()), ""));
    assert_eq!(
        rig.asked(),
        [
            "hibernation?",
            "own folders",
            "own tools",
            "desktop?",
            "gpu?",
            "display driver?",
            "own apply-display.ps1",
            "apply-display.ps1",
            "own display.ps1",
            "display.ps1",
            "own apply-display.ps1",
            "apply-display.ps1",
            "share",
            "own nv-files.txt",
            "files?",
        ]
    );
    assert_eq!(rig.host.said(), ["start gpu"]);
    let state = crate::display::read_state(&rig.context, &rig.machine);
    assert!(state.reason.contains("basic display"), "it says why the screen is plain: {}", state.reason);
}

/// A PC's Windows asks for a password or PIN, so this is how most of its starts go.
#[test]
fn a_windows_that_waits_for_a_sign_in_is_left_on_with_its_desktop_owed() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |windows| windows.signed_in = false);
    let (booted, error) = rig.boot();
    assert_eq!(booted, Ok(()));
    assert!(error.contains("waiting for someone to sign in"), "{error}");
    let mut asked = rig.asked();
    asked.dedup();
    assert_eq!(
        asked,
        [
            "hibernation?",
            "own folders",
            "own tools",
            "desktop?",
            "anyone?",
            "gpu?",
            "own nv-files.txt",
            "files?"
        ]
    );
    assert_eq!(rig.host.said(), ["start gpu"]);
}

/// The same Windows and settings with a disk image, so the test above can't pass for want of anything a
/// start would do.
#[test]
fn a_machine_with_an_image_starts_as_it_always_did() {
    let scratch = Scratch::new();
    let mut rig = rig(&scratch, |_| {});
    rig.machine.system_drive = None;
    crate::agent::make_token(&rig.context, &rig.machine).unwrap();
    let _ = rig.boot();
    let asked = rig.asked();
    assert!(!asked.contains(&"hibernation?".to_owned()), "{asked:?}");
    for own in ["folders and sign-in", "copy with a task", "share and its limit"] {
        assert!(asked.contains(&own.to_owned()), "{own} in {asked:?}");
    }
    assert!(asked.iter().any(|what| what.starts_with("OTHER ")), "NVIDIA's profiles and the rest: {asked:?}");
}

#[test]
fn with_hibernation_on_or_no_clear_answer_nothing_goes_in_and_windows_is_shut_down() {
    for (said, found) in [
        ("hibernation on\r\nfast startup on\r\n", "has hibernation and Fast Startup on"),
        ("hibernation on\r\nfast startup off\r\n", "has hibernation on"),
        ("hibernation unknown\r\nfast startup on\r\n", "has Fast Startup on"),
        ("hibernation unknown\r\nfast startup off\r\n", "did not say whether"),
        ("hibernation off\r\n", "did not say whether"),
        ("Access is denied.\r\n", "did not say whether"),
    ] {
        let scratch = Scratch::new();
        let rig = rig(&scratch, |windows| windows.sleep = Mutex::new(vec![said]));
        // Neither a new token nor the driver's copy, which both are due.
        rig.forget_the_copy();
        let next = crate::token_change::next_token_file(&rig.context, &rig.machine);
        fs::write(&next, "0123456789abcdef0123456789abcdef\n").unwrap();
        let (booted, _) = rig.boot();
        let why = booted.unwrap_err().0;
        assert!(why.contains(found), "{said:?}: {why}");
        assert!(why.contains("powercfg /hibernate off") && why.contains("as administrator"), "{why}");
        assert!(why.contains("nothing was put in it"), "{why}");
        assert_eq!(rig.asked(), ["hibernation?"], "{said:?}");
        assert_eq!(rig.host.said(), ["start gpu", "stop 30"], "asked to shut down again");
        assert!(next.exists(), "the token's change waits");
        assert!(read_log(&rig.context).contains("start from a drive: Windows said"), "{said:?}");
    }
}

#[test]
fn a_silent_agent_is_asked_again_and_then_not_trusted() {
    let scratch = Scratch::new();
    let late = rig(&scratch, |windows| windows.sleep = Mutex::new(vec!["", "", BOTH_OFF]));
    assert_eq!(late.boot().0, Ok(()));
    assert_eq!(late.asked()[..4], ["hibernation?", "hibernation?", "hibernation?", "own folders"]);

    let scratch = Scratch::new();
    let silent = rig(&scratch, |windows| windows.sleep = Mutex::new(vec![""]));
    assert!(silent.boot().0.unwrap_err().0.contains("did not say whether"));
    assert_eq!(silent.asked(), ["hibernation?"; HIBERNATION_ASKS as usize]);
    assert_eq!(silent.host.said(), ["start gpu", "stop 30"]);
}

#[test]
fn the_first_start_copies_the_driver_leaves_nothing_for_a_boot_and_restarts_once() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |windows| {
        windows.store =
            Mutex::new(vec!["store copying", "store replaced 32.0.16.1742", "store current 32.0.16.1742"]);
    });
    rig.forget_the_copy();
    let (booted, error) = rig.boot();
    assert_eq!((booted, error.as_str()), (Ok(()), ""));
    assert_eq!(
        rig.asked()[..12],
        [
            "hibernation?",
            "own folders",
            "own tools",
            "own nv-store.ps1",
            "copy",
            "copy?",
            "copy?",
            "restart",
            "agent?",
            "copy",
            "copy?",
            "desktop?",
        ]
    );
    let asked = rig.windows.asked.lock().unwrap();
    for (_, launch) in asked.iter().filter(|(what, _)| what == "copy") {
        assert!(launch.contains(" -NoQueue"), "{launch}");
        assert!(!launch.contains("New-ScheduledTask"), "{launch}");
        assert!(launch.contains("Unregister-ScheduledTask -TaskName 'gpupv-nv-store'"), "{launch}");
    }
    assert_eq!(recorded_version(&rig.context, &rig.machine).as_deref(), Some(VERSION));
}

#[test]
fn a_first_copy_that_fails_says_that_programs_find_no_gpu() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |windows| {
        windows.store = Mutex::new(vec!["store no room 900 MB free, 2100 MB needed"]);
    });
    rig.forget_the_copy();
    let (booted, error) = rig.boot();
    assert_eq!(booted, Ok(()));
    assert!(error.starts_with(super::super::nv_store::NO_COPY_YET), "{error}");
    assert!(error.contains("900 MB free"), "{error}");
    assert!(!rig.asked().contains(&"restart".to_owned()));
}

#[test]
fn drivers_files_that_differ_are_said_with_the_version_to_install_and_the_start_succeeds() {
    let scratch = Scratch::new();
    let several = rig(&scratch, |windows| {
        windows.files = "missing System32\\one.dll\r\nother System32\\two.dll\r\ndiffers 2\r\n";
    });
    let (booted, error) = several.boot();
    assert_eq!(booted, Ok(()));
    assert!(error.contains("may not find the GPU: 2 files of NVIDIA's driver 617.42"), "{error}");
    assert!(error.ends_with("install NVIDIA's driver 617.42 there."), "{error}");
    assert_eq!(several.host.said(), ["start gpu"], "the VM stays on");
    assert!(read_log(&several.context).contains("other System32\\two.dll"), "the log names them");
    let asked = several.windows.asked.lock().unwrap();
    let compare = &asked.iter().find(|(what, _)| what == "files?").unwrap().1;
    assert!(
        compare.ends_with(r"} 'C:\ProgramData\Guesthouse\nv-files.txt' -Compare -Driver '32.0.16.1742'"),
        "{compare}"
    );
    assert!(driver_note(1, RETAIL).contains(": 1 file of NVIDIA's driver 617.42"));

    // A Windows that doesn't answer is not told to change its driver.
    let scratch = Scratch::new();
    let silent = rig(&scratch, |windows| windows.files = "");
    assert_eq!(silent.boot(), (Ok(()), String::new()));
    assert!(read_log(&silent.context).contains("driver files: compared with"));
}

#[test]
fn a_display_driver_that_is_there_is_used_and_never_sent() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |windows| windows.display = "device working");
    assert_eq!(rig.boot().0, Ok(()));
    let asked = rig.windows.asked.lock().unwrap();
    for (what, script) in asked.iter() {
        assert!(!what.starts_with("OTHER ") && !what.starts_with("PUT "), "{what}");
        assert!(!script.contains("sign-and-install") && !script.contains("pnputil"), "{what}");
    }
}

/// A task added later is refused for such a machine until somebody adds it to the list.
#[test]
fn only_the_tasks_on_the_list_run_and_the_rest_are_refused_in_words() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |_| {});
    for (action, what) in [
        ("take_snapshot", "A snapshot can't be taken"),
        ("go_back", "It can't go back to a snapshot"),
        ("delete_snapshot", "A snapshot can't be deleted"),
        ("grow", "Its disk can't grow"),
        ("install", "Windows can't be installed again"),
        ("export", "It can't be exported"),
        ("duplicate", "It can't be duplicated"),
        ("install_display", "Guesthouse's display driver can't be put in Windows"),
        (crate::remote_access::APPLY_TASK, "Remote Desktop and SSH can't be set in Windows"),
        (super::super::RECIPE_TASK, "A recipe can't be run in Windows"),
        (super::super::LEAN_TASK, "Windows can't be made lean"),
        (super::super::SCAN_ALL_TASK, "What Defender scans can't be changed"),
        (super::super::clean_state::REFRESH_CLEAN_TASK, "Its clean state can't be refreshed"),
        ("a_task_of_next_year", "The task a_task_of_next_year can't be done"),
    ] {
        let mut task = Task::new(&rig.context, &rig.host, action, rig.machine.clone());
        let why = run_action(&mut task, &["1".to_owned()]).unwrap_err().0;
        assert!(why.starts_with(&format!("{what}, as this machine starts from a drive")), "{action}: {why}");
        assert!(why.ends_with("Set it back to its image first."), "{action}: {why}");
    }
    assert!(rig.asked().is_empty() && rig.host.said().is_empty(), "nothing was begun");
    for action in ALLOWED {
        assert_eq!(refuse_task(&rig.machine, action), Ok(()), "{action}");
    }
    let image = Machine { system_drive: None, ..rig.machine.clone() };
    assert_eq!(refuse_task(&image, "take_snapshot"), Ok(()));
}

#[test]
fn a_stop_goes_to_the_host_which_gives_such_a_windows_its_time() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |_| {});
    *rig.host.stop_answer.lock().unwrap() = Some(Ok(Stopped::Cleanly));
    let mut task = Task::new(&rig.context, &rig.host, "stop", rig.machine.clone());
    assert_eq!(run_action(&mut task, &[]), Ok(()));
    assert!(rig.host.said()[0].starts_with("stop "), "{:?}", rig.host.said());
}

/// What follows a start of an image's Windows, once its desktop is up.
#[test]
fn nothing_that_follows_a_start_changes_such_a_windows() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |_| {});
    let mut task = Task::new(&rig.context, &rig.host, "start", rig.machine.clone());
    crate::lean::write_lean(&rig.context, &rig.machine, true).unwrap();
    super::super::recipe::after_start(&mut task);
    super::super::lean::after_start(&mut task);
    super::super::scan_exclusions::after_start(&mut task);
    assert!(rig.asked().is_empty(), "{:?}", rig.asked());
    assert_eq!(task.error, "");
}

/// Its record is of the image's disk, which this start said nothing about.
#[test]
fn a_start_from_a_drive_leaves_the_automatic_snapshots_and_their_record_alone() {
    let scratch = Scratch::new();
    let rig = rig(&scratch, |_| {});
    assert!(!crate::auto_snapshot::applies_to(&rig.machine) && !crate::auto_snapshot::can_take(&rig.machine));
    let folder = rig.machine.folder(&rig.context);
    let record = folder.join(crate::auto_snapshot::record::RECORD_FILE);
    let mut task = Task::new(&rig.context, &rig.host, "start", rig.machine.clone());
    crate::auto_snapshot::before_start(&mut task);
    crate::auto_snapshot::start_succeeded(&task);
    assert!(!Path::new(&record).exists());
    assert_eq!(task.auto.note, "");
}
