//! Windows' screen: the display driver going in, and the app's settings reaching it. Nothing here can
//! stop a machine. If the driver won't come up, Windows goes on with the basic display and the row says why.

use super::Task;
use super::desktop::{SessionScript, apply_screen, in_program, put_file, run_in_session_text};
use crate::agent::guest_script;
use crate::context::Context;
use crate::display::{
    CATALOG_FILE, DisplayState, Driver, DriverPackage, PACKAGE_FILES, RunningScreen, SUPPORT_FILES,
    read_state, ring_in, screen_hdr, write_state,
};
use crate::driver_modes::{DriverModes, SETTINGS_FILE, with_rate};
use crate::failure::Result;
use crate::gpu_maker::GpuMaker;
use crate::intel_desktop;
use crate::log::write_log;
use crate::machine::{Machine, REFRESH_RATES};
use crate::screen_gpu::memory_frames;
use crate::text::base64_encode;
use crate::updates::VERSION;
use guesthouse_daemon::display_note::ScreenNote;
use guesthouse_daemon::gpu_note::read_note as read_gpu_note;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const APPLY_SCRIPT: &str = include_str!("../../data/apply-display.ps1");
const APPLY: SessionScript = SessionScript { name: "apply-display", patience: 45, answer_seconds: 55 };
/// How long Windows gets to show the monitor again with a mode the driver was just given. It takes
/// the monitor away and brings it back.
const NEW_MODE_WAIT_SECONDS: u32 = 15;
/// The same script when it also waits for a new mode, which is the only time it gets longer.
const APPLY_NEW_MODE: SessionScript = SessionScript {
    name: APPLY.name,
    patience: APPLY.patience + NEW_MODE_WAIT_SECONDS,
    answer_seconds: APPLY.answer_seconds + NEW_MODE_WAIT_SECONDS as u64,
};
const OFFER_SCRIPT: &str = include_str!("../../data/offer-mode.ps1");
/// Writing a file and one call to the driver, plus compiling the call.
const OFFER_SECONDS: u64 = 30;
const OFFER_SAVED: &str = "settings saved";
const OFFER_SENT: &str = "modes sent";
const REMOVE_SCRIPT: &str = "display-remove.ps1";
const REMOVE_SECONDS: u64 = 60;
const FOLDER_SECONDS: u64 = 10;
/// Signing and installing took about 25 seconds in a guest, and this is what the agent gets.
const INSTALL_SECONDS: u64 = 110;
const TAKE_OVER_SECONDS: u64 = 20;
const CHECK_SECONDS: u64 = 15;
/// From a mode change or a logon to a frame on the driver's ring. The driver opens a ring with a frame in
/// hand, and that frame landed within 3 ms of it in every run, on a still desktop and with no viewer, so
/// this is all for Windows being slow to act.
const RING_WAIT: Duration = Duration::from_secs(40);
const RING_POLL: Duration = Duration::from_secs(1);
/// How many boots in a row with no picture a driver that has worked gets. One slow boot can't cost it
/// the machine, and this many mean the screen would stay black for good.
const BLANK_BOOTS_ALLOWED: u32 = 2;
/// What the logon task uses if the machine's own rate isn't one the driver has.
const SAFE_HZ: u32 = 60;
const HARDWARE_ID: &str = r"Root\GuesthouseDisplay";
/// The name the INF gives the device, which the install prints beside its state.
const HARDWARE_NAME: &str = "RDPUDD Chained DD";
const DEVICE_MARK: &str = "device ";
/// How the guest starts each line about a file of the driver's it has.
const FILE_MARK: &str = "file ";
const WORKING: &str = "working";
const PLACED_MARK: &str = "placed";
const INSTALLED_LINE_START: &str = "OK ";
const INSTALLED_LINE_END: &str = r"ROOT\DISPLAY\";
const UPDATED_MARK: &str = "update True";
const RESTART_MARK: &str = "reboot True";

const NO_PACKAGE: &str = "This build has no display driver, so Windows stays on its basic display, at about 64 Hz \
                          with no HDR.";
