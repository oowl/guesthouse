//! Installing Windows: the answer disc, the wait for setup, and the check of what it made.

use super::complete_host_driver;
use super::desktop::{BOOT_LINE, SERIAL_FILE, count, wait_for_desktop};
use super::display;
use super::identity::set_up_identity;
use super::native_after_install;
use super::recipe;
use super::{KEY_POLL, Task, guest_tools, plan_for, start_if_there_is_room};
use crate::agent::{QUICK_SECONDS, guest_script, make_password, make_token};
use crate::context::Context;
use crate::disk_image::disk_size_gib;
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::gpu_maker::GpuMaker;
use crate::guest_driver_store;
use crate::iso::{self, iso_maker};
use crate::lean;
use crate::library::make_disk;
use crate::log::write_log;
use crate::machine::{Kind, Machine};
use crate::monitor::Command as Qmp;
use crate::remote_access::{INSTALLER_ON_DISC, Service, disc_scripts, read_access};
use crate::setup::guest_driver::guest_driver;
use crate::start_checks::start_problems;
use crate::vm_args::Boot;
use crate::vm_host::{last_words, send_key};
use crate::writable_copy::copy_writable;
use crate::zones;
use guesthouse_answers_core::linux_host::windows_guest::{self, PASSWORD_MARK, USER_MARK};
use serde_json::json;
use std::fs;
use std::num::NonZeroU32;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// With Guesthouse Tools' setup, which installs the agent, its service and the rest, and the program by
/// itself ([`guest_tools::PROGRAM`]), which a guest whose setup failed runs as the agent from a task,
/// so the install can still say why.
pub(super) const INSTALL_FILES: [&str; 3] = ["autounattend.xml", "SetupComplete.cmd", "setup.ps1"];
const SYSTEM_FILES_SCRIPT: &str = "nv-files.ps1";
/// Each wait's length and how often it looks, the rule that a disk which stops growing means Setup is
/// stuck, the steps said and every sentence, as the Linux host has them in every host's
/// `guesthouse_install_steps_core`.
use guesthouse_install_steps_core::linux_host::windows_guest::{
    self as steps, ALL_THERE, BOOT_PROMPT_SECONDS, CHECK_SCRIPT_SECONDS, FINISHED, FIRMWARE_WAIT,
    INSTALL_HOURS, INSTALL_STOP_SECONDS, QuietDisk, SETUP_POLL, SETUP_SCRIPT_SECONDS, SHORT_POLL,
    STUCK_SCREEN,
};
use guesthouse_install_steps_core::linux_host::{NOT_IN_FOLDER, disc_missing};
/// The steps of an install, read off the firmware's lines, as every host can share them.
pub use guesthouse_serial_words_core::linux_host::{INSTALL_STEPS, install_step};
/// The agent's file and the time zone both go through these.
const ANSWER_DISC: &str = "answer.iso";
const ANSWER_LABEL: &str = "GPUPV_SETUP";
const SETMODE_FILE: &str = "setmode.ps1";
/// What only SYSTEM and administrators may change in the guest: setup runs it from the disc, and every
/// start sends it again.
pub(super) const RIGHTS_SCRIPT: &str = "guest-rights.ps1";
/// The sign-in step every Windows guest shares, which goes before the rights script.
pub(super) const LOGON_SECRET_SCRIPT: &str = "logon-secret.ps1";
const TOKEN_ON_DISC: &str = "token.txt";
/// On the disc of a machine whose display driver stays out, for setup.ps1 to tell Guesthouse Tools' setup.
pub(super) const DISPLAY_DRIVER_OFF: &str = "display-driver-off";

/// How long the guest gets to put its folder's rights right. A guest made before the rights were set
/// has every file in the folder looked at once.
const RIGHTS_SECONDS: u64 = 60;
/// The most of what it says that goes into the log.
const RIGHTS_SAID_MOST: usize = 400;

/// What a start sends for the guest's folder and setup finds on its disc: the password's move first.
const FOLDER_SCRIPTS: [&str; 2] = [LOGON_SECRET_SCRIPT, RIGHTS_SCRIPT];

