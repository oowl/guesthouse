use super::*;
use crate::actions::tests::{FakeClock, machine, plain_task_context};
use crate::agent::GuestAgent;
use crate::context::Context;
use crate::display::stand_in::{fake_daemon, fake_package};
use crate::display::{SCREEN_HDR_PREF, ScreenHdr, read_state};
use crate::machine::Machine;
use crate::settings::write_prefs;
use crate::testing::Scratch;
use crate::text::base64_decode;
use crate::vm_host::stand_in::RecordingHost;
use guesthouse_daemon::display_note::write_note;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const DAEMON_PID: u32 = 77;
const INSTALLED: &str = "Added driver packages:  1\nupdate True error 0 reboot False\n\
                         OK CM_PROB_NONE RDPUDD Chained DD ROOT\\DISPLAY\\0000\n";
const NEEDS_A_RESTART: &str = "Added driver packages:  1\nupdate True error 0 reboot True\n\
                               OK CM_PROB_NONE RDPUDD Chained DD ROOT\\DISPLAY\\0000\n";
const REFUSED: &str = "Added driver packages:  0\nupdate False error 5 reboot False\n";
const ON_DRIVER: &str = "screen ours 1920x1080 144 hdr 0\n";
const ON_BASIC: &str = "screen basic 1920x1080 64 hdr 0\n";
const AT_180: &str = "screen ours 1920x1080 180 hdr 0\n";
/// The settings the driver ships with.
const SHIPPED_SETTINGS: &str = include_str!("../../../../guest/drivers/windows-display/vdd_settings.xml");

/// A guest that answers by what it's asked, so a test can say how Windows behaves.
struct Guest {
    run_folder: PathBuf,
    device: Mutex<&'static str>,
    install: &'static str,
    screen: Mutex<&'static str>,
    /// Whether frames come once the driver has been told to take over.
    sends_frames: AtomicBool,
    /// Whether a frame lands on the ring, which is open either way.
    lands_frames: AtomicBool,
    /// Files sent to the guest get lost on the way.
    loses_uploads: AtomicBool,
    /// What the driver's control device answers, and whether Windows then shows 180 Hz.
    control: Mutex<&'static str>,
    /// What the guest says it has in the driver's folder, as Guesthouse Tools' setup leaves it.
    folder: Mutex<String>,
    asked: Mutex<Vec<String>>,
}

impl Guest {
    fn new(context: &Context, device: &'static str, install: &'static str, sends_frames: bool) -> Arc<Self> {
        Arc::new(Self {
            run_folder: context.run_folder(None),
            device: Mutex::new(device),
            install,
            screen: Mutex::new(if device == "working" { ON_DRIVER } else { ON_BASIC }),
            sends_frames: AtomicBool::new(sends_frames),
            lands_frames: AtomicBool::new(true),
            loses_uploads: AtomicBool::new(false),
            control: Mutex::new("sent"),
            folder: Mutex::default(),
            asked: Mutex::default(),
        })
    }

    fn asked_for(&self, words: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|script| script.contains(words)).count()
    }

    /// How many times the driver's installer ran. Sending its file names it too, and is not a run.
    fn installs(&self) -> usize {
        let run = format!("& '{}' ", guest_file("sign-and-install.ps1"));
        self.asked.lock().unwrap().iter().filter(|script| script.starts_with(&run)).count()
    }

    /// How many times a file was written to this place in the driver's folder.
    fn sent(&self, inside: &str) -> usize {
        self.asked_for(&format!("WriteAllBytes('{}'", guest_file(inside)))
    }

    /// Whether this asks for a script of Guesthouse's folder to be run on the user's desktop.
    fn is_for_the_desktop(asked: &str, script: &str) -> bool {
        asked.lines().any(|line| {
            line.contains("Invoke-SessionScript") && line.contains(&format!("'{}'", in_program(script)))
        })
    }

    fn show_frames(&self) {
        let note = ScreenNote { width: 1920, height: 1080, hdr: false, daemon: DAEMON_PID, frames: false };
        let note = ScreenNote { frames: self.lands_frames.load(Ordering::Relaxed), ..note };
        let shown = self.sends_frames.load(Ordering::Relaxed).then_some(note);
        write_note(&self.run_folder, shown).unwrap();
    }
}

