// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The machine store: one folder per machine under the machines folder, each holding a
//! `machine.json` with the machine's settings. The store lists what is there and works out what
//! starting a machine needs from it.

use crate::launch::{DEFAULT_MODES, DEFAULT_SCALE, InstallerBoot, Launch};
use guesthouse_state_core::common::State;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The file in each machine's folder that holds its settings.
pub const MACHINE_FILE: &str = "machine.json";
/// Settings are paths and choices. Disk images and firmware live in separate files.
pub(crate) const MAX_SETTINGS_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn read_settings(file: &Path) -> io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let input = fs::File::options().read(true).custom_flags(libc::O_NONBLOCK).open(file)?;
    let meta = input.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a regular settings file"));
    }
    let limit = MAX_SETTINGS_BYTES as u64;
    let too_large = || io::Error::new(io::ErrorKind::InvalidData, "settings exceed 4 MiB");
    if meta.len() > limit {
        return Err(too_large());
    }
    // Keep the bound even if another writer grows the file after the metadata check.
    let mut text = String::new();
    input.take(limit + 1).read_to_string(&mut text)?;
    if text.len() > MAX_SETTINGS_BYTES {
        return Err(too_large());
    }
    Ok(text)
}

/// Where the app keeps its things, under the user's home folder.
const SUPPORT_UNDER_HOME: &str = "Library/Application Support/Guesthouse";

/// Set to move everything the app keeps (machines, run folders, the agent's socket) somewhere
/// else, for trying the app without touching the real folder.
pub use crate::environment::SUPPORT as SUPPORT_ENV;

/// `~/Library/Application Support/Guesthouse`, or `None` without a home folder.
pub fn support_folder() -> Option<PathBuf> {
    if !crate::environment::support_allowed() {
        return None;
    }
    if let Some(folder) = crate::environment::development(SUPPORT_ENV) {
        return Some(PathBuf::from(folder));
    }
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(SUPPORT_UNDER_HOME))
}

/// The machines folder, `Machines` in the support folder.
pub fn default_folder() -> Option<PathBuf> {
    Some(support_folder()?.join("Machines"))
}

/// The run folder of machine `id`, beside the machines folder: the sockets, log and pid file of
/// a running machine. Kept short, since sockets live in it.
pub fn run_folder(machines: &Path, id: &str) -> PathBuf {
    machines.with_file_name("Run").join(id)
}

/// The mode of a machine's run folder and of the `Run` folder above it: this user only.
pub const RUN_FOLDER_MODE: u32 = 0o700;

/// Makes a machine's run folder (and the `Run` folder above it) readable by this user only. The
/// graphics process and QEMU make their sockets there under the process's umask, which leaves them
/// open to every user of the Mac, so the folder is what keeps them private. Done at every start, so
/// a folder an older version made with the default mode is closed too.
pub fn make_run_folder_private(run_dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(run_dir)?;
    for folder in [run_dir.parent(), Some(run_dir)].into_iter().flatten() {
        fs::set_permissions(folder, fs::Permissions::from_mode(RUN_FOLDER_MODE))?;
    }
    Ok(())
}

/// Makes the `Run` folder itself, for what lives in it before any machine starts (the agent's log,
/// the app's own socket, an install's QEMU), with the same mode.
pub fn make_private_folder(folder: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(folder)?;
    fs::set_permissions(folder, fs::Permissions::from_mode(RUN_FOLDER_MODE))
}

/// What closing the viewer or quitting the app asks the agent to do.
/// Default keeps the viewer independent and follows the app's quit preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnClose {
    #[default]
    Default,
    Keep,
    Pause,
    Shutdown,
}

impl OnClose {
    pub const ALL: [Self; 4] = [Self::Default, Self::Keep, Self::Pause, Self::Shutdown];

    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Keep => "keep",
            Self::Pause => "pause",
            Self::Shutdown => "shutdown",
        }
    }
}