const DID_NOT_INSTALL: &str = "The display driver did not install, so Windows is on its basic display. The log has \
                               what Windows said.";
const NOT_REACHED: &str = "The display driver's files did not reach Windows, so it is on its basic display.";
const NO_FRAMES: &str = "The display driver installed but sent no picture, so it was taken out and Windows is on \
                         its basic display.";
const NOT_UP: &str =
    "The display driver did not come up, so it was taken out and Windows is on its basic display.";
const NOT_CONFIRMED: &str = "Windows hasn't confirmed this change with a picture yet.";
const BLANK_BOOT: &str = "The display driver sent no picture on this boot. If that happens again on the next one, \
                          it's taken out.";
const KEPT_OFF: &str = "An Intel card's desktop is drawn in software at this stage, and the display driver would \
                        stop it, so Windows stays on its basic display.";
/// A Windows on a drive of this PC keeps the driver it has, or its lack of one.
const NOT_PUT_IN: &str = "This Windows starts from a drive of this PC and has no Guesthouse display driver, so it's on \
                          its basic display. Guesthouse Tools' setup, run there, puts one in.";
const NOT_REPAIRED: &str = "Guesthouse's display driver in this Windows does not work, so it's on its basic display. \
                            Guesthouse Tools' setup, run there, puts it in again.";
const BLANK_AND_KEPT: &str = "The display driver sent no picture on this boot. If that happens again on the next one, \
                              Windows goes back to its basic display.";
const LEFT_IN: &str = "Guesthouse's display driver in this Windows sent no picture. It is left there, as this \
                       machine starts from a drive of this PC. Guesthouse Tools' setup, run there, puts it in again.";
const RESTART_OWED: &str = "Windows needs a restart to finish updating the display driver.";

/// Why the screen is being set. A boot can give up on the driver, and a change to a running machine
/// never does: a late picture is no reason to take the driver from under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Occasion {
    Boot,
    SettingsChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Device {
    Missing,
    Working,
    Broken,
}

/// What this machine's settings ask of Windows now.
struct Wanted {
    width: u32,
    height: u32,
    hz: u32,
    hdr: bool,
}

impl Wanted {
    fn of(task: &Task) -> Self {
        let machine = &task.machine;
        let (width, height) = machine.screen.split_once('x').unwrap_or_default();
        Self {
            width: width.parse().unwrap_or_default(),
            height: height.parse().unwrap_or_default(),
            hz: machine.refresh_hz,
            hdr: machine.hdr
                && screen_hdr(task.context).shows(machine.direct_frames())
                && !memory_frames(task.context, machine),
        }
    }

    fn matches(&self, ring: ScreenNote) -> bool {
        (ring.width, ring.height, ring.hdr) == (self.width, self.height, self.hdr)
    }

    /// Whether Windows is at this size and rate.
    fn is(&self, screen: RunningScreen) -> bool {
        (screen.width, screen.height, screen.hz) == (self.width, self.height, self.hz)
    }

    /// What couldn't be done, in words.
    fn shortfall(&self, task: &Task, screen: RunningScreen) -> String {
        if !self.is(screen) {
            let (width, height, hz) = (self.width, self.height, self.hz);
            return format!(
                "Windows has no mode at {width}x{height} and {hz} Hz, so it's at {}x{} and {} Hz.",
                screen.width, screen.height, screen.hz
            );
        }
        if !task.machine.hdr {
            return String::new();
        }
        if memory_frames(task.context, &task.machine) {
            return MEMORY_FRAMES_SDR.to_owned();
        }
        screen_hdr(task.context).sdr_reason(task.machine.direct_frames()).unwrap_or_default().to_owned()
    }
}

/// Why a machine whose frames come in memory stays in SDR.
const MEMORY_FRAMES_SDR: &str =
    "This screen is on another GPU than the machine's card, so Windows stays in SDR.";

/// Where a file of the driver's goes in the guest.
fn guest_file(name: &str) -> String {
    in_program("idd\\") + name
}

