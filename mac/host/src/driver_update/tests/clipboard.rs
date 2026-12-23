// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The clipboard's parts the whole way: carried with a driver request or asked for alone, put on
//! the stick checked, and what the guest said of each kept apart from the driver.
use super::*;
use crate::install::fetch::{FetchError, Head};
use crate::install::virtio_win::{PinnedFile, SERIAL, VirtioDriver};
use clipboard_parts::{Part, Record, words};
use sha2::{Digest, Sha256};
use std::io::Write;

/// The byte every range the stand-in ISO serves is made of.
const SERVED: u8 = 0x41;

/// The stand-in file site, which also serves the ISO's ranges, or refuses them when `no_iso`.
struct SiteWithIso {
    no_iso: bool,
}

impl Transport for SiteWithIso {
    fn release_keys(&self) -> Vec<&'static str> {
        FakeNetwork.release_keys()
    }
    fn head(&mut self, url: &str) -> Result<Head, FetchError> {
        FakeNetwork.head(url)
    }
    fn get_from(
        &mut self,
        url: &str,
        from: u64,
        out: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> bool,
    ) -> Result<(), FetchError> {
        FakeNetwork.get_from(url, from, out, progress)
    }
    fn text(&mut self, url: &str) -> Result<String, FetchError> {
        FakeNetwork.text(url)
    }
    fn get_range(&mut self, _url: &str, start: u64, end: u64, out: &mut dyn Write) -> Result<(), FetchError> {
        if self.no_iso {
            return Err(FetchError::new("the ISO is not there"));
        }
        out.write_all(&vec![SERVED; (end - start + 1) as usize]).map_err(|e| FetchError::new(e.to_string()))
    }
}

/// The serial driver as the stand-in serves it: its real names, pinned to what is served.
fn served_serial() -> VirtioDriver {
    let files: Vec<PinnedFile> = SERIAL
        .files
        .iter()
        .map(|file| {
            let sum: String = Sha256::digest(vec![SERVED; 64]).iter().map(|b| format!("{b:02x}")).collect();
            PinnedFile {
                name: file.name,
                offset: file.offset,
                size: 64,
                sha256: Box::leak(sum.into_boxed_str()),
            }
        })
        .collect();
    VirtioDriver { files: files.leak(), ..SERIAL }
}

fn ask_for(
    world: &World,
    action: Action,
    site: &mut SiteWithIso,
    sticks: &mut Sticks,
) -> Result<Pending, String> {
    ask_with_serial(
        &world.machine(),
        action,
        false,
        site,
        1_764_460_800,
        &mut sticks.maker(),
        RequestOptions { serial: &served_serial(), mac: None },
    )
}

fn reported_both(world: &World) {
    request::keep_heard(
        &world.folder,
        &report::parse(
            "guesthouse: virtio-serial ok 0.1.302\nguesthouse: clipboard-helper ok ready-v8\n",
            false,
        ),
    );
}

const PART_FILES: [&str; 11] = [
    "vioser.cat",
    "vioser.inf",
    "vioser.sys",
    "guesthouse-virtio-serial.ps1",
    "guesthouse-clipboard-helper.ps1",
    "guesthouse-clipboard.cs",
    "guesthouse-clipboard-install.ps1",
    "guesthouse-remove.ps1",
    "guesthouse-osmose-logon.ps1",
    "guesthouse-agent.ps1",
    "guesthouse-agent-install.ps1",
];

#[test]
fn tools_recheck_the_live_process_before_replacing_the_stick() {
    let world = World::new("tools-live", Guest::Windows);
    let this_test = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&world.run.join(crate::agent::PID_FILE), &this_test).unwrap();
    let mut sticks = Sticks::default();
    let refused = ask_for(&world, Action::Clipboard, &mut SiteWithIso { no_iso: false }, &mut sticks);
    assert_eq!(refused.unwrap_err(), clipboard_parts::RUNNING);
    assert!(sticks.names.is_empty());
    assert!(request::pending(&world.folder).is_none());
}