impl GuestAgent for Guest {
    fn ask(&self, _end: &crate::guest_end::GuestEnd, _token: &str, script: &str, _seconds: u64) -> String {
        self.asked.lock().unwrap().push(script.to_owned());
        if script.contains("idd\\") && self.loses_uploads.load(Ordering::Relaxed) {
            return String::new();
        }
        if script.contains("Get-FileHash") {
            return self.folder.lock().unwrap().clone();
        }
        if script.contains("DriverControl") {
            let answer = *self.control.lock().unwrap();
            if answer == "sent" {
                *self.screen.lock().unwrap() = AT_180;
            }
            if answer.is_empty() { String::new() } else { format!("settings saved\nmodes {answer}") }
        } else if script.contains("WriteAllBytes") {
            let sent = script.split('\'').nth(3).and_then(base64_decode).unwrap_or_default();
            self.asked.lock().unwrap().push(String::from_utf8_lossy(&sent).into_owned());
            "file placed".to_owned()
        } else if script.contains("New-Item") {
            "placed".to_owned()
        } else if script.contains("DEVPKEY") {
            format!("device {}", self.device.lock().unwrap())
        } else if script.contains("sign-and-install") {
            if self.install != REFUSED {
                *self.device.lock().unwrap() = "working";
            }
            self.install.to_owned()
        } else if script.contains("install-take-over") {
            *self.screen.lock().unwrap() = ON_DRIVER;
            self.show_frames();
            String::new()
        } else if script.contains("take it out") {
            *self.device.lock().unwrap() = "missing";
            *self.screen.lock().unwrap() = ON_BASIC;
            "removed".to_owned()
        } else if Self::is_for_the_desktop(script, "apply-display.ps1") {
            self.show_frames();
            (*self.screen.lock().unwrap()).to_owned()
        } else if Self::is_for_the_desktop(script, "display.ps1") {
            "screen 1920x1080".to_owned()
        } else {
            String::new()
        }
    }
}

/// What a boot does, as the tests run it.
fn boot_display(task: &mut Task) -> Result<()> {
    set_up_display(task);
    Ok(())
}

fn apply_settings(task: &mut Task) -> Result<()> {
    apply_display(task);
    Ok(())
}

fn install_again(task: &mut Task) -> Result<()> {
    install_display(task);
    Ok(())
}

struct Rig {
    scratch: Scratch,
    context: Context,
    machine: Machine,
}

impl Rig {
    fn new() -> Self {
        let scratch = Scratch::new();
        let context = plain_task_context(&scratch);
        scratch.write("program/guest/display.ps1", "what the session sees");
        scratch.write("program/guest/display-remove.ps1", "take it out");
        let machine = machine(&context);
        crate::agent::make_token(&context, &machine).unwrap();
        fs::create_dir_all(context.run_folder(None)).unwrap();
        fake_daemon(&context, DAEMON_PID);
        Self { scratch, context, machine }
    }

    fn with(mut self, guest: impl FnOnce(&Context) -> Arc<Guest>) -> (Self, Arc<Guest>) {
        let guest = guest(&self.context);
        self.context.agent = guest.clone();
        (self, guest)
    }

    fn say_this_build_is_in(&self, id: &str) {
        let state =
            DisplayState { driver: Driver::Installed, package: id.to_owned(), ..DisplayState::default() };
        write_state(&self.context, &self.machine, &state).unwrap();
    }

    fn run(&self, action: fn(&mut Task) -> Result<()>) -> DisplayState {
        let host = RecordingHost::default();
        let mut task = Task::new(&self.context, &host, "start", self.machine.clone());
        action(&mut task).unwrap();
        read_state(&self.context, &self.machine)
    }
}

#[test]
fn a_machine_with_no_driver_gets_it_and_ends_up_on_our_display() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    let state = rig.run(boot_display);
    assert_eq!(state.driver, Driver::Installed);
    assert_eq!(state.package, "build 1");
    assert_eq!(state.reason, "");
    assert!(state.running.unwrap().on_driver);
    assert_eq!(guest.installs(), 1);
}

/// Beside the package, as its catalog lists what is in `pkg` and would not match with more in there.
#[test]
fn both_licences_go_to_the_guest_and_neither_into_the_signed_folder() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.run(boot_display);
    for licence in ["LICENSE", "LICENSE-MS-PL"] {
        assert_eq!(guest.sent(licence), 1, "{licence}");
        assert_eq!(guest.sent(&format!("pkg\\{licence}")), 0, "{licence}");
    }
}

/// The machine has a Windows account of its own, and still nothing that is asked depends on whose session
/// is there: whoever signs in gets the display.
#[test]
fn an_install_leaves_the_take_over_for_later_and_the_desktop_gets_the_mode_now() {
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    rig.machine.user = "Quillan".to_owned();
    fake_package(&rig.scratch, "build 1");
    rig.run(boot_display);
    let left = format!("& '{}' 1920 1080 144", guest_file("install-take-over.ps1"));
    let asked = guest.asked.lock().unwrap();
    let at = asked.iter().position(|script| *script == left).expect("the take-over at this machine's mode");
    let applied = |script: &String| Guest::is_for_the_desktop(script, "apply-display.ps1");
    assert!(asked[at..].iter().any(applied), "this boot has the mode set by the other script, after it");
    for script in asked.iter() {
        for picks_somebody in ["-UserId", "explorer", "Quillan"] {
            assert!(!script.contains(picks_somebody), "{picks_somebody} in {script}");
        }
    }
}

#[test]
fn a_build_with_no_driver_stays_on_the_basic_display_and_says_so() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    let state = rig.run(boot_display);
    assert_eq!(state.driver, Driver::Absent);
    assert!(state.reason.contains("no display driver"));
    assert!(!state.running.unwrap().on_driver);
    assert_eq!(guest.asked_for("sign-and-install"), 0);
}