/// Puts the guest's folder back to SYSTEM and administrators alone, at every start, before anything
/// else is sent: setup does it in a guest made since, and this does it in one made before. A sign-in
/// migrates any registry auto-logon password to an LSA secret and updates sign-in task ACLs.
/// Output is logged without aborting startup on errors. In a Windows on a drive of this PC only the
/// folders are looked after, and its sign-in isn't Guesthouse's to touch.
pub(super) fn keep_guest_folder(task: &Task) {
    let on_drive = task.machine.starts_from_drive();
    let names = if on_drive { &[RIGHTS_SCRIPT][..] } else { &FOLDER_SCRIPTS[..] };
    let scripts: Result<Vec<String>> = names.iter().map(|name| guest_script(task.context, name)).collect();
    let said = match scripts {
        Ok(scripts) => {
            let script = super::on_drive::told(&task.machine, scripts.join("\n"));
            task.ask_guest(&script, RIGHTS_SECONDS)
        }
        Err(missing) => missing.0,
    };
    let said: String =
        said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(RIGHTS_SAID_MOST).collect();
    let _ = write_log(task.context, &format!("guest rights: {said}"));
}

/// The answer file for a host in this IANA zone, making this account. The template says UTC. The
/// edition is the disc's own when it was read, and Pro when it wasn't, as it always was. Its key
/// tells Setup the edition so it doesn't stop to ask.
pub fn answer_file(
    context: &Context,
    zone: &str,
    user: &str,
    password: &str,
    edition: Option<&str>,
) -> Result<String> {
    answer_file_with_language(context, zone, user, password, edition, Some("en-US"))
}

pub fn answer_file_with_language(
    context: &Context,
    zone: &str,
    user: &str,
    password: &str,
    edition: Option<&str>,
    ui_language: Option<&str>,
) -> Result<String> {
    let name = zones::windows_zone(zone);
    let template = guest_script(context, "autounattend.xml")?;
    Ok(windows_guest::fill_with_language(&template, &name, user, password, edition, ui_language))
}

/// Keep the same partition layout, local administrator, automatic sign-in and SetupComplete script.
/// Server also wants a password for its built-in Administrator. Give it a separate random password,
/// never the password used to sign in. Media requiring a product key are outside this experiment.
fn server_answer(
    template: &str,
    zone_name: &str,
    user: &str,
    password: &str,
    index: NonZeroU32,
    ui_language: Option<&str>,
) -> Result<String> {
    const BY_NAME: &str = "<Key>/IMAGE/NAME</Key><Value>@EDITION@</Value>";
    const BY_INDEX: &str = "<Key>/IMAGE/INDEX</Key><Value>@EDITION@</Value>";
    const ACCOUNTS: &str = "<UserAccounts>";
    if [BY_NAME, "/IMAGE/", ACCOUNTS, "@PRODUCT_KEY@"].iter().any(|mark| template.matches(*mark).count() != 1)
        || template.contains("<ProductKey")
    {
        return Err(Failure::new("This answer template cannot select a Windows Server image by index."));
    }
    let admin = format!(
        "{ACCOUNTS}<AdministratorPassword><Value>{}Aa1!</Value>\
         <PlainText>true</PlainText></AdministratorPassword>",
        crate::random::random_hex::<16>()
    );
    let template = template.replace(BY_NAME, BY_INDEX).replace(ACCOUNTS, &admin);
    // A numeric selector can never match a Windows 11 edition in the product key table.
    Ok(windows_guest::fill_with_language(
        &template,
        zone_name,
        user,
        password,
        Some(&index.to_string()),
        ui_language,
    ))
}

/// The edition and Setup UI language of the disc this machine installs from, when the disc can be
/// read and carries a supported Windows edition.
fn disc_info(machine: &Machine) -> (Option<String>, Option<String>) {
    let Ok(iso) = iso::read_iso(&machine.iso) else { return (None, None) };
    if iso.kind == Kind::Windows { (Some(iso.edition), iso.ui_language) } else { (None, None) }
}

/// A guest script that names the account, with this machine's name in it.
pub(super) fn account_script(task: &Task, name: &str) -> Result<String> {
    Ok(guest_script(task.context, name)?.replace(USER_MARK, task.machine.account()))
}

/// An account with the template's own text for a password is one nobody chose, so no disc gets made.
fn password_is_filled(answers: String) -> Result<String> {
    if answers.contains(PASSWORD_MARK) {
        return Err(Failure::new(steps::NO_PASSWORD));
    }
    Ok(answers)
}

pub fn answer_disc_path(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(ANSWER_DISC)
}

/// Everything Windows setup needs from here: the answer file, what it runs, and the driver's files.
/// It holds the agent's token, so it's for this user only, and it goes once the install is done.
pub fn make_answer_disc(context: &Context, machine: &Machine) -> Result<()> {
    let files = machine.folder(context).join("answer-disc.new");
    let _ = fs::remove_dir_all(&files);
    fs::create_dir_all(&files)?;
    fs::set_permissions(&files, fs::Permissions::from_mode(0o700))?;
    let built = fill_answer_disc(context, machine, &files);
    let _ = fs::remove_dir_all(&files);
    built
}