#[test]
fn a_guest_that_reported_neither_gets_both_after_the_driver_with_an_update() {
    let world = World::new("clip-both", Guest::Windows);
    let mut sticks = Sticks::default();
    let pending =
        ask_for(&world, Action::Reinstall, &mut SiteWithIso { no_iso: false }, &mut sticks).unwrap();
    assert_eq!(pending.parts, Part::ALL);
    for name in PART_FILES {
        assert!(sticks.names.iter().any(|n| n == name), "{name} is on the stick");
    }
    let runs: Vec<&str> = sticks.run_file.lines().filter(|l| l.starts_with("run\t")).collect();
    assert_eq!(
        runs,
        [
            "run\tgraphics-driver\tguesthouse-graphics-driver.ps1\tguesthouse: graphics-driver",
            "run\tvirtio-serial\tguesthouse-virtio-serial.ps1\tguesthouse: virtio-serial",
            "run\tclipboard-helper\tguesthouse-clipboard-helper.ps1\tguesthouse: clipboard-helper",
        ],
        "the driver first, so the parts never hold it up"
    );
    let page = status(&world.machine(), false);
    assert_eq!(page["clipboard"]["pending"], true);
    assert_eq!(page["clipboard"]["message"], words::WITH_DRIVER);
    assert_eq!(page["clipboard"]["offer"]["reason"], clipboard_parts::GOING_IN);
}

#[test]
fn a_guest_that_reported_both_gets_neither() {
    let world = World::new("clip-none", Guest::Windows);
    reported_both(&world);
    let mut sticks = Sticks::default();
    let pending =
        ask_for(&world, Action::Reinstall, &mut SiteWithIso { no_iso: false }, &mut sticks).unwrap();
    assert!(pending.parts.is_empty());
    for name in PART_FILES {
        assert!(!sticks.names.iter().any(|n| n == name), "{name} is not on the stick");
    }
    assert_eq!(sticks.run_file.lines().filter(|l| l.starts_with("run\t")).count(), 1);
    let page = status(&world.machine(), false);
    assert!(page["clipboard"]["offer"].is_null(), "nothing to ask for");
    assert!(page["clipboard"]["message"].is_null());
    assert_eq!(page["clipboard"]["parts"][0]["installed"], true);
}

#[test]
fn the_helpers_failure_leaves_the_drivers_result_untouched() {
    let world = World::new("clip-helper-fails", Guest::Windows);
    let mut sticks = Sticks::default();
    let pending =
        ask_for(&world, Action::Reinstall, &mut SiteWithIso { no_iso: false }, &mut sticks).unwrap();
    let said = "guesthouse: start task 1\nguesthouse: graphics-driver ok 0.0.0\n\
                guesthouse: virtio-serial ok 0.1.302\nguesthouse: clipboard-helper failed exit-1\n";
    let stage = request::settle(&world.folder, Guest::Windows, &pending, said, false);
    assert!(matches!(stage, Stage::Ended(Last { installed: true, .. })));
    assert_eq!(driver_version::reported_version(&world.folder).as_deref(), Some("0.0.0"));
    let record = clipboard_parts::record(&world.folder);
    assert_eq!(record.serial.as_deref(), Some("0.1.302"));
    assert!(!record.helper);
    assert_eq!(record.helper_failed.as_deref(), Some("exit-1"));
    let page = status(&world.machine(), false);
    assert_eq!(page["message"], "Driver 0.0.0 went in.");
    assert_eq!(page["clipboard"]["message"], "The clipboard helper did not go in (exit-1).");
    assert_eq!(page["clipboard"]["offer"]["enabled"], true, "the helper alone can be asked for again");
    assert_eq!(clipboard_parts::wanted(&world.folder, Some(Guest::Windows)), [Part::ClipboardHelper]);
}

#[test]
fn a_driver_whose_parts_never_answered_ends_on_its_own_result() {
    let world = World::new("clip-silent", Guest::Windows);
    let mut sticks = Sticks::default();
    let pending =
        ask_for(&world, Action::Reinstall, &mut SiteWithIso { no_iso: false }, &mut sticks).unwrap();
    let stage = request::settle(
        &world.folder,
        Guest::Windows,
        &pending,
        "guesthouse: graphics-driver ok 0.0.0\n",
        false,
    );
    assert!(matches!(stage, Stage::Ended(_)));
    assert!(world.machine_file().get("stick").is_none());
    assert_eq!(clipboard_parts::record(&world.folder), Record::default(), "sent again next time");
}

#[test]
fn a_serial_driver_that_cannot_be_downloaded_stays_behind_and_the_rest_goes() {
    let world = World::new("clip-no-iso", Guest::Windows);
    let mut sticks = Sticks::default();
    let pending = ask_for(&world, Action::Reinstall, &mut SiteWithIso { no_iso: true }, &mut sticks).unwrap();
    assert_eq!(pending.version, FAKE_DRIVER_VERSION);
    assert_eq!(pending.parts, [Part::ClipboardHelper]);
    assert!(!sticks.names.iter().any(|n| n.starts_with("vioser")));
    assert!(!sticks.run_file.contains("virtio-serial"));
    // Alone, the same failure is the answer.
    let world = World::new("clip-no-iso-alone", Guest::Windows);
    request::keep_heard(&world.folder, &report::parse("guesthouse: clipboard-helper ok ready-v8", false));
    let mut sticks = Sticks::default();
    let refused = ask_for(&world, Action::Clipboard, &mut SiteWithIso { no_iso: true }, &mut sticks);
    assert!(refused.unwrap_err().starts_with("The serial port driver could not be downloaded"));
    assert!(sticks.names.is_empty());
}