#[test]
fn an_install_that_fails_leaves_the_basic_display_and_the_reason() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", REFUSED, true));
    fake_package(&rig.scratch, "build 1");
    let state = rig.run(boot_display);
    assert_eq!(state.driver, Driver::Failed);
    assert!(state.reason.contains("did not install"));
    assert!(!state.running.unwrap().on_driver);
    assert_eq!(guest.asked_for("take it out"), 1);
}

#[test]
fn a_build_that_failed_isnt_tried_at_every_start_but_can_be_asked_for() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", REFUSED, true));
    fake_package(&rig.scratch, "build 1");
    rig.run(boot_display);
    rig.run(boot_display);
    assert_eq!(guest.installs(), 1);
    rig.run(install_again);
    assert_eq!(guest.installs(), 2);
    fake_package(&rig.scratch, "build 2");
    rig.run(boot_display);
    assert_eq!(guest.installs(), 3, "build 2 has not failed yet");
}

#[test]
fn a_driver_that_sends_no_picture_is_taken_out_so_the_vm_stays_usable() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, false));
    fake_package(&rig.scratch, "build 1");
    let state = rig.run(boot_display);
    assert_eq!(state.driver, Driver::Failed);
    assert!(state.reason.contains("sent no picture"));
    assert_eq!(guest.asked_for("take it out"), 1);
    assert!(!state.running.unwrap().on_driver);
}

/// A Windows on a drive of this PC has the driver its own setup gave it, or none.
#[test]
fn a_drives_windows_is_shown_as_it_is_and_its_driver_never_put_in_changed_or_taken_out() {
    for (device, frames, driver, says) in [
        ("missing", true, Driver::Absent, "no Guesthouse display driver"),
        ("broken", true, Driver::Absent, "does not work"),
        ("working", true, Driver::Installed, ""),
        ("working", false, Driver::Installed, "It is left there"),
    ] {
        let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, device, INSTALLED, frames));
        fake_package(&rig.scratch, "build 2");
        rig.machine.system_drive = crate::host_drives::system_drive::tests::chosen();
        fs::create_dir_all(rig.machine.windows_folder(&rig.context)).unwrap();
        crate::agent::make_token(&rig.context, &rig.machine).unwrap();
        let before = rig.machine.folder(&rig.context).join("display.json");
        // 180 Hz, which the driver's own settings don't have.
        rig.machine.refresh_hz = 180;
        let state = rig.run(boot_display);
        let said = format!("{} {}", state.reason, state.note);
        assert_eq!(state.driver, driver, "{device}: {said}");
        assert!(said.contains(says), "{device}: {said}");
        for script in ["sign-and-install", "take it out", "DriverControl", "install-take-over"] {
            assert_eq!(guest.asked_for(script), 0, "{device}: {script}");
        }
        assert!(!before.exists(), "what is known of the image's Windows is kept apart");
        // Asked for from the app's page as well, which only looks again.
        rig.run(apply_settings);
        assert_eq!(guest.asked_for("DriverControl") + guest.asked_for("sign-and-install"), 0, "{device}");
    }
}

#[test]
fn a_driver_that_was_in_and_doesnt_come_up_is_said_too() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    *guest.screen.lock().unwrap() = ON_BASIC;
    let state = rig.run(boot_display);
    assert!(state.reason.contains("did not come up"));
    assert_eq!(guest.asked_for("take it out"), 1);
}

#[test]
fn a_working_driver_is_left_alone_and_a_newer_build_goes_on_it() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    rig.run(boot_display);
    assert_eq!(guest.asked_for("sign-and-install"), 0);
    fake_package(&rig.scratch, "build 2");
    assert_eq!(rig.run(boot_display).package, "build 2");
    assert_eq!(guest.installs(), 1);
}

#[test]
fn hdr_only_reaches_windows_on_a_screen_that_can_show_it() {
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.machine.hdr = true;
    let state = rig.run(apply_settings);
    assert_eq!(guest.asked_for("$hdr = 0"), 1);
    assert_eq!(guest.asked_for("$hdr = 1"), 0);
    assert!(state.note.contains("can't tell"), "{}", state.note);
    let shows = json!({SCREEN_HDR_PREF: ScreenHdr::Shows.word()});
    write_prefs(&rig.context, shows.as_object().unwrap().clone()).unwrap();
    rig.run(apply_settings);
    assert_eq!(guest.asked_for("$hdr = 1"), 1);
}