/// Goes by the hardware id, as any other indirect display would have the same kind of device name.
fn device(task: &Task) -> Option<Device> {
    let script = format!(
        "$ours = @(Get-PnpDevice -Class Display -ea 0 | Where-Object {{ \
         (Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName DEVPKEY_Device_HardwareIds -ea 0).Data \
         -contains '{HARDWARE_ID}' }}); \
         if (-not $ours) {{ '{DEVICE_MARK}missing' }} \
         elseif ($ours[0].Status -eq 'OK') {{ '{DEVICE_MARK}{WORKING}' }} else {{ '{DEVICE_MARK}broken' }}"
    );
    let said = task.ask_guest(&script, CHECK_SECONDS);
    match said.split(DEVICE_MARK).nth(1)?.trim() {
        WORKING => Some(Device::Working),
        "missing" => Some(Device::Missing),
        _ => Some(Device::Broken),
    }
}

/// The driver's files the guest has in its folder, by their path inside it in lower case
/// (`pkg\guesthousedisplay.dll`), with each one's SHA-256: what Guesthouse Tools' setup installed
/// there, or a start before sent. A guest that doesn't answer has none.
fn guest_driver_files(task: &Task) -> HashMap<String, String> {
    let folder = guest_file("").trim_end_matches('\\').to_owned();
    let script = format!(
        "$f = '{folder}'; Get-ChildItem -LiteralPath $f -Recurse -File -ea 0 | ForEach-Object {{ \
         '{FILE_MARK}' + (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash + ' ' + \
         $_.FullName.Substring($f.Length + 1) }}"
    );
    let said = task.ask_guest(&script, CHECK_SECONDS);
    said.lines()
        .filter_map(|line| line.trim().strip_prefix(FILE_MARK)?.split_once(' '))
        .map(|(hash, inside)| (inside.trim().to_lowercase(), hash.to_uppercase()))
        .collect()
}

fn sha256(file: &Path) -> Result<String> {
    Ok(Sha256::digest(fs::read(file)?).iter().map(|byte| format!("{byte:02X}")).collect())
}

/// Whether the guest has this file, with these bytes, at this path inside the driver's folder.
fn guest_has(has: &HashMap<String, String>, inside: &str, local: &Path) -> Result<bool> {
    let wanted = sha256(local)?;
    Ok(has.get(&inside.to_lowercase()).is_some_and(|hash| *hash == wanted))
}

/// Whether the build in the guest's folder is this one: its DLL and INF, and its catalog when it has one.
fn guest_has_build(package: &DriverPackage, has: &HashMap<String, String>) -> Result<bool> {
    for name in PACKAGE_FILES {
        if !guest_has(has, &format!("pkg\\{name}"), &package.folder.join(name))? {
            return Ok(false);
        }
    }
    match package.catalog() {
        Some(catalog) => guest_has(has, &format!("pkg\\{CATALOG_FILE}"), &catalog),
        None => Ok(true),
    }
}

/// Sends what the guest's folder doesn't have already, and says whether everything got there. A
/// catalog left there by another build goes when this one has none, as it can't cover this build.
fn send_package(task: &Task, package: &DriverPackage, has: &HashMap<String, String>) -> Result<bool> {
    let folder = guest_file("pkg");
    let mut files: Vec<(PathBuf, String)> = PACKAGE_FILES
        .iter()
        .map(|name| (package.folder.join(name), format!("pkg\\{name}")))
        .chain(package.catalog().map(|catalog| (catalog, format!("pkg\\{CATALOG_FILE}"))))
        .collect();
    let new_build = !guest_has_build(package, has)?;
    let stale_catalog = new_build
        && package.catalog().is_none()
        && has.contains_key(&format!("pkg\\{CATALOG_FILE}").to_lowercase());
    files.extend(SUPPORT_FILES.iter().map(|name| (package.folder.join(name), (*name).to_owned())));
    let remove = if stale_catalog {
        format!("Remove-Item -LiteralPath '{folder}\\{CATALOG_FILE}' -Force -ErrorAction Stop; ")
    } else {
        String::new()
    };
    let made = format!("New-Item -ItemType Directory -Force '{folder}' | Out-Null; {remove}'{PLACED_MARK}'");
    let mut placed = task.ask_guest(&made, FOLDER_SECONDS).contains(PLACED_MARK);
    let mut kept = 0;
    for (local, inside) in files {
        if guest_has(has, &inside, &local)? {
            kept += 1;
            continue;
        }
        placed &= put_file(task, &local, &guest_file(&inside))?;
    }
    if kept > 0 {
        write_log(task.context, &format!("display driver: {kept} of its files are in the guest already"))?;
    }
    Ok(placed)
}