/// What a machine's `machine.json` holds.
#[derive(Deserialize)]
struct Settings {
    name: String,
    kind: String,
    cores: u32,
    memory_mb: u64,
    disk: String,
    #[serde(default)]
    disk_flush: crate::launch::DiskFlush,
    #[serde(default)]
    frames: Option<String>,
    #[serde(default)]
    qmp: Option<String>,
    // What starting needs. A machine with no firmware files is one that something else runs.
    #[serde(default)]
    firmware_code: Option<String>,
    #[serde(default)]
    firmware_vars: Option<String>,
    #[serde(default)]
    stick: Option<String>,
    /// Keep a serial console available after a manual Linux install, even without the ISO.
    #[serde(default)]
    manual_linux: bool,
    /// Set only while a machine is being installed.
    #[serde(default)]
    installer: Option<String>,
    /// An ISO chosen in Storage, independent of the installer's boot media.
    #[serde(default)]
    disc: Option<String>,
    #[serde(default)]
    answer_disc: Option<String>,
    /// The installer's kernel and initrd, taken from its disc, and its kernel line: set only
    /// while an installer that needs them runs.
    #[serde(default)]
    installer_kernel: Option<String>,
    #[serde(default)]
    installer_initrd: Option<String>,
    #[serde(default)]
    installer_command_line: Option<String>,
    #[serde(default)]
    modes: Option<Modes>,
    /// Off unless the person turned it on: nothing listens for other devices by default.
    #[serde(default)]
    allow_remote_view: bool,
    /// A privacy choice, so off unless the person turned it on, as on the Linux host: no text
    /// crosses between the Mac's clipboard and a machine's.
    #[serde(default)]
    clipboard: bool,
    /// Sound for a machine, on unless the person turned it off, as on the Linux host. Off,
    /// the guest's sound card plays into nothing.
    #[serde(default = "default_on")]
    sound: bool,
    /// Whether the machine starts when Guesthouse opens at login.
    #[serde(default)]
    start_with_pc: bool,
    /// Hold a running guest while the Mac sleeps. Off unless explicitly requested.
    #[serde(default)]
    pause_on_sleep: bool,
    #[serde(default)]
    on_close: OnClose,
    #[serde(default)]
    remote_port: Option<u16>,
    /// A Linux machine's processors in x86's memory ordering, which FEX's x86 programs then run
    /// without ordering of their own. Without the key nobody chose, and it is off (`tso_on`). The
    /// app's Processor & Memory card and `guesthouse-vm set` write it (`set_tso`).
    #[serde(default)]
    tso: Option<bool>,
    /// Ask for a larger MTU on the private link between a Linux guest and QEMU.
    /// On by default for Linux NAT; set `"large_mtu": false` in `machine.json` to opt out.
    #[serde(default = "default_on")]
    large_mtu: bool,
    /// Use `virtio-blk-pci` with a dedicated non-polling IOThread (`sys-io`) for a Linux
    /// machine's main boot disk (`bootindex=1`) instead of NVMe. Off by default.
    #[serde(default)]
    system_disk_virtio: bool,
    /// A Linux machine gives the memory its guest has free back to the Mac
    /// (`launch::BALLOON_DEVICE`). Off without the key; the app's Processor & Memory card sets it
    /// (`set_memory_give_back`).
    #[serde(default)]
    memory_give_back: bool,
    /// Paravirtual host-swap size in MiB for a Linux machine (`ram-swap` block device).
    /// Absent or `Some(0)` disables it (`set_host_swap_mb`).
    #[serde(default)]
    host_swap_mb: Option<u64>,
    /// Host folder shared with this machine, or absent for none.
    #[serde(default)]
    shared_folder: Option<String>,
    #[serde(default)]
    share_drive: Option<String>,
    #[serde(default)]
    mac_folders: crate::share::folders::Folders,
    #[serde(default)]
    share_quarantine: bool,
    /// Whether the guest can only read the shared folder.
    #[serde(default)]
    shared_folder_read_only: Option<bool>,
    /// Opt in to the experimental Mac VirtIO-FS device.
    #[serde(default)]
    shared_folder_virtiofs: bool,
    #[serde(default, deserialize_with = "share_settings::deserialize_virtiofs_cache_ms")]
    shared_folder_virtiofs_cache_ms: Option<u32>,
    /// Only an explicit Read Only change on an existing VirtIO-FS share sets this.
    #[serde(default)]
    shared_folder_virtiofs_write: Option<VirtioFsFolder>,
    /// Access to dotfiles is independent of permission to write.
    #[serde(default)]
    shared_folder_virtiofs_project: Option<VirtioFsFolder>,
    /// Whether each start runs on disposable APFS clones without keeping changes.
    #[serde(default)]
    throwaway: bool,
    /// Whether an automatic snapshot is taken before risky changes.
    #[serde(default)]
    auto_snapshot: bool,
    /// Optional custom directory where the main disk image was stored.
    #[serde(default)]
    disk_folder: Option<String>,
    /// Extra virtual disks attached to this machine.
    #[serde(default)]
    extra_disks: Vec<crate::extra_disks::ExtraDisk>,
    /// Networking mode, port forwards, and optional custom MAC.
    #[serde(default)]
    network: crate::network::NetworkSettings,
    /// Virtual TPM 2.0 (`swtpm`) enabled for this machine.
    #[serde(default)]
    tpm: bool,
    /// Secure Boot firmware enabled for this machine.
    #[serde(default)]
    secure_boot: bool,
    /// Allows `ruxn-mcp` to list and control this machine (`guesthouse-vm mcp-screen`).
    #[serde(default)]
    allow_mcp: bool,
    /// Preferred VMM backend (`"auto"`, `"qemu"`, or `"guesthouse-vmm"`).
    #[serde(default)]
    vmm: crate::vmm::VmmPreference,
    /// Require hypervisor confinement (`guesthouse-vmm`) and refuse any fallback to unconfined QEMU.
    #[serde(default)]
    require_confinement: bool,
}