#[test]
fn what_windows_really_gave_is_kept_and_the_gap_is_said() {
    let (mut rig, _guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.machine.refresh_hz = 200;
    let state = rig.run(boot_display);
    assert_eq!(state.running.unwrap().hz, 144);
    assert!(state.note.contains("no mode at 1920x1080 and 200 Hz"), "{}", state.note);
}

/// What the driver was given to save, from the script that offered it a mode.
fn offered_settings(guest: &Guest) -> String {
    let asked = guest.asked.lock().unwrap();
    let script = asked.iter().find(|script| script.contains("DriverControl")).unwrap();
    let data = script.split('\'').nth(1).and_then(base64_decode).unwrap();
    String::from_utf8(data).unwrap()
}

#[test]
fn a_rate_the_driver_lacks_is_given_to_it_and_windows_takes_it() {
    for action in [boot_display, apply_settings] {
        let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
        fake_package(&rig.scratch, "build 1");
        rig.say_this_build_is_in("build 1");
        rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
        rig.machine.refresh_hz = 180;
        let state = rig.run(action);
        assert_eq!(guest.asked_for("DriverControl"), 1);
        assert_eq!(guest.asked_for("x1080x180,"), 1, "the command has the new mode");
        assert!(offered_settings(&guest).contains("<g_refresh_rate>180</g_refresh_rate>"));
        assert_eq!(guest.asked_for("$modeWait = 15"), 1, "Windows gets time to show it");
        assert_eq!(
            guest.asked_for("apply-display.ps1' -Seconds 60"),
            1,
            "with that much more for the script"
        );
        assert_eq!(state.running.unwrap().hz, 180);
        assert_eq!(state.note, "");
    }
}

#[test]
fn only_a_wait_for_a_new_mode_makes_the_apply_longer() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
    rig.run(boot_display);
    assert_eq!(guest.asked_for("$modeWait = 0"), 1);
    assert_eq!((guest.asked_for("-Seconds 45"), guest.asked_for("-Seconds 60")), (1, 0));
}

#[test]
fn a_rate_is_offered_once_and_again_after_the_driver_goes_in_anew() {
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
    // The driver takes the modes, and Windows still shows none at this rate.
    *guest.control.lock().unwrap() = "sent, and Windows shows nothing new";
    rig.machine.refresh_hz = 180;
    for _ in 0..2 {
        let state = rig.run(boot_display);
        assert_eq!(state.offered_hz, 180);
        assert!(state.note.contains("no mode at 1920x1080 and 180 Hz"), "{}", state.note);
    }
    assert_eq!(guest.asked_for("DriverControl"), 1, "the second start asks nothing more of the driver");
    assert_eq!(guest.asked_for("$modeWait = 15"), 1);
    fake_package(&rig.scratch, "build 2");
    rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
    assert_eq!(rig.run(boot_display).package, "build 2");
    assert_eq!(guest.asked_for("DriverControl"), 2, "its install put the shipped settings back");
}

#[test]
fn an_offer_the_guest_never_answered_is_made_again() {
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
    *guest.control.lock().unwrap() = "";
    rig.machine.refresh_hz = 180;
    assert_eq!(rig.run(apply_settings).offered_hz, 0);
    *guest.control.lock().unwrap() = "sent";
    assert_eq!(rig.run(apply_settings).running.unwrap().hz, 180);
    assert_eq!(guest.asked_for("DriverControl"), 2);
}

#[test]
fn a_driver_that_has_sent_no_picture_is_not_asked_to_take_its_monitor_away() {
    let clock = Arc::new(FakeClock::default());
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, false));
    rig.context.clock = clock;
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
    rig.machine.refresh_hz = 180;
    let state = rig.run(apply_settings);
    assert_eq!(guest.asked_for("DriverControl"), 0);
    assert_eq!(state.offered_hz, 0, "it's offered once there's a picture");
    assert_eq!(state.note, NOT_CONFIRMED);
}

#[test]
fn a_rate_the_driver_has_is_not_given_again() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
    *guest.screen.lock().unwrap() = "screen ours 1920x1080 60 hdr 0\n";
    let state = rig.run(apply_settings);
    assert_eq!(guest.asked_for("DriverControl"), 0, "144 Hz is one it ships with");
    assert!(state.note.contains("no mode at 1920x1080 and 144 Hz"), "{}", state.note);
}

#[test]
fn a_driver_that_cant_be_told_keeps_the_rate_for_its_next_start_and_the_gap_is_said() {
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    rig.scratch.write("program/display-driver/vdd_settings.xml", SHIPPED_SETTINGS);
    *guest.control.lock().unwrap() = "not opened, error 5";
    rig.machine.refresh_hz = 180;
    let state = rig.run(apply_settings);
    assert!(offered_settings(&guest).contains("<g_refresh_rate>180</g_refresh_rate>"));
    assert_eq!(guest.asked_for("$modeWait = 15"), 0, "nothing new to wait for");
    assert_eq!(state.running.unwrap().hz, 144);
    assert!(state.note.contains("no mode at 1920x1080 and 180 Hz"), "{}", state.note);
    assert!(crate::log::read_log(&rig.context).contains("modes not opened, error 5"));
}

#[test]
fn a_screen_with_nothing_said_isnt_guessed_at() {
    let clock = Arc::new(FakeClock::default());
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.context.clock = clock;
    *guest.screen.lock().unwrap() = "";
    let state = rig.run(apply_settings);
    assert_eq!(state.running, None);
    assert_eq!(guest.asked_for("take it out"), 0);
}

