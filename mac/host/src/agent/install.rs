// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Installing a guest, as the agent does it: a thread for each install that runs the steps, keeps
//! the state in the machine's folder, and tells everyone connected as it changes. An install that
//! was running when the agent went away is taken up again where it was.
//!
//! The real steps use the network (`CurlTransport`) and the machines the agent starts. With
//! `InstallConfig::fake` set they use the stand-ins of `install::fake`, so the screens and the
//! command line can be tried with neither.

use super::{Agent, lock};
use crate::install::fake::{FakeGuest, FakeNetwork};
use crate::install::fetch::CurlTransport;
use crate::install::machine::default_sizes;
use crate::install::password;
use crate::install::plan::{Guest, Plan};
use crate::install::remote_access::RemoteAccess;
use crate::install::runner::Runner;
use crate::install::state::{self, InstallInfo, Phase, Source};
use crate::install::steps::{MachineControl, RealSteps, Setup, firmware_dirs_of};
use crate::protocol::{Secret, install_event_line};
use crate::store;
use crate::tools::{self, Places, Tool};
use guesthouse_basics::clock::{Clock, RealClock};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// The programs one install is run with, as the request named them.
#[derive(Debug, Clone, Default)]
pub(super) struct Tools {
    pub windows_express: bool,
    pub keep_windows_auto_logon: bool,
    pub windows_sha256: Option<String>,
    pub qemu: Option<String>,
    pub pvg_host: Option<String>,
    pub driver_dir: Option<PathBuf>,
    pub sizes: Sizes,
    /// Optional custom account name; empty or `None` uses the Mac user's name.
    pub account: Option<String>,
    pub keychain_id: Option<[u8; 16]>,
    /// The guest account's password, in memory only.
    pub password: Option<Secret>,
    /// A Linux guest's desktop as the app sent it.
    pub desktop: Option<String>,
    /// Optional Remote Desktop / SSH services to enable at install.
    pub remote_access: RemoteAccess,
    /// Optional custom directory where the main disk image should be stored.
    pub disk_folder: Option<PathBuf>,
    /// Whether to install Lean Windows.
    pub lean: bool,
}

/// What Customise changed; each left out is the guest's default.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Sizes {
    pub cores: Option<u32>,
    pub memory_mb: Option<u64>,
    pub disk_gb: Option<u64>,
}

#[derive(Default)]
pub(super) struct InstallSlot {
    pub(super) info: Option<InstallInfo>,
    cancel: Option<Arc<AtomicBool>>,
    running: bool,
    pub(super) tools: Tools,
}

impl InstallSlot {
    fn update(&mut self, info: InstallInfo) {
        // The app can supply its Keychain item again on retry. Older callers may
        // still rely on an in-memory retry while the system step is incomplete.
        if !info.needs_answer_password() || (info.state == Phase::Failed && info.keychain_id.is_some()) {
            self.tools.password = None;
        }
        self.info = Some(info);
    }

    /// Whether the install's thread is taking its steps.
    pub(super) fn is_running(&self) -> bool {
        self.running
    }
}

const FAKE_DISK_GB: u64 = 1;
/// Homebrew's QEMU keeps its firmware here; the last fallback for unsigned builds.
const HOMEBREW_FIRMWARE: &str = "/opt/homebrew/share/qemu";
/// The system's tar, which reads ISO 9660 images and xz-packed archives.
const TAR: &str = "/usr/bin/tar";