impl Settings {
    fn tso_on(&self) -> bool {
        self.kind == crate::launch::LINUX && self.tso.unwrap_or(false)
    }
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct Machine {
    /// The machine's folder name, which names it to the agent and in its run folder.
    pub id: String,
    pub name: String,
    pub kind: String,
    pub cores: u32,
    pub memory_mb: u64,
    pub disk: String,
    pub disk_flush: crate::launch::DiskFlush,
    /// The bootstrap name the machine's screen is published under, if it has one.
    pub frames: Option<String>,
    /// The QMP socket that takes the machine's input, if it has one.
    pub qmp: Option<String>,
    /// The socket of a Linux or Windows machine's clipboard port, if the agent starts it.
    pub clipboard: Option<String>,
    /// The socket of a Linux or Windows machine's guest agent port, if the agent starts it.
    pub guest_agent: Option<String>,
    /// Where it stands as the store knows it (always off); the agent knows better once it runs.
    pub state: State,
    /// The machine's own folder.
    pub folder: String,
    /// Whether the agent can start it: it names its firmware files.
    pub startable: bool,
    /// The display modes the device offers, as `WIDTHxHEIGHT@HZ`, the first being the one it
    /// starts in. Empty for a machine the app does not start, whose modes it cannot know.
    pub modes: Vec<String>,
    /// Whether the person allowed other devices to view this machine's screen.
    pub remote_view: bool,
    /// Whether the person turned on sharing copied text with this machine (`clipboard`).
    pub clipboard_shared: bool,
    /// Whether the machine's sound plays on the Mac (`sound`, on unless turned off).
    pub sound: bool,
    /// Whether the machine starts when Guesthouse opens at login (`start_with_pc`, off unless turned on).
    pub start_with_pc: bool,
    /// Whether a Linux machine gives its guest's free memory back to the Mac (`memory_give_back`):
    /// its start then needs less memory free than its whole size.
    pub memory_give_back: bool,
    /// Paravirtual host-swap size in MiB for a Linux machine (`host_swap_mb`), when configured.
    #[serde(default)]
    pub host_swap_mb: Option<u64>,
    /// Whether a Linux machine's processors run in x86's memory ordering from its next start (`tso`).
    pub tso: bool,
    /// What was chosen for it, `None` for auto. `tso` is what comes of that.
    #[serde(skip)]
    pub(crate) tso_choice: Option<bool>,
    /// Whether a Linux machine's main system disk uses `virtio-blk-pci` with a dedicated IOThread.
    pub system_disk_virtio: bool,
    pub pause_on_sleep: bool,
    pub on_close: OnClose,
    /// The port the screen is shared on, once one has been chosen for this machine.
    pub remote_port: Option<u16>,
    /// Host folder shared with this machine, if set.
    pub shared_folder: Option<String>,
    /// Whether the shared folder is read-only to the guest.
    pub shared_folder_read_only: bool,
    /// Whether a Linux guest uses VirtIO-FS instead of 9p.
    pub shared_folder_virtiofs: bool,
    /// Maximum age of cached VirtIO-FS metadata, in milliseconds (defaults to 1000 for VirtIO-FS).
    pub shared_folder_virtiofs_cache_ms: u32,
    #[serde(skip)]
    pub(crate) shared_folder_virtiofs_cache_ms_explicit: bool,
    /// Whether this VirtIO-FS folder exposes project files to the guest.
    pub shared_folder_project_files: bool,
    #[serde(skip)]
    pub(crate) virtiofs_folder: Option<VirtioFsFolder>,
    /// WebDAV URL inside Windows (`http://10.0.2.4/<key>/`) when sharing is set up.
    pub share_address: Option<String>,
    pub share_drive: Option<char>,
    pub mac_folders: crate::share::folders::Folders,
    pub share_quarantine: bool,
    /// Whether each start runs on disposable clones so disk/NVRAM changes are discarded on stop.
    pub throwaway: bool,
    /// Whether this throwaway copy deletes itself once a run finishes and stops.
    pub delete_when_stopped: bool,
    /// Whether an automatic snapshot is taken before risky changes.
    pub auto_snapshot: bool,
    /// Optional custom directory where the main disk image was stored.
    pub disk_folder: Option<String>,
    /// Extra virtual disks attached to this machine (paths resolved).
    pub extra_disks: Vec<crate::extra_disks::ExtraDisk>,
    /// Networking mode, port forwards, and optional custom MAC.
    pub network: crate::network::NetworkSettings,
    /// Saved Remote Desktop enabled flag (`remote-access.json`) for Windows guests.
    pub remote_desktop: Option<bool>,
    /// Saved SSH enabled flag (`remote-access.json`) for Windows or Linux guests.
    pub ssh: Option<bool>,
    /// Virtual TPM 2.0 enabled for this machine.
    pub tpm: bool,
    /// Secure Boot firmware enabled for this machine.
    pub secure_boot: bool,
    /// Whether `ruxn-mcp` is allowed to list and control this machine.
    pub allow_mcp: bool,
    /// Preferred VMM backend (`"auto"`, `"qemu"`, or `"guesthouse-vmm"`).
    #[serde(default)]
    pub vmm: crate::vmm::VmmPreference,
    /// Whether this machine requires hypervisor confinement and must never fall back to unconfined QEMU.
    #[serde(default)]
    pub require_confinement: bool,
    #[serde(skip)]
    pub launch: Option<Launch>,
}

impl Machine {
    /// Evaluates total host commitment (`memory_mb + hostmem_bar2 + host_swap_mb`) against
    /// `host_ram_mb` (or macOS `hw.memsize` when `None`).
    pub fn memory_budget(
        &self,
        qemu_supports_hostmem: bool,
        host_ram_mb: Option<u64>,
    ) -> crate::launch::MemoryBudget {
        let host_mb =
            host_ram_mb.unwrap_or_else(|| crate::telemetry::host_total_memory_bytes() / (1024 * 1024));
        let env_override =
            crate::environment::development(crate::launch::HOSTMEM_ENV).and_then(|v| v.into_string().ok());
        let swap_mb = self.launch.as_ref().map_or(self.host_swap_mb.unwrap_or(0), |l| l.host_swap_mb);
        let explicit = self.launch.as_ref().and_then(|l| (l.hostmem_mb > 0).then_some(l.hostmem_mb));
        crate::launch::budget_for_launch_with_override(
            &self.kind,
            qemu_supports_hostmem,
            self.memory_mb,
            swap_mb,
            explicit,
            host_mb,
            env_override.as_deref(),
        )
    }
}

/// A folder that looked like a machine but could not be read, and why.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub folder: String,
    pub reason: String,
}