#[test]
fn the_parts_alone_go_without_a_driver_and_end_once_each_has_a_final_word() {
    let world = World::new("clip-alone", Guest::Windows);
    let before = status(&world.machine(), false);
    assert_eq!(before["clipboard"]["message"], words::MISSING);
    assert_eq!(before["clipboard"]["offer"]["title"], "Install Clipboard Support");
    let mut sticks = Sticks::default();
    let pending =
        ask_for(&world, Action::Clipboard, &mut SiteWithIso { no_iso: false }, &mut sticks).unwrap();
    assert_eq!(pending.request, "1764460800-clipboard");
    assert!(!sticks.names.iter().any(|n| n == carrier::GRAPHICS_DRIVER.file || n == driver::SETUP));
    assert!(sticks.names.iter().any(|n| n == windows_task::START_TASK_FILE));
    assert!(!sticks.run_file.contains("graphics-driver"));
    let waiting = status(&world.machine(), false);
    assert!(waiting["pending"].is_null(), "not the driver's request");
    assert!(waiting["offers"].as_array().unwrap().iter().all(|o| o["reason"] == offer::CLIPBOARD_WAITING));
    assert_eq!(waiting["clipboard"]["take_back"], true);
    // This machine has not reported its start-time task, so it is shown the command.
    assert_eq!(waiting["clipboard"]["message"], words::RUN_COMMAND_NOW);
    assert_eq!(waiting["clipboard"]["command"], windows_task::ONE_TIME_COMMAND);
    let later = "guesthouse: virtio-serial later 0.1.302\nguesthouse: clipboard-helper ok sign-in-v8\n";
    assert_eq!(request::settle(&world.folder, Guest::Windows, &pending, later, false), Stage::Waiting);
    assert_eq!(world.machine_file()["stick"], STICK_IMAGE, "the next start checks the serial driver again");
    let done = format!("{later}guesthouse: virtio-serial ok 0.1.302\n");
    assert_eq!(request::settle(&world.folder, Guest::Windows, &pending, &done, true), Stage::ClipboardEnded);
    assert!(status(&world.machine(), true)["clipboard"]["message"].as_str().unwrap().contains("sign out"));
    assert_eq!(request::settle(&world.folder, Guest::Windows, &pending, &done, false), Stage::ClipboardEnded);
    assert!(world.machine_file().get("stick").is_none());
    assert_eq!(request::last(&world.folder), None, "the driver's last result is not touched");
    let after = status(&world.machine(), false);
    assert!(after["clipboard"]["offer"].is_null());
    assert!(after["clipboard"]["message"].is_null(), "off since, so everyone signs in afresh");
}

#[test]
fn the_parts_alone_are_refused_while_running_or_once_in() {
    let world = World::new("clip-refused", Guest::Windows);
    let mut sticks = Sticks::default();
    let running = ask_with_serial(
        &world.machine(),
        Action::Clipboard,
        true,
        &mut SiteWithIso { no_iso: false },
        1,
        &mut sticks.maker(),
        RequestOptions { serial: &served_serial(), mac: None },
    );
    assert_eq!(running.unwrap_err(), clipboard_parts::RUNNING);
    reported_both(&world);
    let in_already = ask_for(&world, Action::Clipboard, &mut SiteWithIso { no_iso: false }, &mut sticks);
    assert!(in_already.unwrap_err().contains("is not offered"));
    let linux = World::new("clip-linux", Guest::Ubuntu);
    assert!(ask_for(&linux, Action::Clipboard, &mut SiteWithIso { no_iso: false }, &mut sticks).is_err());
    assert!(status(&linux.machine(), false)["clipboard"].is_null());
    assert!(sticks.names.is_empty());
}

#[test]
fn an_install_records_both_parts_from_its_first_logons_own_report() {
    let world = World::new("clip-install", Guest::Windows);
    let said = "guesthouse: system installed\nguesthouse: virtio-serial ok 0.1.302\n\
                guesthouse: clipboard-helper ok sign-in-v8\nguesthouse: driver installed\n\
                guesthouse: start task 1\nguesthouse: first start ok\n";
    note_install(&world.folder, said);
    let record = clipboard_parts::record(&world.folder);
    assert!(record.has(Part::VirtioSerial) && record.has(Part::ClipboardHelper));
    assert!(!record.sign_in, "the first logon restarts Windows");
    assert!(clipboard_parts::wanted(&world.folder, Some(Guest::Windows)).is_empty());
}