fn went_in(said: &str) -> bool {
    let device_is_fine = |line: &str| {
        line.starts_with(INSTALLED_LINE_START)
            && line.contains(HARDWARE_NAME)
            && line.contains(INSTALLED_LINE_END)
    };
    said.contains(UPDATED_MARK) && said.lines().any(|line| device_is_fine(line.trim()))
}

/// Signs the driver on this machine, installs it, and leaves a task that makes it the display at logon.
/// This boot's take-over is `apply-display.ps1`'s: two scripts at it together can leave the screen at 800x600.
/// A lost upload changes nothing here: whatever is in Windows goes on working, and the next boot tries.
fn install(
    task: &Task,
    package: &DriverPackage,
    state: &mut DisplayState,
    found: Device,
    has: &HashMap<String, String>,
) -> Result<()> {
    task.step("Installing the display driver");
    if !send_package(task, package, has)? {
        write_log(task.context, "display driver: the files did not all arrive")?;
        if found != Device::Working {
            state.reason = NOT_REACHED.to_owned();
        }
        return Ok(());
    }
    let folder = guest_file("").trim_end_matches('\\').to_owned();
    let installer = guest_file("sign-and-install.ps1");
    let said = task.ask_guest(&format!("& '{installer}' '{folder}'"), INSTALL_SECONDS);
    write_log(task.context, &format!("display driver: {}", said.trim()))?;
    if !went_in(&said) {
        take_out(task)?;
        mark_failed(state, package.id.clone());
        return fail(task, state, DID_NOT_INSTALL, "the install did not finish");
    }
    take_over(task);
    now_installed(state, package);
    state.restart_owed = said.contains(RESTART_MARK);
    state.swapped_in = found == Device::Working;
    Ok(())
}

/// Has the helper at the console make the driver's display the only one, at this machine's size.
fn take_over(task: &Task) {
    let wanted = Wanted::of(task);
    let hz = if REFRESH_RATES.contains(&wanted.hz) { wanted.hz } else { SAFE_HZ };
    let (width, height) = (wanted.width, wanted.height);
    let leave_it = guest_file("install-take-over.ps1");
    task.ask_guest(&format!("& '{leave_it}' {width} {height} {hz}"), TAKE_OVER_SECONDS);
}

/// `package` went in, and has yet to show a picture.
fn now_installed(state: &mut DisplayState, package: &DriverPackage) {
    state.driver = Driver::Installed;
    state.package.clone_from(&package.id);
    state.failed_package.clear();
    state.failed_on.clear();
    state.reason.clear();
    state.shown_frames = false;
    state.blank_boots = 0;
    state.restart_owed = false;
    state.swapped_in = false;
    // An install puts the shipped settings back in Windows.
    state.offered_hz = 0;
}

/// Windows has this build working already, from the guest's own folder, as Guesthouse Tools' setup
/// installs it: it counts as this app's install, with no second one, and only the take-over is
/// given this machine's size. Its first boot decides on it as on any new one.
fn take_as_installed(task: &Task, package: &DriverPackage, state: &mut DisplayState) -> Result<()> {
    task.step("Taking the display driver Windows has");
    write_log(task.context, "display driver: Windows has this build already, from the guest's own folder")?;
    take_over(task);
    now_installed(state, package);
    Ok(())
}