#[derive(Serialize, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub machines: Vec<Machine>,
    pub skipped: Vec<Skipped>,
}

/// Lists the machines in `folder`, sorted by name. A missing folder means no machines yet.
/// Plain files are ignored; a folder whose `machine.json` is missing or broken is skipped and
/// reported, so one bad machine never hides the others.
pub fn list(folder: &Path) -> io::Result<Listing> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Listing::default()),
        Err(error) => return Err(error),
    };

    let mut listing = Listing::default();
    for entry in entries {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        match read_machine(&path) {
            Ok(machine) => listing.machines.push(machine),
            Err(reason) => listing.skipped.push(Skipped { folder: path.display().to_string(), reason }),
        }
    }
    listing.machines.sort_by(|a, b| a.name.cmp(&b.name));
    listing.skipped.sort_by(|a, b| a.folder.cmp(&b.folder));
    Ok(listing)
}

/// The machine in `folder`, wherever that is: an import reads the one it is staging.
pub(crate) fn machine_in(folder: &Path) -> Result<Machine, String> {
    read_machine(folder)
}

fn read_machine(folder: &Path) -> Result<Machine, String> {
    let text = read_settings(&folder.join(MACHINE_FILE))
        .map_err(|error| format!("cannot read {MACHINE_FILE}: {error}"))?;
    let settings: Settings =
        serde_json::from_str(&text).map_err(|error| format!("{MACHINE_FILE} is not valid: {error}"))?;
    let id = folder.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let tso = settings.tso_on();
    let launch = launch_for(folder, &id, &settings);
    // A machine the agent starts gets its screen and input names made up; one run by hand
    // keeps what its file says.
    let (frames, qmp) = match &launch {
        Some(launch) => (
            settings.frames.or(Some(launch.frame_name.clone())),
            settings.qmp.or(Some(launch.input_socket.display().to_string())),
        ),
        None => (settings.frames, settings.qmp),
    };
    let memory_give_back = settings.kind == crate::launch::LINUX && settings.memory_give_back;
    let host_swap_mb =
        if settings.kind == crate::launch::LINUX { settings.host_swap_mb.filter(|&mb| mb > 0) } else { None };
    let tso_choice = settings.tso.filter(|_| settings.kind == crate::launch::LINUX);
    let system_disk_virtio = settings.kind == crate::launch::LINUX && settings.system_disk_virtio;
    let shared_folder = settings.shared_folder.filter(|path| !path.is_empty());
    let virtiofs_folder = shared_folder
        .as_deref()
        .filter(|_| settings.shared_folder_virtiofs && settings.kind == crate::launch::LINUX)
        .and_then(|path| VirtioFsFolder::resolve(path).ok());
    let shared_folder_virtiofs_cache_ms_explicit =
        virtiofs_folder.is_some() && settings.shared_folder_virtiofs_cache_ms.is_some();
    let shared_folder_virtiofs_cache_ms = if virtiofs_folder.is_some() {
        settings.shared_folder_virtiofs_cache_ms.unwrap_or(DEFAULT_VIRTIOFS_CACHE_MS)
    } else {
        0
    };
    let shared_folder_project_files =
        virtiofs_folder.is_some() && virtiofs_folder == settings.shared_folder_virtiofs_project;
    let shared_folder_read_only = if settings.shared_folder_virtiofs {
        settings.shared_folder_read_only != Some(false)
            || virtiofs_folder.is_none()
            || virtiofs_folder != settings.shared_folder_virtiofs_write
    } else {
        // A leftover VirtIO-FS grant cannot authorize a different transport.
        settings.shared_folder_virtiofs_write.is_some() || settings.shared_folder_read_only.unwrap_or(false)
    };
    let share_address = if (shared_folder.is_some() || settings.mac_folders.enabled)
        && settings.kind == crate::launch::WINDOWS
    {
        crate::share::existing_share_key(folder).map(|key| guesthouse_share_core::share_address(&key))
    } else {
        None
    };
    let delete_when_stopped = folder.join(crate::throwaway::DELETE_WHEN_STOPPED).exists();
    let disk_folder = settings.disk_folder.filter(|p| !p.trim().is_empty());
    let extra_disks = settings
        .extra_disks
        .into_iter()
        .map(|d| crate::extra_disks::ExtraDisk { path: resolve(folder, &d.path).display().to_string(), ..d })
        .collect();
    let remote_access = crate::guest_manage::read_remote_access(folder);
    Ok(Machine {
        id,
        name: settings.name,
        kind: settings.kind,
        cores: settings.cores,
        memory_mb: settings.memory_mb,
        disk: resolve(folder, &settings.disk).display().to_string(),
        disk_flush: settings.disk_flush,
        frames,
        qmp,
        clipboard: launch
            .as_ref()
            .filter(|launch| crate::launch::has_clipboard_port(&launch.kind))
            .map(|launch| launch.clipboard_socket.display().to_string()),
        guest_agent: launch
            .as_ref()
            .filter(|launch| crate::launch::has_clipboard_port(&launch.kind))
            .map(|launch| launch.guest_agent_socket.display().to_string()),
        state: State::Off,
        folder: folder.display().to_string(),
        startable: launch.is_some(),
        modes: launch.as_ref().map(|l| l.modes.clone()).unwrap_or_default(),
        remote_view: settings.allow_remote_view,
        clipboard_shared: settings.clipboard,
        sound: settings.sound,
        start_with_pc: settings.start_with_pc,
        memory_give_back,
        host_swap_mb,
        tso,
        tso_choice,
        system_disk_virtio,
        pause_on_sleep: settings.pause_on_sleep,
        on_close: settings.on_close,
        remote_port: settings.remote_port,
        shared_folder,
        shared_folder_read_only,
        shared_folder_virtiofs: settings.shared_folder_virtiofs,
        shared_folder_virtiofs_cache_ms,
        shared_folder_virtiofs_cache_ms_explicit,
        shared_folder_project_files,
        virtiofs_folder,
        share_address,
        mac_folders: settings.mac_folders,
        share_quarantine: settings.share_quarantine,
        share_drive: settings
            .share_drive
            .and_then(|s| s.parse::<char>().ok())
            .filter(char::is_ascii_uppercase),
        throwaway: settings.throwaway,
        delete_when_stopped,
        auto_snapshot: settings.auto_snapshot,
        disk_folder,
        extra_disks,
        network: settings.network,
        remote_desktop: remote_access.remote_desktop,
        ssh: remote_access.ssh,
        tpm: settings.tpm,
        secure_boot: settings.secure_boot,
        allow_mcp: settings.allow_mcp,
        vmm: settings.vmm,
        require_confinement: settings.require_confinement,
        launch,
    })
}