#[test]
fn a_lost_upload_leaves_a_working_driver_as_it_is_and_the_next_boot_tries_again() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.say_this_build_is_in("build 1");
    fake_package(&rig.scratch, "build 2");
    guest.loses_uploads.store(true, Ordering::Relaxed);
    let state = rig.run(boot_display);
    assert_eq!(
        (state.driver, state.package.as_str(), state.reason.as_str()),
        (Driver::Installed, "build 1", "")
    );
    assert!(state.running.unwrap().on_driver);
    assert_eq!(guest.installs(), 0);
    guest.loses_uploads.store(false, Ordering::Relaxed);
    assert_eq!(rig.run(boot_display).package, "build 2");
    assert_eq!(guest.installs(), 1);
}

#[test]
fn a_lost_upload_on_a_new_machine_is_said_and_tried_again() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    guest.loses_uploads.store(true, Ordering::Relaxed);
    let state = rig.run(boot_display);
    assert!(state.reason.contains("did not reach"), "{}", state.reason);
    assert_eq!(state.package, "");
    guest.loses_uploads.store(false, Ordering::Relaxed);
    assert_eq!(rig.run(boot_display).driver, Driver::Installed);
}

#[test]
fn a_settings_change_that_stalls_never_costs_the_driver() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, false));
    rig.say_this_build_is_in("build 1");
    let state = rig.run(apply_settings);
    assert_eq!(guest.asked_for("take it out"), 0);
    assert_eq!(state.driver, Driver::Installed);
    assert_eq!(state.reason, "");
    assert!(state.note.contains("hasn't confirmed"), "{}", state.note);
    *guest.screen.lock().unwrap() = ON_BASIC;
    let state = rig.run(apply_settings);
    assert_eq!(guest.asked_for("take it out"), 0, "not even if Windows says it's on the basic display");
    assert_eq!(state.driver, Driver::Installed);
}

#[test]
fn a_driver_that_has_shown_frames_only_goes_after_two_blank_boots_in_a_row() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.run(boot_display);
    guest.sends_frames.store(false, Ordering::Relaxed);
    let state = rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 0, "one slow boot can't cost the driver");
    assert_eq!(state.driver, Driver::Installed);
    assert!(state.note.contains("no picture"), "{}", state.note);
    guest.sends_frames.store(true, Ordering::Relaxed);
    rig.run(boot_display);
    guest.sends_frames.store(false, Ordering::Relaxed);
    rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 0, "a good boot starts the count again");
    let state = rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 1, "a machine can't stay black for good");
    assert_eq!(state.driver, Driver::Failed);
}

#[test]
fn a_build_that_takes_a_running_drivers_place_gets_a_clean_start_before_its_judged() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.say_this_build_is_in("build 1");
    fake_package(&rig.scratch, "build 2");
    guest.sends_frames.store(false, Ordering::Relaxed);
    let state = rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 0, "the swap may be what lost the picture");
    assert_eq!((state.driver, state.package.as_str()), (Driver::Installed, "build 2"));
    assert!(state.note.contains("no picture"), "{}", state.note);
    let state = rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 1, "a build that's black from a clean start goes");
    assert_eq!(state.driver, Driver::Failed);
}

#[test]
fn a_build_that_lost_its_picture_in_the_swap_is_kept_once_it_shows_one() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.say_this_build_is_in("build 1");
    fake_package(&rig.scratch, "build 2");
    guest.sends_frames.store(false, Ordering::Relaxed);
    rig.run(boot_display);
    guest.sends_frames.store(true, Ordering::Relaxed);
    let state = rig.run(boot_display);
    assert_eq!((state.driver, state.shown_frames, state.blank_boots), (Driver::Installed, true, 0));
    assert_eq!(state.note, "");
    assert_eq!(guest.asked_for("take it out"), 0);
}

#[test]
fn a_stopped_gpu_is_no_reason_to_give_up_on_the_driver() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, false));
    guesthouse_daemon::gpu_note::write_note(&rig.context.run_folder(None), true).unwrap();
    for _ in 0..3 {
        assert_eq!(rig.run(boot_display).driver, Driver::Installed);
    }
    assert_eq!(guest.asked_for("take it out"), 0);
}

#[test]
fn take_over_at_install_is_left_to_the_script_that_sets_the_mode() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.run(boot_display);
    assert_eq!(guest.asked_for("Start-ScheduledTask guesthouse-display"), 0);
}

#[test]
fn a_driver_file_that_cant_be_read_is_no_package_at_all() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    let file = rig.context.paths.display_driver().join("GuesthouseDisplay.dll");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let state = rig.run(boot_display);
    assert!(state.reason.contains("no display driver"), "{}", state.reason);
    assert_eq!(guest.installs(), 0);
}