/// `package` failed on this version of the app, so a start doesn't try it again.
fn mark_failed(state: &mut DisplayState, package: String) {
    state.failed_package = package;
    state.failed_on = VERSION.to_owned();
}

/// A driver that failed under an older app gets one try under this one, as the newer app may be what
/// it needed: an Intel machine's failed on a desktop the card couldn't draw, and any card's could be
/// taken out for a picture lost while it took a running driver's place. One that fails on this
/// version stays out until the next.
fn forgive_older_apps_failure(task: &Task, state: &mut DisplayState) -> Result<()> {
    if state.failed_package.is_empty() || state.failed_on == VERSION {
        return Ok(());
    }
    let on = if state.failed_on.is_empty() { "an older version" } else { state.failed_on.as_str() };
    write_log(
        task.context,
        &format!("display driver: it failed under {on} of the app, so this one tries it again"),
    )?;
    state.failed_package.clear();
    state.failed_on.clear();
    Ok(())
}

fn fail(task: &Task, state: &mut DisplayState, reason: &str, detail: &str) -> Result<()> {
    write_log(task.context, &format!("display driver: {detail}"))?;
    state.driver = Driver::Failed;
    state.package.clear();
    state.reason = reason.to_owned();
    state.running = None;
    Ok(())
}

fn take_out(task: &Task) -> Result<()> {
    task.step("Taking the display driver out");
    let said = task.ask_guest(&guest_script(task.context, REMOVE_SCRIPT)?, REMOVE_SECONDS);
    write_log(task.context, &format!("display driver: {}", said.trim()))?;
    Ok(())
}

/// Whether this machine's driver stays out of Windows: an Intel card's, unless the stage gives it the
/// hardware desktop. Windows would have its compositor draw the driver's display on the card.
fn kept_off(task: &Task) -> bool {
    keeps_driver_out(task.context, &task.machine)
}

/// The same, for a machine that isn't starting yet: the install disc's, whose setup leaves the driver
/// out then.
pub(super) fn keeps_driver_out(context: &Context, machine: &Machine) -> bool {
    machine.windows_maker() == Some(GpuMaker::Intel)
        && !intel_desktop::for_start(context, machine).has_display_driver()
}

/// Takes the driver out if Windows has it, and says why it stays out.
fn keep_off(task: &Task, state: &mut DisplayState) -> Result<()> {
    task.step("Checking the display driver");
    match device(task) {
        Some(Device::Working | Device::Broken) => take_out(task)?,
        Some(Device::Missing) => {}
        None => write_log(task.context, "display driver: the agent did not say how the device is")?,
    }
    state.driver = Driver::Absent;
    state.package.clear();
    state.reason = KEPT_OFF.to_owned();
    state.running = None;
    Ok(())
}

/// A Windows on a drive of this PC is only looked at: the driver there is used if it works.
fn use_what_windows_has(task: &Task, state: &mut DisplayState) -> Result<()> {
    task.step("Checking the display driver");
    let (driver, reason) = match device(task) {
        Some(Device::Working) => (Driver::Installed, ""),
        Some(Device::Missing) => (Driver::Absent, NOT_PUT_IN),
        Some(Device::Broken) => (Driver::Absent, NOT_REPAIRED),
        None => {
            write_log(task.context, "display driver: the agent did not say how the device is")?;
            return Ok(());
        }
    };
    state.driver = driver;
    state.reason = reason.to_owned();
    state.package.clear();
    Ok(())
}