/// Reads machine `id`'s `machine.json`, lets `edit` mutate it, and writes it back atomically.
pub(crate) fn update_settings_json(
    machines: &Path,
    id: &str,
    edit: impl FnOnce(&mut serde_json::Value) -> Result<(), String>,
) -> Result<(), String> {
    let machine = find(machines, id)?;
    // The JSON file itself is replaced on every write, so edits through here take turns on the
    // machine's folder: a second one waits for the first instead of writing back what it read
    // before the first was written. `edit` must not call this again for the same machine.
    let folder =
        fs::File::open(&machine.folder).map_err(|e| format!("Cannot open {}: {e}", machine.folder))?;
    folder.lock().map_err(|e| format!("Cannot lock {} for a settings change: {e}", machine.name))?;
    let file = Path::new(&machine.folder).join(MACHINE_FILE);
    let text = read_settings(&file).map_err(|e| format!("Cannot read {MACHINE_FILE}: {e}"))?;
    let mut settings: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("{MACHINE_FILE} is not valid: {e}"))?;
    edit(&mut settings)?;
    crate::create::write_settings(Path::new(&machine.folder), &settings)
        .map_err(|e| format!("Cannot write {MACHINE_FILE}: {e}"))
}

/// Allows or forbids `ruxn-mcp` from listing and controlling machine `id`.
pub fn set_allow_mcp(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        settings["allow_mcp"] = on.into();
        Ok(())
    })
}