#[test]
fn an_update_ends_a_false_closed_port_and_nothing_is_offered_after_it() {
    let world = World::new("clip-false-closed", Guest::Windows);
    // As an update left it whose installer took a missing port class for a closed port.
    let closed =
        "guesthouse: virtio-serial ok 0.1.302\nguesthouse: clipboard-helper failed 0xportclosed-v8\n";
    request::keep_heard(&world.folder, &report::parse(closed, false));
    let before = status(&world.machine(), false);
    assert_eq!(before["clipboard"]["message"], words::PORT_CLOSED);
    assert_eq!(before["clipboard"]["offer"]["enabled"], true);

    let mut sticks = Sticks::default();
    let pending = ask_for(&world, Action::Clipboard, &mut SiteWithIso { no_iso: true }, &mut sticks).unwrap();
    assert_eq!(pending.parts, [Part::ClipboardHelper]);
    assert!(
        sticks.names.iter().any(|name| name == "guesthouse-remove.ps1"),
        "the repaired script goes along"
    );
    let said = "guesthouse: clipboard-helper ok ready-v8\n";
    assert_eq!(request::settle(&world.folder, Guest::Windows, &pending, said, false), Stage::ClipboardEnded);
    let after = status(&world.machine(), false);
    assert!(after["clipboard"]["offer"].is_null());
    assert!(after["clipboard"]["message"].is_null());

    // A test build's higher number is no reason for an offer either.
    let mut record = clipboard_parts::record(&world.folder);
    record.helper_version = 10;
    let kept = serde_json::to_string(&record).unwrap();
    std::fs::write(world.folder.join("clipboard-parts.json"), kept).unwrap();
    assert!(clipboard_parts::wanted(&world.folder, Some(Guest::Windows)).is_empty());
}

#[test]
fn the_stick_stays_for_port_migration_even_when_graphics_is_done() {
    let world = World::new("clip-migrate", Guest::Windows);
    let mut sticks = Sticks::default();
    let pending =
        ask_for(&world, Action::Reinstall, &mut SiteWithIso { no_iso: false }, &mut sticks).unwrap();
    let said = "guesthouse: graphics-driver ok 0.0.0\nguesthouse: clipboard-helper restart ports\n";
    assert_eq!(request::settle(&world.folder, Guest::Windows, &pending, said, false), Stage::NeedsRestart);
    assert_eq!(world.machine_file()["stick"], STICK_IMAGE);
    let done = format!("{said}guesthouse: clipboard-helper ok ready-v8\n");
    assert!(matches!(
        request::settle(&world.folder, Guest::Windows, &pending, &done, false),
        Stage::Ended(_)
    ));
    assert!(world.machine_file().get("stick").is_none());
}

#[test]
fn a_windows_agent_before_four_gets_the_tools_offer_even_with_current_clipboard() {
    let world = World::new("tools-v3", Guest::Windows);
    reported_both(&world);
    for version in 1..crate::guest_channel::WINDOWS_HELPER_VERSION {
        crate::guest_channel::record_helper(&world.folder, version);
        assert_eq!(clipboard_parts::wanted(&world.folder, Some(Guest::Windows)), [Part::ClipboardHelper]);
        assert_eq!(status(&world.machine(), false)["clipboard"]["offer"]["enabled"], true);
    }
    let mut sticks = Sticks::default();
    ask_for(&world, Action::Clipboard, &mut SiteWithIso { no_iso: true }, &mut sticks).unwrap();
    assert!(sticks.names.iter().any(|name| name == "guesthouse-agent.ps1"));
    assert!(sticks.names.iter().any(|name| name == "guesthouse-agent-install.ps1"));
    assert!(clipboard_parts::helper_script().contains("-File $agent -Drive $Drive"));
    let install = crate::guest_channel::scripts::WIN_INSTALL_SCRIPT;
    assert!(install.contains("ParseFile($new") && install.contains("[int]$Matches[1] -gt $version"));
    assert!(install.contains("Replace($old, $dst"));
    crate::guest_channel::record_helper(&world.folder, crate::guest_channel::WINDOWS_HELPER_VERSION);
    assert!(clipboard_parts::wanted(&world.folder, Some(Guest::Windows)).is_empty());
}