/// Sees that the driver is in, if it can be. `again` is someone asking for another try. A driver kept
/// off is taken out instead. A guest whose Guesthouse Tools are later than this app has the driver
/// their setup gave it, which this app's older build mustn't go over, so it is neither checked nor sent.
fn make_sure_of_driver(task: &Task, state: &mut DisplayState, again: bool) -> Result<()> {
    if task.machine.starts_from_drive() {
        return use_what_windows_has(task, state);
    }
    if kept_off(task) {
        return keep_off(task, state);
    }
    if let Some(has) = &task.tools_newer {
        let said = format!("left as it is, as Guesthouse Tools {has} in the guest are later than {VERSION}");
        write_log(task.context, &format!("display driver: {said}"))?;
        return Ok(());
    }
    forgive_older_apps_failure(task, state)?;
    task.step("Checking the display driver");
    let Some(found) = device(task) else {
        write_log(task.context, "display driver: the agent did not say how the device is")?;
        return Ok(());
    };
    let package = DriverPackage::find(task.context);
    if found == Device::Working {
        state.driver = Driver::Installed;
        state.reason.clear();
    }
    let Some(package) = package else {
        if found != Device::Working {
            state.driver = Driver::Absent;
            state.reason = NO_PACKAGE.to_owned();
        }
        return Ok(());
    };
    let wanted = match found {
        Device::Working => state.package != package.id && state.failed_package != package.id,
        _ => again || state.failed_package != package.id,
    };
    if wanted {
        let has = guest_driver_files(task);
        if found == Device::Working && guest_has_build(&package, &has)? {
            take_as_installed(task, &package, state)?;
        } else {
            install(task, &package, state, found, &has)?;
        }
    }
    Ok(())
}

/// `expected` says the driver is in, so Windows gets a moment to show its monitor, and `mode_wait` how
/// many seconds it gets for the mode to show up on it.
fn tell_windows(
    task: &Task,
    wanted: &Wanted,
    expected: bool,
    mode_wait: u32,
) -> Result<Option<RunningScreen>> {
    let Wanted { width, height, hz, hdr } = *wanted;
    let (hdr, expected) = (u8::from(hdr), u8::from(expected));
    let script = format!(
        "$width = {width}\n$height = {height}\n$hz = {hz}\n$hdr = {hdr}\n$expected = {expected}\n\
         $modeWait = {mode_wait}\n{APPLY_SCRIPT}"
    );
    let patience = if mode_wait == 0 { APPLY } else { APPLY_NEW_MODE };
    let said = run_in_session_text(task, patience, &script)?;
    write_log(task.context, &format!("display: {}", said.trim()))?;
    Ok(RunningScreen::parse(&said))
}

/// The shipped settings with the wanted rate added, if the driver doesn't ship with that mode and
/// would have it then. A build with no driver, or one whose settings can't be read, has none.
fn settings_with_mode(task: &Task, wanted: &Wanted) -> Option<String> {
    let package = DriverPackage::find(task.context)?;
    let shipped = fs::read_to_string(package.folder.join(SETTINGS_FILE)).ok()?;
    let mode = (wanted.width, wanted.height, wanted.hz);
    let settings = with_rate(&shipped, wanted.hz);
    let gains_it = !DriverModes::read(&shipped).has(mode) && DriverModes::read(&settings).has(mode);
    gains_it.then_some(settings)
}

/// Gives the driver its settings with the wanted mode in them, for Windows to take now and at every
/// start after. Says whether the driver was told. The settings are saved in Windows first, so a
/// driver that couldn't be told has the mode from its next start.
fn offer_mode(task: &Task, state: &mut DisplayState, wanted: &Wanted, settings: &str) -> Result<bool> {
    task.step(&format!("Adding {} Hz to the display driver", wanted.hz));
    let data = base64_encode(settings.as_bytes());
    let command = DriverModes::read(settings).command();
    let script = format!("$settings = '{data}'\n$command = '{command}'\n{OFFER_SCRIPT}");
    let said = task.ask_guest(&script, OFFER_SECONDS);
    write_log(task.context, &format!("display: {}", said.trim()))?;
    if said.contains(OFFER_SAVED) {
        state.offered_hz = wanted.hz;
    }
    Ok(said.contains(OFFER_SENT))
}

fn ring(task: &Task) -> Option<ScreenNote> {
    ring_in(task.context, None)
}