/// Returns the VMM backend preference configured in `machine.json` (`VmmPreference::Auto` when absent).
pub fn vmm_preference(machines: &Path, id: &str) -> Result<crate::vmm::VmmPreference, String> {
    find(machines, id).map(|machine| machine.vmm)
}

/// Saves the VMM backend preference (`"auto"`, `"qemu"`, or `"guesthouse-vmm"`) in `machine.json`.
pub fn set_vmm(machines: &Path, id: &str, vmm: crate::vmm::VmmPreference) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        settings["vmm"] = vmm.name().into();
        Ok(())
    })
}

/// Requires or relaxes mandatory hypervisor confinement (`require_confinement`) in `machine.json`.
pub fn set_require_confinement(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        settings["require_confinement"] = on.into();
        Ok(())
    })
}

mod linux_switches;
pub use linux_switches::{set_host_swap_mb, set_memory_give_back, set_system_disk_virtio, set_tso};

pub fn set_on_close(machines: &Path, id: &str, action: OnClose) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        settings["on_close"] = action.name().into();
        Ok(())
    })
}

/// Read by the agent at each sleep notification, including for machines already running.
pub fn set_pause_on_sleep(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        settings["pause_on_sleep"] = on.into();
        Ok(())
    })
}

/// A larger link is meaningful only on Linux with QEMU user networking.
pub fn set_large_mtu(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        if settings["kind"] != crate::launch::LINUX
            || settings["network"]["mode"].as_str().is_some_and(|mode| mode != "nat")
        {
            return Err("Large MTU requires a Linux machine on Shared (NAT).".into());
        }
        settings["large_mtu"] = on.into();
        Ok(())
    })
}

mod share_settings;
pub(crate) use share_settings::{
    DEFAULT_VIRTIOFS_CACHE_MS, MAX_VIRTIOFS_CACHE_MS, VirtioFsFolder, set_share_cache_ms,
};
pub use share_settings::{
    set_share_project_files, set_share_read_only, set_share_virtiofs, set_shared_folder,
};

/// Whether the `machine.json` at `file` has the clipboard on. Off when the key is absent, or the
/// file is missing or not valid.
pub fn clipboard_enabled(file: &Path) -> bool {
    read_settings(file)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|settings| settings["clipboard"].as_bool())
        .unwrap_or(false)
}

fn default_on() -> bool {
    true
}

/// A path from `machine.json`: as it is when absolute, else inside the machine's own folder.
fn resolve(folder: &Path, path: &str) -> PathBuf {
    folder.join(path)
}

/// The installer's kernel for the firmware, when the machine names both its files.
fn installer_boot(folder: &Path, settings: &Settings) -> Option<InstallerBoot> {
    Some(InstallerBoot {
        kernel: resolve(folder, settings.installer_kernel.as_deref()?),
        initrd: resolve(folder, settings.installer_initrd.as_deref()?),
        command_line: settings.installer_command_line.clone().unwrap_or_default(),
    })
}