/// Why there is no install disc without Guesthouse Tools' setup and the program in it: a release always
/// has them, and a build of the repo has them once the script that packs the setup has run.
fn no_tools(context: &Context, setup: &str) -> String {
    if context.paths.guest_files_in_program() {
        format!(
            "This Guesthouse has no {setup}, which installs its tools in Windows. Installing Guesthouse again brings it back."
        )
    } else {
        format!(
            "This build of the repo has no {setup}, which installs Guesthouse's tools in Windows. \
             guest/windows-tools/unsigned.sh guest/windows builds and packs it."
        )
    }
}

/// The copies are made writable: the program folder can be read-only, as in NixOS's store, and the
/// answer file is written over once it's filled in.
fn fill_answer_disc(context: &Context, machine: &Machine, files: &Path) -> Result<()> {
    for name in INSTALL_FILES {
        copy_writable(context.paths.guest_files().join(name), files.join(name))?;
    }
    copy_writable(context.paths.guest_files().join(SETMODE_FILE), files.join(SETMODE_FILE))?;
    // Setup runs Guesthouse Tools' setup, signed or not, and nothing in its place. It leaves the
    // display driver out where a start would.
    for name in [guest_tools::TOOLS_SETUP, guest_tools::PROGRAM] {
        let tool = context.paths.guest_files().join(name);
        if !tool.is_file() {
            return Err(Failure(no_tools(context, name)));
        }
        copy_writable(tool, files.join(name))?;
    }
    if display::keeps_driver_out(context, machine) {
        fs::write(files.join(DISPLAY_DRIVER_OFF), "")?;
    }
    for name in FOLDER_SCRIPTS {
        copy_writable(context.paths.guest_files().join(name), files.join(name))?;
    }
    if machine.windows_maker() == Some(GpuMaker::Intel) {
        // Setup places Intel's loaders in the system folders with the script that does it at a start.
        copy_writable(
            context.paths.guest_files().join(SYSTEM_FILES_SCRIPT),
            files.join(SYSTEM_FILES_SCRIPT),
        )?;
    }
    // Setup runs these at its end, for Remote Desktop and SSH as the machine was made.
    let access = read_access(context, machine);
    for (name, script) in disc_scripts(context, &access)? {
        fs::write(files.join(name), script)?;
    }
    if access.is_on(Service::Ssh) {
        copy_writable(context.paths.openssh_installer(), files.join(INSTALLER_ON_DISC))?;
    }
    let zone = zones::host_zone(zones::HOST_ZONE_LINK);
    let mut answers = if let Some(server) = &machine.windows_server {
        // The ISO may have changed since 'new'. Never fall back to the default Windows 11 image.
        server.check_disc(&machine.iso)?;
        let password = fs::read_to_string(machine.password_file(context))?;
        if password.trim().is_empty() {
            return Err(Failure::new(steps::NO_PASSWORD));
        }
        server_answer(
            &guest_script(context, "autounattend.xml")?,
            &zones::windows_zone(&zone),
            machine.account(),
            password.trim(),
            server.index,
            iso::read_ui_language(&machine.iso).as_deref(),
        )?
    } else {
        let password = make_password(context, machine)?;
        let (edition, ui_language) = disc_info(machine);
        answer_file_with_language(
            context,
            &zone,
            machine.account(),
            &password,
            edition.as_deref(),
            ui_language.as_deref(),
        )?
    };
    // Only a lean machine's disc has these, and only its answer file the line that runs them.
    if lean::is_lean(context, machine) {
        copy_writable(context.paths.guest_files().join(lean::SCRIPT), files.join(lean::SCRIPT))?;
        fs::write(files.join(lean::DATA_ON_DISC), lean::guest_data())?;
        answers = lean::with_specialize_step(&answers)?;
    }
    fs::write(files.join("autounattend.xml"), password_is_filled(answers)?)?;
    fs::write(files.join(TOKEN_ON_DISC), make_token(context, machine)? + "\n")?;
    let driver = guest_driver(context, machine).map_err(Failure::new)?;
    let path = answer_disc_path(context, machine);
    // Made private first: the disc holds the token, and genisoimage keeps a file's mode.
    fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    let result = Command::new(iso_maker())
        .args(["-quiet", "-J", "-joliet-long", "-r", "-V", ANSWER_LABEL, "-graft-points", "-o"])
        .arg(&path)
        .arg(format!("/={}", files.display()))
        .arg(format!("{}/={}", driver.disc_folder, driver.folder.display()))
        .output()?;
    if !result.status.success() {
        let said = String::from_utf8_lossy(&result.stderr);
        let said = said.trim();
        let tail = said.char_indices().rev().nth(199).map_or(0, |found| found.0);
        return Err(Failure(format!("The install disc could not be made: {}", &said[tail..])));
    }
    Ok(())
}