/// Waits for a frame to land on a ring that fits, and returns any ring with a frame on it at the end
/// of the wait. An open ring alone is no picture.
fn wait_for_frames(task: &Task, fits: impl Fn(ScreenNote) -> bool) -> Option<ScreenNote> {
    let landed = || ring(task).filter(|found| found.frames);
    let end = task.now() + RING_WAIT;
    while task.now() < end {
        if landed().is_some_and(&fits) {
            break;
        }
        task.sleep(RING_POLL);
    }
    landed()
}

/// A frame has landed. Until a restart is over they're the old build's, which says nothing of this one.
fn credit_frames(state: &mut DisplayState) {
    state.shown_frames |= !state.restart_owed;
    state.blank_boots = 0;
}

/// Windows has gone back to the basic display, or never left it.
fn settle_on_basic(task: &mut Task, state: &mut DisplayState, wanted: &Wanted) -> Result<()> {
    apply_screen(task)?;
    state.running = tell_windows(task, wanted, false, 0)?;
    state.note.clear();
    Ok(())
}

fn give_up(task: &mut Task, state: &mut DisplayState, wanted: &Wanted, reason: &str) -> Result<()> {
    if task.machine.starts_from_drive() {
        write_log(task.context, "display driver: no picture, and it stays as it is in this Windows")?;
        settle_on_basic(task, state, wanted)?;
        state.note = LEFT_IN.to_owned();
        return Ok(());
    }
    take_out(task)?;
    let package = std::mem::take(&mut state.package);
    mark_failed(state, package);
    fail(task, state, reason, "taken out again, as it never came up")?;
    settle_on_basic(task, state, wanted)
}

/// Windows says it's on our display, or should be, and no picture came.
fn no_picture(
    task: &mut Task,
    state: &mut DisplayState,
    wanted: &Wanted,
    screen: RunningScreen,
    occasion: Occasion,
) -> Result<()> {
    state.running = Some(screen);
    if occasion == Occasion::SettingsChange {
        state.note = NOT_CONFIRMED.to_owned();
        return Ok(());
    }
    if state.restart_owed {
        state.note = RESTART_OWED.to_owned();
        return Ok(());
    }
    // Nothing can reach the host then, however good the driver is, and the row already says so.
    if read_gpu_note(&task.context.run_folder(None)).is_some() {
        state.note.clear();
        return Ok(());
    }
    state.blank_boots += 1;
    // A picture lost while one driver took over from another says nothing of the new one. Its next
    // boot is its first clean start, and that one decides.
    let never_worked = !state.shown_frames && !state.swapped_in;
    if never_worked || state.blank_boots >= BLANK_BOOTS_ALLOWED {
        return give_up(task, state, wanted, if screen.on_driver { NO_FRAMES } else { NOT_UP });
    }
    if !screen.on_driver {
        settle_on_basic(task, state, wanted)?;
    }
    state.note = blank_boot(task).to_owned();
    Ok(())
}

/// A first boot with no picture, and what a second one leads to.
fn blank_boot(task: &Task) -> &'static str {
    if task.machine.starts_from_drive() { BLANK_AND_KEPT } else { BLANK_BOOT }
}

/// The session gave no answer, as it does at a password logon. Frames are the truth then too. With none
/// a boot counts as blank, but as the take-over may simply not have run, nothing yet says the driver is
/// at fault, so even a new one gets its second boot.
fn no_word_from_windows(
    task: &mut Task,
    state: &mut DisplayState,
    wanted: &Wanted,
    occasion: Occasion,
) -> Result<()> {
    write_log(task.context, "display: Windows did not say what its screen is")?;
    state.running = None;
    if state.driver != Driver::Installed {
        return Ok(());
    }
    if let Some(found) = wait_for_frames(task, |_| true) {
        write_log(task.context, &format!("display: frames are {found:?}"))?;
        credit_frames(state);
        state.note.clear();
        return Ok(());
    }
    let gpu_stopped = read_gpu_note(&task.context.run_folder(None)).is_some();
    if occasion == Occasion::SettingsChange || state.restart_owed || gpu_stopped {
        return Ok(());
    }
    state.blank_boots += 1;
    if state.blank_boots >= BLANK_BOOTS_ALLOWED {
        return give_up(task, state, wanted, NOT_UP);
    }
    state.note = blank_boot(task).to_owned();
    Ok(())
}