/// The file in a machine's folder that keeps the last mode its screen window had, which the
/// graphics process took.
pub const SCREEN_MODE_FILE: &str = "screen-mode";

/// The modes of a machine whose file names none. Both Linux and Windows guests start at the
/// size their screen window last had (`standard_modes_at`). With no size kept, run.sh's largest
/// comes first (`1920x1080@60`), so the guest starts at a size worth showing before the window,
/// if any, gives its own.
fn default_modes(folder: &Path) -> Vec<String> {
    let last = fs::read_to_string(folder.join(SCREEN_MODE_FILE)).unwrap_or_default();
    standard_modes_at(last.trim())
        .unwrap_or_else(|| DEFAULT_MODES.iter().rev().map(|mode| mode.to_string()).collect())
}

/// The mode `first` with the standard sizes no larger behind it: a guest's driver or compositor
/// may take the largest whatever the order, as pvg-host's own window knows. They have `first`'s
/// refresh rate, since the Windows driver holds a full-screen program to its mode's rate. `None`
/// when `first` is no mode.
fn standard_modes_at(first: &str) -> Option<Vec<String>> {
    use guesthouse_helper_mac::modes::parse;
    let (width, height, hz) = parse(first)?;
    let behind = DEFAULT_MODES
        .iter()
        .rev()
        .filter_map(|mode| parse(mode))
        .filter(|&(w, h, _)| w <= width && h <= height && (w, h) != (width, height))
        .map(|(w, h, _)| format!("{w}x{h}@{hz}"));
    Some(std::iter::once(first.to_string()).chain(behind).collect())
}

/// What the graphics process of the machine in `folder` is asked to offer when its screen window
/// wants `mode`: what a start at that size offers, whatever size the machine started at. For a
/// machine whose file names its modes, `mode` alone, which the graphics process puts before the
/// named ones no larger.
pub(crate) fn modes_for_window(folder: &Path, mode: &str) -> Vec<String> {
    let names_none = read_settings(&folder.join(MACHINE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|settings| settings["modes"].is_null());
    names_none.then(|| standard_modes_at(mode)).flatten().unwrap_or_else(|| vec![mode.to_string()])
}

/// The width and height of `text` when it is a mode a guest can be given.
fn mode_size(text: &str) -> Option<(u32, u32)> {
    guesthouse_helper_mac::modes::parse(text).map(|(w, h, _)| (w.into(), h.into()))
}

/// Refuse excess entries as the list is decoded, before building the launch arguments.
struct Modes(Vec<String>);

impl<'de> Deserialize<'de> for Modes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use guesthouse_helper_mac::modes::MAX_MODES;
        use serde::de::{Error, SeqAccess, Visitor};
        struct List;
        impl<'de> Visitor<'de> for List {
            type Value = Modes;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "1 to {MAX_MODES} display modes")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Modes, A::Error> {
                let mut modes = Vec::new();
                while let Some(mode) = seq.next_element::<String>()? {
                    if modes.len() == MAX_MODES || mode_size(&mode).is_none() {
                        return Err(Error::custom(format!(
                            "expected up to {MAX_MODES} modes from 320x200 to 5120x2880 at 1 to 240 Hz"
                        )));
                    }
                    modes.push(mode);
                }
                if modes.is_empty() {
                    return Err(Error::custom("modes cannot be empty"));
                }
                Ok(Modes(modes))
            }
        }
        deserializer.deserialize_seq(List)
    }
}

/// Keeps `mode`, which the graphics process of the machine in `folder` took for its screen
/// window, as the first mode of its next start. Nothing for a mode that is not one.
pub fn remember_screen_mode(folder: &Path, _kind: &str, mode: &str) -> io::Result<()> {
    if mode_size(mode).is_none() {
        return Ok(());
    }
    // Through a file beside it renamed over it, so an agent starting the machine meanwhile reads
    // the old mode or the new one, never half of one.
    let next = folder.join(format!("{SCREEN_MODE_FILE}.new"));
    fs::write(&next, format!("{mode}\n"))?;
    fs::rename(&next, folder.join(SCREEN_MODE_FILE))
}