fn serial_log(task: &Task) -> Vec<u8> {
    fs::read(task.run_file(SERIAL_FILE)).unwrap_or_default()
}

/// A Windows disc only boots if a key is pressed in its first seconds, and starting the same way
/// later would begin the install again. Setup's own screens must not get these keys.
fn pass_boot_prompt(task: &Task) {
    let end = task.now() + FIRMWARE_WAIT;
    while count(&serial_log(task), BOOT_LINE) == 0 && task.now() < end {
        task.sleep(SHORT_POLL);
    }
    let end = task.now() + Duration::from_secs(BOOT_PROMPT_SECONDS);
    while task.now() < end {
        send_key(task.context, "spc");
        task.sleep(KEY_POLL);
    }
}

fn disk_written(machine: &Machine) -> u64 {
    fs::metadata(&machine.disk).map_or(0, |found| found.blocks())
}

/// Waits for the agent, and then for the user account, which Windows makes late.
pub fn wait_for_setup(task: &mut Task) -> Result<()> {
    let finish = account_script(task, "finish.ps1")?;
    let end = task.now() + Duration::from_secs(INSTALL_HOURS * 3600);
    let mut step = "";
    let mut disk = QuietDisk::new(task.now());
    while task.now() < end {
        if task.pid().is_none() {
            return Err(Failure(steps::stopped_during(&last_words(task.context))));
        }
        let written = disk_written(&task.machine);
        if disk.stuck(task.now(), written) {
            let file = task.run_file(STUCK_SCREEN);
            let command = Qmp::new("screendump", json!({"filename": file}));
            task.context.ask_monitor(None, &command);
            return Err(Failure(steps::stuck()));
        }
        let current = install_step(&serial_log(task));
        if current != step {
            step = current;
            task.step(step);
        }
        if task.ask_guest(&finish, SETUP_SCRIPT_SECONDS).contains(FINISHED) {
            return Ok(());
        }
        task.sleep(SETUP_POLL);
    }
    Err(Failure(steps::not_finished()))
}

/// The version of NVIDIA's driver setup put in the guest's driver store, from the disc's own files, so
/// the first start doesn't give it the same again.
fn note_guest_driver(task: &Task) -> Result<()> {
    if task.machine.windows_maker() != Some(GpuMaker::Nvidia) {
        return Ok(());
    }
    let driver = guest_driver(task.context, &task.machine).map_err(Failure::new)?;
    match guest_driver_store::offered_version_in(&driver.folder) {
        Some(version) => guest_driver_store::record_version(task.context, &task.machine, &version),
        None => Ok(()),
    }
}

fn count_files(folder: &Path) -> usize {
    let Ok(entries) = fs::read_dir(folder) else { return 0 };
    entries.flatten().map(|entry| if entry.path().is_dir() { count_files(&entry.path()) } else { 1 }).sum()
}

/// Looks at the finished guest, so that anything missing is found here and not at first boot.
fn check_guest(task: &Task) -> Result<()> {
    task.step(steps::CHECKING);
    if let Some(server) = &task.machine.windows_server {
        let installed = task.ask_guest(
            r#"$os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
               "$($os.CurrentBuild):$($os.InstallationType):$($os.EditionID)""#,
            CHECK_SCRIPT_SECONDS,
        );
        if !installed.trim().eq_ignore_ascii_case(&format!("26100:Server:{}", server.edition)) {
            return Err(Failure::new("The guest did not confirm the requested Windows Server edition."));
        }
    }
    let driver = guest_driver(task.context, &task.machine).map_err(Failure::new)?;
    let expected = count_files(&driver.folder);
    let check = account_script(task, "check.ps1")?;
    let script = format!("$expected = {expected}\n$store_folder = '{}'\n{check}", driver.store_folder);
    let answer = task.ask_guest(&script, CHECK_SCRIPT_SECONDS);
    if !answer.contains(ALL_THERE) {
        return Err(Failure(steps::missing_something(&answer)));
    }
    Ok(())
}