fn apply(task: &mut Task, state: &mut DisplayState, occasion: Occasion) -> Result<()> {
    let wanted = Wanted::of(task);
    let Wanted { width, height, hz, .. } = wanted;
    task.step(&format!("Setting the display to {width}x{height} at {hz} Hz"));
    if kept_off(task) {
        return settle_on_basic(task, state, &wanted);
    }
    let expected = state.driver == Driver::Installed;
    let Some(mut screen) = tell_windows(task, &wanted, expected, 0)? else {
        return no_word_from_windows(task, state, &wanted, occasion);
    };
    // A rate is offered once. After that the driver has it in its settings, and if Windows still
    // shows no such mode, asking at every start would only make each one longer.
    // The settings of a driver in a Windows on a drive of this PC stay as they are.
    let offered = state.offered_hz == wanted.hz || task.machine.starts_from_drive();
    let lacks_mode = screen.on_driver && !wanted.is(screen) && !offered;
    if lacks_mode && let Some(settings) = settings_with_mode(task, &wanted) {
        // The driver takes its monitor away to show a new mode. It's only asked to once it has sent a
        // picture, so a monitor that doesn't come back can't pass for a driver that never worked.
        if wait_for_frames(task, |_| true).is_none() {
            return no_picture(task, state, &wanted, screen, occasion);
        }
        credit_frames(state);
        if offer_mode(task, state, &wanted, &settings)? {
            let Some(again) = tell_windows(task, &wanted, expected, NEW_MODE_WAIT_SECONDS)? else {
                return no_word_from_windows(task, state, &wanted, occasion);
            };
            screen = again;
        }
    }
    if !screen.on_driver && !expected {
        return settle_on_basic(task, state, &wanted);
    }
    let found = if screen.on_driver { wait_for_frames(task, |ring| wanted.matches(ring)) } else { None };
    let Some(found) = found else { return no_picture(task, state, &wanted, screen, occasion) };
    write_log(task.context, &format!("display: frames are {found:?}"))?;
    state.running = Some(screen);
    credit_frames(state);
    state.note = if state.restart_owed { RESTART_OWED.to_owned() } else { wanted.shortfall(task, screen) };
    Ok(())
}

fn save(task: &Task, state: &DisplayState) -> Result<()> {
    write_state(task.context, &task.machine, state)
}

/// Whatever goes wrong here goes in the log and on the row. These return nothing, so that a failure
/// can't reach the code that turns off a VM whose start has failed.
fn keep_going(task: &mut Task, work: impl FnOnce(&mut Task) -> Result<()>) {
    if let Err(failure) = work(task) {
        let said = format!("The display could not be set up: {}", failure.0);
        let _ = write_log(task.context, &said);
        task.error = said;
    }
}

/// What each boot does.
pub(super) fn set_up_display(task: &mut Task) {
    keep_going(task, |task| {
        let mut state = read_state(task.context, &task.machine);
        state.running = None;
        state.restart_owed = false;
        state.swapped_in = false;
        save(task, &state)?;
        make_sure_of_driver(task, &mut state, false)?;
        save(task, &state)?;
        apply(task, &mut state, Occasion::Boot)?;
        save(task, &state)
    });
}

/// The settings have changed while the machine is up.
pub(super) fn apply_display(task: &mut Task) {
    keep_going(task, |task| {
        let mut state = read_state(task.context, &task.machine);
        apply(task, &mut state, Occasion::SettingsChange)?;
        save(task, &state)
    });
}

/// Someone has asked for the driver, after it failed.
pub(super) fn install_display(task: &mut Task) {
    keep_going(task, |task| {
        let mut state = read_state(task.context, &task.machine);
        make_sure_of_driver(task, &mut state, true)?;
        save(task, &state)?;
        apply(task, &mut state, Occasion::Boot)?;
        save(task, &state)
    });
}

#[cfg(test)]
#[path = "display_tests.rs"]
mod tests;