#[test]
fn a_state_that_cant_be_saved_doesnt_stop_the_machine_and_is_said() {
    let (rig, _guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fs::create_dir_all(rig.machine.folder(&rig.context).join("display.json.new")).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&rig.context, &host, "start", rig.machine.clone());
    boot_display(&mut task).unwrap();
    assert!(task.error.contains("display"), "{}", task.error);
}

#[test]
fn a_note_about_the_settings_goes_when_the_vm_is_off() {
    let (rig, _guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    let state = DisplayState { note: "no mode".into(), ..DisplayState::default() };
    write_state(&rig.context, &rig.machine, &state).unwrap();
    assert_eq!(crate::tasks::status(&rig.context, &rig.machine).display_problem, "");
    let state = DisplayState { reason: "why".into(), ..DisplayState::default() };
    write_state(&rig.context, &rig.machine, &state).unwrap();
    assert_eq!(crate::tasks::status(&rig.context, &rig.machine).display_problem, "why");
}

#[test]
fn a_ring_no_frame_ever_lands_on_is_no_picture() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    guest.lands_frames.store(false, Ordering::Relaxed);
    let state = rig.run(boot_display);
    assert_eq!(state.driver, Driver::Failed);
    assert!(!state.shown_frames);
    assert_eq!(guest.asked_for("take it out"), 1);
}

#[test]
fn a_driver_that_only_opens_its_ring_goes_after_two_boots_and_never_counts_as_good() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    assert!(rig.run(boot_display).shown_frames);
    guest.lands_frames.store(false, Ordering::Relaxed);
    assert_eq!(rig.run(boot_display).blank_boots, 1);
    assert_eq!(guest.asked_for("take it out"), 0);
    rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 1, "a black machine has to have a way back");
}

#[test]
fn a_settings_change_on_a_ring_with_no_frame_is_not_confirmed() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    guest.lands_frames.store(false, Ordering::Relaxed);
    let state = rig.run(apply_settings);
    assert!(!state.shown_frames);
    assert!(state.note.contains("hasn't confirmed"), "{}", state.note);
    assert_eq!(guest.asked_for("take it out"), 0);
}

#[test]
fn with_no_word_from_the_session_frames_still_say_the_driver_is_good() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    *guest.screen.lock().unwrap() = "";
    guest.show_frames();
    for _ in 0..3 {
        let state = rig.run(boot_display);
        assert_eq!((state.driver, state.shown_frames, state.blank_boots), (Driver::Installed, true, 0));
    }
    assert_eq!(guest.asked_for("take it out"), 0, "a machine at a password logon keeps its driver");
}

#[test]
fn no_word_from_the_session_and_no_frames_is_a_blank_boot() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.run(boot_display);
    guest.sends_frames.store(false, Ordering::Relaxed);
    guest.show_frames();
    *guest.screen.lock().unwrap() = "";
    assert_eq!(rig.run(boot_display).blank_boots, 1);
    assert_eq!(guest.asked_for("take it out"), 0);
    rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 1);
}

#[test]
fn a_silent_session_on_a_new_driver_gets_a_second_boot_too() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, false));
    *guest.screen.lock().unwrap() = "";
    rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 0, "nothing says the driver is at fault yet");
    rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 1);
}

#[test]
fn a_build_waiting_for_a_restart_isnt_credited_with_the_old_ones_frames() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", NEEDS_A_RESTART, true));
    let was = DisplayState {
        driver: Driver::Installed,
        package: "build 1".into(),
        shown_frames: true,
        ..DisplayState::default()
    };
    write_state(&rig.context, &rig.machine, &was).unwrap();
    fake_package(&rig.scratch, "build 2");
    let state = rig.run(boot_display);
    assert_eq!(state.package, "build 2");
    assert!(!state.shown_frames, "those frames are the old build's");
    assert!(state.note.contains("restart"), "{}", state.note);
    guest.sends_frames.store(false, Ordering::Relaxed);
    guest.show_frames();
    rig.run(boot_display);
    assert_eq!(
        guest.asked_for("take it out"),
        1,
        "after the restart it's a build that has never shown a picture"
    );
}

#[test]
fn a_build_that_restarted_is_credited_with_its_own_frames() {
    let (rig, _guest) = Rig::new().with(|context| Guest::new(context, "working", NEEDS_A_RESTART, true));
    rig.say_this_build_is_in("build 1");
    fake_package(&rig.scratch, "build 2");
    rig.run(boot_display);
    let state = rig.run(boot_display);
    assert!(state.shown_frames);
    assert_eq!(state.note, "");
}

#[test]
fn a_change_made_while_a_restart_is_owed_credits_nothing_either() {
    let (rig, _guest) = Rig::new().with(|context| Guest::new(context, "working", NEEDS_A_RESTART, true));
    rig.say_this_build_is_in("build 1");
    fake_package(&rig.scratch, "build 2");
    rig.run(boot_display);
    assert!(!rig.run(apply_settings).shown_frames);
}