/// Takes a new machine from its ISO to the first boot with its GPU. Each run starts again from
/// nothing, as a half-finished Windows isn't worth keeping.
pub fn install(task: &mut Task) -> Result<()> {
    let context = task.context;
    if !task.machine.owns_files(context) {
        return Err(Failure::new(NOT_IN_FOLDER));
    }
    crate::native_limits::check_install(context, &task.machine)?;
    let mut found: Vec<String> = start_problems(context, &task.machine)?;
    found.retain(|problem| !problem.contains("is missing"));
    if !Path::new(&task.machine.iso).exists() {
        found.push(disc_missing(&task.machine.iso));
    }
    if let Some(problem) = found.into_iter().next() {
        return Err(Failure(problem));
    }
    task.step(steps::PREPARING);
    recipe::reset(task);
    // The answer file counts on it, and all that was here goes anyway.
    task.machine.tpm = true;
    task.machine.save(context)?;
    let size = disk_size_gib(&task.machine.disk, DiskFormat::of_main(&task.machine))?.ceil() as u32;
    complete_host_driver(task)?;
    make_answer_disc(context, &task.machine)?;
    make_disk(context, &task.machine, size)?;
    // What's written down about the Windows that was on the disk would be believed of the new one,
    // which then gets no package for its vendor number and no display driver.
    crate::gpu_identity::forget_state(context, &task.machine);
    crate::display::forget_state(context, &task.machine);
    crate::auto_snapshot::record::forget(context, &task.machine);
    let _ = fs::remove_file(guest_driver_store::record_file(context, &task.machine));
    task.step(steps::STARTING);
    let answer = answer_disc_path(context, &task.machine);
    let boot = Boot::Install { iso: task.machine.iso.clone(), answer: answer.clone() };
    let plan = plan_for(context, &task.machine, boot);
    task.host.start(&plan, &task.machine)?;
    pass_boot_prompt(task);
    wait_for_setup(task)?;
    task.step(steps::WAITING_FOR_DESKTOP);
    if !wait_for_desktop(task) {
        return Err(Failure::new(steps::NO_DESKTOP));
    }
    check_guest(task)?;
    note_guest_driver(task)?;
    // While the install's own session is up, as SYSTEM, and before its shutdown makes the next start
    // the first that counts. It only ever adds a note.
    super::lean::after_install(task);
    super::scan_exclusions::after_install(task);
    // Here, so the first start is already on the card maker's vendor number and needs no second VM.
    set_up_identity(task);
    task.step(steps::SHUTTING_DOWN);
    task.ask_guest("Stop-Computer -Force", QUICK_SECONDS);
    let end = task.now() + Duration::from_secs(INSTALL_STOP_SECONDS);
    while task.pid().is_some() && task.now() < end {
        task.sleep(KEY_POLL);
    }
    if task.pid().is_some() {
        return Err(Failure::new(steps::WOULD_NOT_SHUT_DOWN));
    }
    fs::remove_file(&answer)?;
    task.machine.installing = false;
    task.machine.windows_server = None;
    task.machine.iso.clear();
    task.machine.save(context)?;
    crate::throwaway::installed(task.context, &task.machine)?;
    if !context.second_instance() {
        start_if_there_is_room(task, "Windows")
            .map_err(|why| native_after_install::first_start_failed(task, why))?;
    }
    native_after_install::after_install(task);
    // Last, and after all of it has succeeded: what a recipe's steps do can't undo the install.
    recipe::after_install(task);
    Ok(())
}

#[test]
fn server_setup_uses_an_index_without_a_client_key() {
    let template = windows_guest::TEMPLATE;
    let index = NonZeroU32::new(4).unwrap();
    let answers = server_answer(template, "UTC", "gpupv", "a&b", index, Some("en-US")).unwrap();
    assert!(answers.contains("<Key>/IMAGE/INDEX</Key><Value>4</Value>"));
    assert!(!answers.contains("/IMAGE/NAME") && !answers.contains("<ProductKey>"));
    assert_eq!(answers.matches("<Value>a&amp;b</Value>").count(), 2);
    assert!(answers.contains("<AdministratorPassword>"));
    assert!(
        server_answer(&template.replace("/IMAGE/NAME", "other"), "UTC", "gpupv", "x", index, None).is_err()
    );
    let ambiguous = format!("{template}<Key>/IMAGE/INDEX</Key><Value>1</Value>");
    assert!(server_answer(&ambiguous, "UTC", "gpupv", "x", index, None).is_err());
    let client = windows_guest::fill(template, "UTC", "gpupv", "a&b", None);
    assert!(client.contains("<Key>/IMAGE/NAME</Key><Value>Windows 11 Pro</Value>"));
    assert!(client.contains("<ProductKey>") && !client.contains("<AdministratorPassword>"));
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