/// What starting needs, when the machine names its firmware files.
fn launch_for(folder: &Path, id: &str, settings: &Settings) -> Option<Launch> {
    let code = settings.firmware_code.as_deref()?;
    let vars = settings.firmware_vars.as_deref()?;
    let run_dir = run_folder(folder.parent()?, id);
    let modes = settings.modes.as_ref().map_or_else(|| default_modes(folder), |modes| modes.0.clone());
    Some(Launch {
        kind: settings.kind.clone(),
        // The app says Sharp or Standard when it starts the machine.
        scale: DEFAULT_SCALE,
        // The Mac's, when the machine starts (agent).
        keyboard: None,
        // The QEMU's, when the machine starts (agent).
        sound: false,
        sound_on: settings.sound,
        tso: settings.tso_on(),
        large_mtu: settings.kind == crate::launch::LINUX
            && settings.network.mode == crate::network::NetworkMode::Nat
            && settings.large_mtu,
        memory_give_back: settings.kind == crate::launch::LINUX && settings.memory_give_back,
        host_swap_mb: if settings.kind == crate::launch::LINUX {
            crate::launch::host_swap_mb_override().or(settings.host_swap_mb).unwrap_or(0)
        } else {
            0
        },
        kosm_input: false,
        kosm_bus: false,
        kosm_bus_services: Default::default(),
        kosm_fs_bin: None,
        kosm_rom: Some(folder.join(crate::launch::KOSM_ROM_FILE)).filter(|rom| rom.is_file()),
        hostmem_mb: 0,
        host_socket: run_dir.join("host.sock"),
        host_control: run_dir.join("control.sock"),
        cores: settings.cores,
        memory_mb: settings.memory_mb,
        disk: resolve(folder, &settings.disk),
        disk_flush: settings.disk_flush,
        system_disk_virtio: settings.kind == crate::launch::LINUX && settings.system_disk_virtio,
        firmware_code: resolve(folder, code),
        firmware_vars: resolve(folder, vars),
        stick: settings.stick.as_deref().map(|path| resolve(folder, path)),
        disc: settings.disc.as_deref().map(|path| resolve(folder, path)),
        manual_linux: settings.kind == crate::launch::LINUX && settings.manual_linux,
        installer: settings.installer.as_deref().map(|path| resolve(folder, path)),
        disk_first: false,
        answer_disc: settings.answer_disc.as_deref().map(|path| resolve(folder, path)),
        installer_boot: installer_boot(folder, settings),
        modes,
        frame_name: format!("guesthouse.{id}"),
        control_socket: run_dir.join("qmp.sock"),
        input_socket: run_dir.join("input.sock"),
        remote_socket: run_dir.join("remote.sock"),
        clipboard_socket: run_dir.join("clip.sock"),
        guest_agent_socket: run_dir.join("agent.sock"),
        app_windows_socket: (settings.kind == crate::launch::WINDOWS && folder.join("app-windows").is_file())
            .then(|| run_dir.join("apps.sock")),
        shared_folder: None,
        extra_disks: settings
            .extra_disks
            .iter()
            .map(|d| crate::launch::ExtraDiskLaunch {
                path: resolve(folder, &d.path),
                read_only: d.read_only,
                controller: d.controller,
            })
            .collect(),
        network: settings.network.clone(),
        tpm_state: settings.tpm.then(|| folder.join(crate::security::TPM_DIR)),
        tpm_socket: settings.tpm.then(|| run_dir.join(crate::security::TPM_SOCKET)),
        secure_boot: settings.secure_boot,
        vmm: settings.vmm,
        run_dir,
    })
}

/// A machine's folder, by its id.
pub fn default_folder_of(machines: &Path, id: &str) -> PathBuf {
    machines.join(id)
}

/// Reads one machine by its folder name, for the agent.
pub fn find(machines: &Path, id: &str) -> Result<Machine, String> {
    if id.is_empty() || id.contains('/') || id.starts_with('.') {
        return Err(format!("no machine called {id}"));
    }
    let folder = machines.join(id);
    if !folder.is_dir() {
        return Err(format!("no machine called {id}"));
    }
    read_machine(&folder)
}

/// Changes the drive for the next start. A live drive belongs to the agent.
pub fn set_disc(machines: &Path, id: &str, path: Option<&str>) -> Result<(), String> {
    let machine = find(machines, id)?;
    crate::snapshots::refuse_unless_stopped(machines, &machine)?;
    check_disc(path)?;
    remember_disc(machines, id, path)
}

pub(crate) fn check_disc(path: Option<&str>) -> Result<(), String> {
    if let Some(path) = path {
        let file = Path::new(path);
        if !file.is_absolute()
            || !file.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
            || !file.is_file()
        {
            return Err(format!("Choose an existing ISO file: {path}"));
        }
    }
    Ok(())
}

pub(crate) fn remember_disc(machines: &Path, id: &str, path: Option<&str>) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        if let Some(path) = path {
            settings["disc"] = path.into();
        } else if let Some(object) = settings.as_object_mut() {
            object.remove("disc");
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests;