#[test]
fn an_intel_machines_driver_is_taken_out_and_kept_out_in_the_software_desktop() {
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    rig.machine.use_windows_card(crate::gpu_maker::GpuMaker::Intel, "0000:03:00.0");
    fake_package(&rig.scratch, "build 1");
    rig.say_this_build_is_in("build 1");
    std::fs::create_dir_all(rig.machine.folder(&rig.context)).unwrap();
    crate::intel_desktop::fall_back(&rig.context, &rig.machine, "a test of the software desktop").unwrap();
    let state = rig.run(boot_display);
    assert_eq!(guest.asked_for("take it out"), 1);
    assert_eq!(state.driver, Driver::Absent);
    assert!(state.reason.contains("drawn in software"), "{}", state.reason);
    assert!(!state.running.unwrap().on_driver);
    rig.run(boot_display);
    rig.run(install_again);
    assert_eq!(guest.asked_for("sign-and-install"), 0, "not at a start, nor when asked");
    assert_eq!(guest.asked_for("take it out"), 1, "nothing to take out once it is gone");
}

/// What a B580 tester's machine had in display.json under 0.6.2-intel.3: the driver taken out, and
/// its build marked as failed, with no word of the app version that marked it.
const OLDER_APPS_STATE: &str = r#"{
  "driver": "failed",
  "package": "",
  "failed_package": "build 1",
  "reason": "The display driver installed but sent no picture, so it was taken out and Windows is on its basic display.",
  "note": "",
  "running": null,
  "shown_frames": false,
  "blank_boots": 2,
  "restart_owed": false,
  "offered_hz": 0
}"#;

#[test]
fn the_first_start_after_an_older_app_gives_an_intel_hardware_desktop_its_display_driver_again() {
    let (mut rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", REFUSED, true));
    rig.machine.use_windows_card(crate::gpu_maker::GpuMaker::Intel, "0000:03:00.0");
    fake_package(&rig.scratch, "build 1");
    std::fs::create_dir_all(rig.machine.folder(&rig.context)).unwrap();
    fs::write(crate::display::state_file(&rig.context, &rig.machine), OLDER_APPS_STATE).unwrap();
    assert_eq!(
        crate::intel_desktop::for_start(&rig.context, &rig.machine),
        guesthouse_backend_intel::stage::Desktop::Hardware
    );
    let state = rig.run(boot_display);
    assert_eq!(guest.installs(), 1, "a mark with no version on it is no reason not to");
    assert_eq!(state.failed_package, "build 1", "it failed again, on this version");
    assert_eq!(state.failed_on, crate::updates::VERSION);
    rig.run(boot_display);
    assert_eq!(guest.installs(), 1, "this version has had its try");
}

#[test]
fn an_older_apps_mark_gets_one_try_under_this_app_on_any_card() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    std::fs::create_dir_all(rig.machine.folder(&rig.context)).unwrap();
    fs::write(crate::display::state_file(&rig.context, &rig.machine), OLDER_APPS_STATE).unwrap();
    guest.sends_frames.store(false, Ordering::Relaxed);
    let state = rig.run(boot_display);
    assert_eq!(guest.installs(), 1, "a mark with no version on it is no reason not to");
    assert_eq!(
        (state.failed_package.as_str(), state.failed_on.as_str()),
        ("build 1", crate::updates::VERSION)
    );
    rig.run(boot_display);
    assert_eq!(guest.installs(), 1, "this version has had its try");
}

#[test]
fn a_driver_an_older_app_took_out_comes_back_when_it_shows_a_picture() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    std::fs::create_dir_all(rig.machine.folder(&rig.context)).unwrap();
    fs::write(crate::display::state_file(&rig.context, &rig.machine), OLDER_APPS_STATE).unwrap();
    let state = rig.run(boot_display);
    assert_eq!((state.driver, state.shown_frames), (Driver::Installed, true));
    assert_eq!((state.failed_package.as_str(), state.reason.as_str()), ("", ""));
    assert_eq!(guest.asked_for("take it out"), 0);
}

/// What a guest says of the driver's folder when it holds these files of the program folder's build,
/// each at its path inside it.
fn folder_holding(rig: &Rig, files: &[(&str, &str)]) -> String {
    let package = rig.scratch.path("program/display-driver");
    files
        .iter()
        .map(|(name, inside)| {
            format!("file {} {inside}\r\n", sha256(&package.join(name)).unwrap().to_lowercase())
        })
        .collect()
}

/// The build's own files and where Guesthouse Tools' setup puts them.
const SETUP_LAYOUT: [(&str, &str); 4] = [
    ("GuesthouseDisplay.dll", "pkg\\GuesthouseDisplay.dll"),
    ("GuesthouseDisplay.inf", "pkg\\GuesthouseDisplay.inf"),
    ("vdd_settings.xml", "vdd_settings.xml"),
    ("sign-and-install.ps1", "sign-and-install.ps1"),
];