/// Folders to search for ARM64 UEFI firmware (`edk2-aarch64-code.fd` + vars) during an install.
/// Signed builds stay strictly inside their own app bundle; unsigned builds also check beside
/// configured VMM/QEMU paths, `GUESTHOUSE_FIRMWARE_DIR`, the lab folder and Homebrew's folder.
fn install_firmware_dirs(
    config: &super::Config,
    tools: &Tools,
    exe: Option<&Path>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if config.signed {
        if let Some(vmm) = config.native_vmm.as_deref() {
            dirs.extend(tools::bundle_firmware_dirs(vmm));
        }
        if let Some(exe) = exe {
            dirs.extend(tools::bundle_firmware_dirs(exe));
        }
        if let Some(qemu) = config.qemu.as_deref() {
            dirs.extend(tools::bundle_firmware_dirs(qemu));
        }
    } else {
        if let Some(vmm) = config.native_vmm.as_deref() {
            dirs.extend(tools::firmware_dirs_of(vmm));
        }
        if let Some(exe) = exe {
            dirs.extend(tools::bundle_firmware_dirs(exe));
        }
        let mut qemus: Vec<PathBuf> = tools.qemu.iter().map(PathBuf::from).collect();
        qemus.extend(config.qemu.clone());
        qemus.extend(
            tools::locate(Tool::PvgQemu, &Places::on_this_mac(Tool::PvgQemu, None, None, false))
                .ok()
                .map(|found| found.path),
        );
        dirs.extend(qemus.iter().flat_map(|q| firmware_dirs_of(q)));
        dirs.extend(config.install.firmware_dir.clone());
        dirs.extend(home.and_then(crate::lab::firmware_dir));
        dirs.push(PathBuf::from(HOMEBREW_FIRMWARE));
    }
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

/// The Mac's side of the steps, with the agent's machines behind it.
struct AgentControl {
    agent: Agent,
    tools: Tools,
    machine_dir: PathBuf,
    run_dir: PathBuf,
    /// The install's own clock, the shared one, from where the install began.
    clock: Arc<RealClock>,
}

impl MachineControl for AgentControl {
    fn make_disc(&mut self, folder: &Path, label: &str, out: &Path) -> Result<(), String> {
        let _ = fs::remove_file(out);
        let output = crate::environment::Child::Tool
            .command("hdiutil")
            .args(["makehybrid", "-quiet", "-iso", "-joliet", "-default-volume-name", label, "-o"])
            .arg(out)
            .arg(folder)
            .output()
            .map_err(|e| format!("hdiutil could not be started: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!("The answer disc could not be made: {}", String::from_utf8_lossy(&output.stderr).trim()))
    }

    fn make_stick(&mut self, image: &Path, files: &[PathBuf]) -> Result<(), String> {
        crate::install::stick::make(image, files)
    }

    fn windows_language(&mut self, image: &Path) -> Result<Option<String>, String> {
        crate::install::windows::inspect_installer(image).map(|disc| disc.language)
    }

    fn windows_tools(&mut self, id: &str) -> Option<crate::guest_channel::health::Tools> {
        use crate::guest_channel;
        guest_channel::health::check(&guest_channel::socket_path(&self.agent.shared.config.machines, id))
    }

    fn windows_helper(&mut self, id: &str) -> Result<u64, String> {
        use crate::guest_channel;
        let socket = guest_channel::socket_path(&self.agent.shared.config.machines, id);
        let reply = guest_channel::hello_with_timeout(&socket, Duration::from_secs(2))?;
        if reply.guest != "windows" {
            return Err("Unexpected guest on the Tools channel.".into());
        }
        reply.helper_version.ok_or_else(|| "No Guesthouse Tools version was reported.".into())
    }

    fn windows_clipboard(&mut self, _: &str) -> bool {
        // The helper starts at the sign-in that brought the install here, and looks for its port
        // every few seconds.
        crate::clipboard::answers(&self.run_dir.join("clip.sock"), Duration::from_secs(20))
    }

    fn extract(&mut self, image: &Path, names: &[&str], folder: &Path) -> Result<(), String> {
        fs::create_dir_all(folder).map_err(|e| format!("Cannot make {}: {e}", folder.display()))?;
        let output = crate::environment::Child::Tool
            .command(TAR)
            .arg("-xf")
            .arg(image)
            .arg("-C")
            .arg(folder)
            .args(names)
            .output()
            .map_err(|e| format!("tar could not be started: {e}"))?;
        if let Some(missing) = names.iter().find(|name| !folder.join(name).is_file()) {
            return Err(format!(
                "{missing} could not be taken from {}: {}",
                image.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }

    fn unpack_disk(&mut self, archive: &Path, name: &str, out: &Path) -> Result<(), String> {
        let mut child = crate::environment::Child::Tool
            .command(TAR)
            .arg("-xOf")
            .arg(archive)
            .arg(name)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("tar could not be started: {e}"))?;
        let mut from = child.stdout.take().ok_or("tar gave no output.")?;
        let written = File::create(out).map_err(|e| format!("Cannot make {}: {e}", out.display())).and_then(
            |mut file| crate::install::sparse::copy(&mut from, &mut file).map_err(|e| e.to_string()),
        );
        let output = child.wait_with_output().map_err(|e| format!("tar did not end: {e}"))?;
        match written {
            Ok(_) if output.status.success() => Ok(()),
            Ok(_) => Err(format!(
                "{name} could not be taken from {}: {}",
                archive.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(e) => Err(format!("{name} could not be written to {}: {e}", out.display())),
        }
    }

    fn convert_disk(&mut self, image: &Path, out: &Path) -> Result<(), String> {
        // Pure-Rust qcow2-to-raw conversion runs in-process without QEMU or a control socket.
        crate::install::convert::convert_qcow2_to_raw(image, out)
    }

    fn start(&mut self, id: &str) -> Result<(), String> {
        // The last run's serial log goes first: QEMU starts it again only once it is running, and a
        // step that reads it before then would take the last run's words for this one's (a
        // machine made again under the same name read its old "nothing to boot" and failed at once).
        if matches!(self.machine_state(id).0.as_str(), "off" | "failed") {
            let _ = fs::remove_file(self.run_dir.join("serial.log"));
        }
        self.agent
            .start(
                id,
                self.tools.qemu.as_deref(),
                None,
                self.tools.pvg_host.as_deref(),
                // The installer is not told its scale and rate; the first start from the app is. Its
                // way to the GPU is what machine.json says.
                super::StartAsk::default(),
            )
            .map_err(String::from)
    }

    fn machine_state(&mut self, id: &str) -> (String, Option<String>) {
        let slots = lock(&self.agent.shared.slots);
        match slots.get(id).map(|slot| slot.status()) {
            Some(status) => (status.name(), status.reason().map(String::from)),
            None => ("off".to_string(), None),
        }
    }

    fn serial(&mut self, _: &str) -> String {
        guest_said(&self.run_dir, &self.machine_dir)
    }

    fn press_key(&mut self, _: &str, qcode: &str) -> Result<(), String> {
        crate::vmm::control_for_run_dir(&self.run_dir)
            .send_key(qcode)
            .map_err(|e| format!("Could not press a key in the machine: {e}"))
    }

    fn disk_written(&mut self, _: &str) -> Option<u64> {
        crate::vmm::control_for_run_dir(&self.run_dir).bytes_written().ok().flatten()
    }

    fn disc_read(&mut self, _: &str) -> Option<u64> {
        crate::vmm::control_for_run_dir(&self.run_dir).disc_bytes_read().ok().flatten()
    }

    fn now_ms(&mut self) -> u64 {
        self.clock.now().as_millis() as u64
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.clock.sleep(Duration::from_millis(ms));
    }
}

pub(super) fn validate_tools(guest: Guest, tools: &Tools) -> Result<Option<String>, String> {
    if tools.keep_windows_auto_logon && (guest != Guest::Windows || tools.windows_express) {
        return Err("Automatic sign-in requires unattended Windows setup.".into());
    }
    if tools.windows_express {
        if guest != Guest::Windows
            || tools.account.is_some()
            || tools.password.is_some()
            || tools.keychain_id.is_some()
        {
            return Err("Windows Express takes no account or password.".into());
        }
        let sizes = tools.sizes;
        if sizes.cores.is_some_and(|n| n < 2)
            || sizes.memory_mb.is_some_and(|n| n < 4096)
            || sizes.disk_gb.is_some_and(|n| !(64..=1024).contains(&n))
        {
            return Err("Windows needs at least 2 cores, 4 GiB RAM and a 64–1024 GiB disk.".into());
        }
    }
    if let Some(password) = &tools.password {
        password::check(&password.0)?;
    }
    let custom_account = tools.account.as_deref().map(str::trim).filter(|name| !name.is_empty());
    if let Some(account) = custom_account {
        password::check_account(guest, account)?;
    }
    if let Some(word) = &tools.desktop
        && crate::install::ubuntu::Desktop::parse(word).is_none()
    {
        return Err(format!("{word} is not a desktop this can install."));
    }
    Ok(custom_account.map(str::to_string))
}

pub(super) fn prepare_install_info(
    id: &str,
    guest: Guest,
    source: Source,
    disk_gb: u64,
    custom_account: Option<String>,
    tools: &Tools,
) -> InstallInfo {
    let mut info = InstallInfo::new(id, &Plan::for_guest(guest), source);
    info.windows_express = tools.windows_express;
    info.keep_windows_auto_logon = tools.keep_windows_auto_logon;
    if info.windows_express {
        info.windows_sha256 = tools.windows_sha256.clone();
    }
    if !info.windows_express {
        info.keychain_id = tools.keychain_id;
        info.account = custom_account
            .unwrap_or_else(|| crate::install::windows::account_name(&crate::install::windows::mac_user()));
    }
    info.disk_gb = Some(disk_gb);
    info.desktop = tools.desktop.clone();
    info.remote_desktop = guest == Guest::Windows && tools.remote_access.remote_desktop;
    info.ssh = tools.remote_access.ssh;
    info.lean = guest == Guest::Windows && tools.lean;
    info
}

impl Agent {
    /// Starts installing `guest` in a new machine called `name`. Returns the machine's id.
    pub(super) fn install_start(
        &self,
        name: &str,
        guest: &str,
        file: Option<String>,
        tools: Tools,
    ) -> Result<String, String> {
        let guest =
            Guest::from_name(guest).ok_or_else(|| format!("{guest} is not a guest this can install."))?;
        let machines = &self.shared.config.machines;
        let custom_account = validate_tools(guest, &tools)?;
        let sizes = tools.sizes;
        let (cores, memory_mb, default_disk) =
            default_sizes(guest, std::thread::available_parallelism().map_or(4, |n| n.get() as u32));
        let id = crate::install::machine::create_machine_in(
            machines,
            name,
            guest,
            sizes.cores.unwrap_or(cores),
            sizes.memory_mb.unwrap_or(memory_mb),
            tools.disk_folder.as_deref(),
        )?;
        let source = file.map_or(Source::Download, |path| Source::File { path });
        let info = prepare_install_info(
            &id,
            guest,
            source,
            sizes.disk_gb.unwrap_or(default_disk),
            custom_account,
            &tools,
        );
        {
            let mut slots = lock(&self.shared.slots);
            let slot = slots.entry(id.clone()).or_default();
            slot.install.tools = tools;
            slot.install.info = Some(info.clone());
        }
        let _ = state::save(&machines.join(&id), &info);
        self.publish_install(&id, info);
        self.spawn_install(&id);
        Ok(id)
    }

    /// What the person chose at a failure.
    pub(super) fn install_choose(
        &self,
        id: &str,
        choice: &str,
        path: Option<String>,
        password: Option<Secret>,
    ) -> Result<(), String> {
        let mut info = self.install_info(id).ok_or("There is no install for this machine.")?;
        if info.windows_express && password.is_some() {
            return Err("Windows Express takes no password on retry.".into());
        }
        let done = match choice {
            "try_again" => info.retry(),
            "choose_installer" => path.is_some_and(|path| info.choose_installer(&path)),
            "open_without_driver" => info.open_without_driver(),
            other => return Err(format!("{other} is not something an install can be told.")),
        };
        if !done {
            return Err("That is not offered at this point of the install.".into());
        }
        let _ = state::save(&store::default_folder_of(&self.shared.config.machines, id), &info);
        if let Some(password) = password {
            lock(&self.shared.slots).entry(id.to_string()).or_default().install.tools.password =
                Some(password);
        }
        self.publish_install(id, info);
        self.spawn_install(id);
        Ok(())
    }

    pub(super) fn install_cancel(&self, id: &str) -> Result<(), String> {
        let slots = lock(&self.shared.slots);
        if let Some(info) = slots.get(id).and_then(|slot| slot.install.info.as_ref())
            && info.windows_express
            && !info.can_cancel()
        {
            return Err("Shut down Windows to pause setup. Choose Try Again to resume it.".into());
        }
        let cancel = slots
            .get(id)
            .and_then(|slot| slot.install.cancel.clone())
            .ok_or("There is no install running for this machine.")?;
        cancel.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Every install the agent knows, for a listing.
    pub(super) fn installs(&self) -> Vec<InstallInfo> {
        lock(&self.shared.slots).values().filter_map(|slot| slot.install.info.clone()).collect()
    }

    fn install_info(&self, id: &str) -> Option<InstallInfo> {
        lock(&self.shared.slots)
            .get(id)
            .and_then(|slot| slot.install.info.clone())
            .or_else(|| state::load(&self.shared.config.machines.join(id)))
    }

    pub(super) fn publish_install(&self, id: &str, info: InstallInfo) {
        let line = install_event_line(&info);
        lock(&self.shared.slots).entry(id.to_string()).or_default().install.update(info);
        lock(&self.shared.subscribers).retain(|(_, sender)| sender.send(line.clone()).is_ok());
    }

    /// Takes up the installs that were running when the last agent went away.
    pub(super) fn resume_installs(&self) {
        let Ok(entries) = fs::read_dir(&self.shared.config.machines) else {
            return;
        };
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            let Some(info) = state::load(&entry.path()) else {
                continue;
            };
            if info.state != Phase::Running {
                if info.windows_express
                    && info.state == Phase::Done
                    && entry.path().join("stick.img").is_file()
                    && let Err(error) = crate::install::steps::finish_express_cleanup(&entry.path())
                {
                    eprintln!("Cannot detach the Windows setup stick: {}", error.message);
                }
                // Kept for the screens: done, failed or stopped installs are still listed.
                lock(&self.shared.slots).entry(id).or_default().install.info = Some(info);
                continue;
            }
            lock(&self.shared.slots).entry(id.clone()).or_default().install.info = Some(info);
            self.spawn_install(&id);
        }
    }

    /// Runs the install's steps on a thread, unless one is running for this machine.
    pub(super) fn spawn_install(&self, id: &str) {
        let (cancel, tools) = {
            let mut slots = lock(&self.shared.slots);
            let slot = slots.entry(id.to_string()).or_default();
            if slot.install.running {
                return;
            }
            slot.install.running = true;
            let cancel = Arc::new(AtomicBool::new(false));
            slot.install.cancel = Some(cancel.clone());
            (cancel, slot.install.tools.clone())
        };
        let agent = self.clone();
        let id = id.to_string();
        thread::spawn(move || {
            agent.run_install(&id, cancel, tools);
            lock(&agent.shared.slots).entry(id).or_default().install.running = false;
        });
    }

    fn run_install(&self, id: &str, cancel: Arc<AtomicBool>, mut tools: Tools) {
        let Some(info) = self.install_info(id) else {
            return;
        };
        let config = &self.shared.config;
        let machines = config.machines.clone();
        let support = machines.parent().map(Path::to_path_buf).unwrap_or_else(|| machines.clone());
        let exe = std::env::current_exe().and_then(fs::canonicalize).ok();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let firmware_dirs = install_firmware_dirs(config, &tools, exe.as_deref(), home.as_deref());
        let setup = Setup {
            machines: machines.clone(),
            id: id.to_string(),
            guest: info.guest,
            keep_windows_auto_logon: info.keep_windows_auto_logon,
            // The stand-in install makes a small disk, so it needs no room.
            disk_gb: disk_gb_for(&info, &tools, config.install.fake),
            mac_user: crate::install::windows::mac_user(),
            account: Some(info.account.clone()).filter(|a| !a.is_empty()),
            downloads: support.join("Downloads"),
            password: tools.password.take().map(|p| p.0),
            driver_dir: tools.driver_dir.clone().or_else(|| config.install.driver_dir.clone()),
            check_space: !config.install.fake,
            firmware_dirs,
            desktop: desktop_for(&info, &tools),
            remote_access: RemoteAccess {
                remote_desktop: info.remote_desktop || tools.remote_access.remote_desktop,
                ssh: info.ssh || tools.remote_access.ssh,
            },
            lean: info.lean || tools.lean,
        };
        let real_clock = Arc::new(RealClock::default());
        let clock = {
            let real_clock = Arc::clone(&real_clock);
            move || real_clock.now().as_millis() as u64
        };
        let mut changed = |info: &InstallInfo| self.publish_install(id, info.clone());
        let mut runner =
            Runner { folder: machines.join(id), info, cancel, clock: &clock, changed: &mut changed };
        if config.install.fake {
            let mut network = FakeNetwork;
            let mut control = FakeGuest::quick(runner.info.guest);
            // Slower on request, so a person can watch the screens go through the steps.
            if let Some(ms) =
                crate::environment::text("GUESTHOUSE_INSTALL_FAKE_PAUSE_MS").and_then(|v| v.parse().ok())
            {
                control.real_pause_ms = ms;
            }
            let mut steps = RealSteps { setup, transport: &mut network, control: &mut control };
            runner.run(&mut steps);
        } else {
            let mut network = CurlTransport;
            let mut control = AgentControl {
                agent: self.clone(),
                tools,
                machine_dir: machines.join(id),
                run_dir: store::run_folder(&machines, id),
                clock: real_clock,
            };
            let mut steps = RealSteps { setup, transport: &mut network, control: &mut control };
            runner.run(&mut steps);
        }
    }
}

/// The desktop: what was asked for with this agent, or what the install record kept, or weston.
fn desktop_for(info: &InstallInfo, tools: &Tools) -> crate::install::ubuntu::Desktop {
    tools
        .desktop
        .as_deref()
        .or(info.desktop.as_deref())
        .and_then(crate::install::ubuntu::Desktop::parse)
        .unwrap_or_default()
}

/// The disk an install makes: the stand-in's small one, or what was asked for with this agent, or
/// what the install record kept (so an agent that took the install up again makes the same disk),
/// or the guest's default.
fn disk_gb_for(info: &InstallInfo, tools: &Tools, fake: bool) -> u64 {
    if fake {
        return FAKE_DISK_GB;
    }
    tools.sizes.disk_gb.or(info.disk_gb).unwrap_or(default_sizes(info.guest, 4).2)
}

/// How much of the end of `serial.log` an install reads on each look. What the guest says
/// between two looks is far less, and the file has no limit of its own.
const SERIAL_LOOK_BYTES: u64 = 4 << 20;

/// What the guest has said: the end of `serial.log`, plus the status file on a Windows install
/// stick when present (Windows ARM64 has no inbox driver for QEMU's PL011 serial port).
fn guest_said(run_dir: &Path, machine_dir: &Path) -> String {
    let mut text = serial_end(&run_dir.join("serial.log"), SERIAL_LOOK_BYTES);
    if let Some(stick_text) =
        crate::install::stick::read_text(&machine_dir.join("stick.img"), crate::install::windows::STATUS_FILE)
    {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stick_text);
    }
    text
}

/// The last `most` bytes of a file, as text: what the guest said lately. Bytes that are not
/// UTF-8 are replaced and the rest is kept.
fn serial_end(path: &Path, most: u64) -> String {
    let Ok(mut file) = fs::File::open(path) else { return String::new() };
    let length = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    if file.seek(SeekFrom::Start(length.saturating_sub(most))).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    let _ = file.take(most).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_install_reads_the_end_of_the_serial_log_to_a_limit() {
        let folder = std::env::temp_dir().join(format!("guesthouse-serial-end-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("serial.log");
        assert_eq!(serial_end(&path, 64), "");
        // Bytes that are not text before what the guest says do not hide it.
        let mut said = vec![0xFF; 100];
        said.extend_from_slice(b"\nguesthouse: system installed\n");
        fs::write(&path, &said).unwrap();
        assert!(serial_end(&path, 1 << 20).ends_with("\nguesthouse: system installed\n"));
        // A file longer than the limit gives its last bytes only.
        let mut long = vec![b'x'; 1000];
        long.extend_from_slice(b"guesthouse: first start ok\n");
        fs::write(&path, &long).unwrap();
        let end = serial_end(&path, 64);
        assert_eq!(end.len(), 64);
        assert!(end.ends_with("guesthouse: first start ok\n"));
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn guest_said_joins_serial_log_and_windows_stick_status() {
        let folder = std::env::temp_dir().join(format!("guesthouse-guest-said-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let run = folder.join("run");
        let machine = folder.join("machine");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&machine).unwrap();
        fs::write(run.join("serial.log"), b"Press any key to boot from CD or DVD...").unwrap();
        let status = folder.join(crate::install::windows::STATUS_FILE);
        let mut padded = b"guesthouse: system installed\nguesthouse: driver installed\n".to_vec();
        padded.resize(crate::install::windows::STATUS_BYTES, 0);
        fs::write(&status, &padded).unwrap();
        crate::install::stick::make(&machine.join("stick.img"), &[status]).unwrap();

        let said = guest_said(&run, &machine);
        assert!(said.contains("Press any key"), "{said}");
        assert!(said.contains(crate::install::windows::marker::SYSTEM_INSTALLED), "{said}");
        assert!(said.contains(crate::install::windows::marker::DRIVER_INSTALLED), "{said}");
        let _ = fs::remove_dir_all(&folder);
    }

    fn info(guest: Guest, kept: Option<u64>) -> InstallInfo {
        let mut info = InstallInfo::new("m", &Plan::for_guest(guest), Source::Download);
        info.disk_gb = kept;
        info
    }

    #[test]
    fn automatic_sign_in_is_an_explicit_unattended_windows_choice_that_survives_resume() {
        let mut tools = Tools::default();
        assert!(!tools.keep_windows_auto_logon);
        tools.keep_windows_auto_logon = true;
        assert!(validate_tools(Guest::Ubuntu, &tools).is_err());
        assert!(validate_tools(Guest::Windows, &tools).is_ok());
        let info =
            prepare_install_info("m", Guest::Windows, Source::Download, 64, Some("nick".into()), &tools);
        let mut saved = serde_json::to_value(info).unwrap();
        assert!(serde_json::from_value::<InstallInfo>(saved.clone()).unwrap().keep_windows_auto_logon);
        saved.as_object_mut().unwrap().remove("keep_windows_auto_logon");
        assert!(!serde_json::from_value::<InstallInfo>(saved).unwrap().keep_windows_auto_logon);
        tools.windows_express = true;
        assert!(validate_tools(Guest::Windows, &tools).is_err());
    }

    #[test]
    fn an_agent_that_took_the_install_up_again_makes_the_disk_the_record_kept() {
        let fresh_agent = Tools::default();
        assert_eq!(disk_gb_for(&info(Guest::Windows, Some(96)), &fresh_agent, false), 96);
        // With nothing kept (an older record) it is the guest's default, as before.
        assert_eq!(disk_gb_for(&info(Guest::Windows, None), &fresh_agent, false), 64);
        assert_eq!(disk_gb_for(&info(Guest::Ubuntu, None), &fresh_agent, false), 32);
    }

    #[test]
    fn what_this_agent_was_asked_wins_and_the_stand_in_stays_small() {
        let asked =
            Tools { sizes: Sizes { cores: None, memory_mb: None, disk_gb: Some(40) }, ..Tools::default() };
        assert_eq!(disk_gb_for(&info(Guest::Windows, Some(96)), &asked, false), 40);
        assert_eq!(disk_gb_for(&info(Guest::Windows, Some(96)), &asked, true), FAKE_DISK_GB);
    }

    #[test]
    fn the_agent_drops_the_password_after_setup_and_on_cancel_or_keychain_retry() {
        use crate::install::plan::Step;
        let slot = || InstallSlot {
            tools: Tools { password: Some(Secret("sample".into())), ..Default::default() },
            ..Default::default()
        };
        let mut current = slot();
        let mut state = info(Guest::Debian, None);
        current.update(state.clone());
        assert!(current.tools.password.is_some());
        state.finish_step(Step::InstallSystem);
        current.update(state);
        assert!(current.tools.password.is_none());

        let mut current = slot();
        let mut state = info(Guest::Ubuntu, None);
        state.fail(Step::Fetch, None, "offline");
        current.update(state.clone());
        assert!(current.tools.password.is_some());
        state.keychain_id = Some([1; 16]);
        current.update(state.clone());
        assert!(current.tools.password.is_none());
        let mut current = slot();
        state.cancel();
        current.update(state);
        assert!(current.tools.password.is_none());
    }

    #[test]
    fn the_record_keeps_the_disk_and_not_a_password() {
        let json = serde_json::to_string(&info(Guest::Windows, Some(96))).unwrap();
        assert!(json.contains("\"disk_gb\":96"));
        assert!(!json.to_lowercase().contains("password"));
        let back: InstallInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.disk_gb, Some(96));
        // An older record, with no disk in it, still loads.
        let older = json.replace(",\"disk_gb\":96", "");
        assert_eq!(serde_json::from_str::<InstallInfo>(&older).unwrap().disk_gb, None);
    }

    #[test]
    fn convert_disk_runs_pure_rust_without_qemu() {
        let dir = tempfile::tempdir().unwrap();
        let machines = dir.path().join("Machines");
        let vm = machines.join("fed");
        let run = store::run_folder(&machines, "fed");
        fs::create_dir_all(&vm).unwrap();

        // Minimal 1-cluster qcow2 v3 image (4 KiB virtual disk filled with 0x5a).
        let cs = 4096usize;
        let mut qcow2 = vec![0u8; cs * 4];
        qcow2[0..4].copy_from_slice(b"QFI\xfb");
        qcow2[4..8].copy_from_slice(&3u32.to_be_bytes());
        qcow2[20..24].copy_from_slice(&12u32.to_be_bytes());
        qcow2[24..32].copy_from_slice(&(cs as u64).to_be_bytes());
        qcow2[36..40].copy_from_slice(&1u32.to_be_bytes());
        qcow2[40..48].copy_from_slice(&(cs as u64).to_be_bytes());
        qcow2[96..100].copy_from_slice(&4u32.to_be_bytes());
        qcow2[100..104].copy_from_slice(&104u32.to_be_bytes());
        qcow2[cs..cs + 8].copy_from_slice(&((1u64 << 63) | ((cs * 2) as u64)).to_be_bytes());
        qcow2[cs * 2..cs * 2 + 8].copy_from_slice(&((1u64 << 63) | ((cs * 3) as u64)).to_be_bytes());
        qcow2[cs * 3..cs * 4].fill(0x5a);

        let src = dir.path().join("fedora.qcow2");
        let dst = vm.join("disk.img");
        fs::write(&src, &qcow2).unwrap();

        let agent = Agent::new(crate::agent::Config {
            machines,
            qemu: None,
            native_vmm: None,
            rmhost: None,
            pvg_host: None,
            share: None,
            vdec: None,
            install: crate::agent::InstallConfig::default(),
            signed: true,
            shutdown_timeout: Duration::from_secs(1),
            second_press_after: Duration::from_secs(1),
            start_timeout: Duration::from_secs(1),
        });
        let mut control = AgentControl {
            agent,
            tools: Tools::default(),
            machine_dir: vm,
            run_dir: run,
            clock: Arc::new(RealClock::default()),
        };
        control.convert_disk(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), vec![0x5au8; cs]);
    }

    #[test]
    fn install_firmware_dirs_finds_bundle_firmware_for_unsigned_native_agent_without_qemu() {
        let dir = tempfile::tempdir().unwrap();
        let contents = dir.path().join("Guesthouse.app/Contents");
        let vmm = contents.join("Helpers/guesthouse-vmm");
        let agent = contents.join("MacOS/guesthouse-agent");
        let fw = contents.join("Resources/firmware");

        let config = crate::agent::Config {
            machines: dir.path().join("Machines"),
            qemu: None,
            native_vmm: Some(vmm.clone()),
            rmhost: None,
            pvg_host: None,
            share: None,
            vdec: None,
            install: crate::agent::InstallConfig::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(1),
            second_press_after: Duration::from_secs(1),
            start_timeout: Duration::from_secs(1),
        };
        let dirs = install_firmware_dirs(&config, &Tools::default(), Some(&agent), None);
        assert_eq!(dirs.first(), Some(&fw), "expected bundle firmware first: {dirs:?}");
        assert!(dirs.contains(&PathBuf::from(HOMEBREW_FIRMWARE)));

        // Even if native_vmm is overridden outside the bundle, the agent's own bundle still matches.
        let mut overridden = config.clone();
        overridden.native_vmm = Some(dir.path().join("custom/guesthouse-vmm"));
        let dirs_override = install_firmware_dirs(&overridden, &Tools::default(), Some(&agent), None);
        assert!(dirs_override.contains(&fw), "expected bundle firmware from exe: {dirs_override:?}");

        // Signed agents stay strictly within their bundle, whatever is named elsewhere.
        let mut signed = config;
        signed.signed = true;
        signed.install.firmware_dir = Some(dir.path().join("elsewhere"));
        let named = Tools { qemu: Some("/elsewhere/bin/qemu".into()), ..Tools::default() };
        let dirs_signed = install_firmware_dirs(&signed, &named, Some(&agent), Some(dir.path()));
        assert_eq!(dirs_signed, vec![fw]);
    }
}