#[test]
fn a_build_the_setup_installed_is_taken_as_it_is() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    *guest.folder.lock().unwrap() = folder_holding(&rig, &SETUP_LAYOUT);
    let state = rig.run(boot_display);
    assert_eq!(state.driver, Driver::Installed);
    assert_eq!(state.package, "build 1");
    assert_eq!(guest.installs(), 0, "no second install");
    assert_eq!(guest.asked_for("WriteAllBytes('C:\\Program Files\\Guesthouse\\idd"), 0, "nothing sent");
    assert_eq!(guest.asked_for("install-take-over.ps1' 1920 1080 144"), 1, "at this machine's size");
    assert!(state.running.unwrap().on_driver);
    assert!(state.shown_frames);
    // A start after that is any start with this build in.
    rig.run(boot_display);
    assert_eq!(guest.asked_for("Get-FileHash"), 1);
}

#[test]
fn a_build_the_guest_has_but_windows_hasnt_is_installed_from_there() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    *guest.folder.lock().unwrap() = folder_holding(&rig, &SETUP_LAYOUT);
    let state = rig.run(boot_display);
    assert_eq!(state.package, "build 1");
    assert_eq!(guest.installs(), 1);
    assert_eq!(guest.asked_for("idd\\pkg\\GuesthouseDisplay"), 0, "the build isn't sent again");
    assert_eq!(guest.asked_for("idd\\vdd_settings.xml"), 0);
    assert_eq!(guest.asked_for("idd\\LICENSE-MS-PL"), 1, "what it lacks is sent");
}

#[test]
fn another_build_in_windows_is_replaced_and_its_catalog_goes() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 2");
    let mut folder = folder_holding(&rig, &SETUP_LAYOUT[2..]);
    folder += "file 00 pkg\\GuesthouseDisplay.dll\r\nfile 11 pkg\\GuesthouseDisplay.inf\r\nfile 22 pkg\\GuesthouseDisplay.cat\r\n";
    *guest.folder.lock().unwrap() = folder;
    assert_eq!(rig.run(boot_display).package, "build 2");
    assert_eq!(
        guest.asked_for(
            "Remove-Item -LiteralPath 'C:\\Program Files\\Guesthouse\\idd\\pkg\\GuesthouseDisplay.cat'"
        ),
        1
    );
    assert_eq!(guest.asked_for("idd\\pkg\\GuesthouseDisplay.dll'"), 1);
    assert_eq!(guest.installs(), 1);
}

#[test]
fn a_build_with_a_signed_catalog_sends_it_and_keeps_the_one_that_covers_it() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.scratch.write("program/display-driver/GuesthouseDisplay.cat", "signed for release");
    rig.run(boot_display);
    assert_eq!(guest.asked_for("idd\\pkg\\GuesthouseDisplay.cat'"), 1);
    assert_eq!(guest.asked_for("Remove-Item"), 0);
    // The setup's own copy of the same build, catalog and all, is taken as it is.
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "working", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    rig.scratch.write("program/display-driver/GuesthouseDisplay.cat", "signed for release");
    let mut layout = SETUP_LAYOUT.to_vec();
    layout.push(("GuesthouseDisplay.cat", "pkg\\GuesthouseDisplay.cat"));
    *guest.folder.lock().unwrap() = folder_holding(&rig, &layout);
    rig.run(boot_display);
    assert_eq!(guest.installs(), 0);
    // One whose catalog isn't this build's is installed again.
    *guest.folder.lock().unwrap() = folder_holding(&rig, &SETUP_LAYOUT);
    rig.say_this_build_is_in("build 0");
    rig.run(boot_display);
    assert_eq!(guest.installs(), 1);
    assert_eq!(guest.asked_for("Remove-Item"), 0);
}

/// A boot of a guest whose Guesthouse Tools are later than this app, as `keep_guest_tools` finds them.
fn boot_beside_newer_tools(task: &mut Task) -> Result<()> {
    task.tools_newer = Some("99.0.0".to_owned());
    set_up_display(task);
    Ok(())
}

#[test]
fn a_guest_with_later_tools_keeps_their_driver_and_gets_none_of_this_apps() {
    let (rig, guest) = Rig::new().with(|context| Guest::new(context, "missing", INSTALLED, true));
    fake_package(&rig.scratch, "build 1");
    let state = rig.run(boot_beside_newer_tools);
    assert_eq!(guest.asked_for("DEVPKEY"), 0, "the driver isn't checked");
    assert_eq!(guest.asked_for("Get-FileHash"), 0);
    assert_eq!(guest.asked_for("sign-and-install"), 0, "nor installed");
    assert_eq!(guest.asked_for("WriteAllBytes('C:\\Program Files\\Guesthouse\\idd"), 0, "nor sent");
    assert_eq!(state.package, "");
    let log = fs::read_to_string(rig.context.paths.log_file()).unwrap();
    assert!(log.contains("display driver: left as it is, as Guesthouse Tools 99.0.0"), "{log}");
    // The same start of a guest with this app's tools gets the driver.
    rig.run(boot_display);
    assert_eq!(guest.installs(), 1);
}
