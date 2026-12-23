// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What starting a machine runs: the launch specification and command line of
//! `guesthouse-pvg-host`, the graphics process. Paths here are absolute, so nothing depends on
//! where the agent was started.
//!
//! Keys older versions wrote to `machine.json` for a choice of graphics device (`graphics`,
//! `graphics_device`, `default_graphics_device`, `guest_graphics`, `option_rom`) are ignored.

use crate::extra_disks::DiskController;
use std::path::{Path, PathBuf};

/// The modes the device offers when a machine names none, as in run.sh.
pub const DEFAULT_MODES: [&str; 4] = ["640x480@60", "1024x768@60", "1280x800@60", "1920x1080@60"];

/// The `kind` in `machine.json` that gets a network and a scale.
pub const LINUX: &str = "linux";
/// The `kind` of a machine the app made for Windows.
pub const WINDOWS: &str = "windows";

/// A Linux machine's network card, on QEMU's user-mode network. With no option ROM: the
/// firmware has no use for booting from the network, and QEMU then needs no `efi-virtio.rom`
/// from its data folder, which a QEMU copied out of its build folder does not find.
pub const NETWORK_DEVICE: &str = "virtio-net-pci,netdev=net,romfile=";
/// QEMU's own NAT, with the Mac's loopback out of the guest's reach: 10.0.2.2 leads to no service on
/// it. `host-loopback=off` is in qemu/mac/patches/0007-host-loopback.patch.
pub const NETWORK: &str = "user,id=net,host-loopback=off";

/// The firmware file (QEMU's `-fw_cfg`) a Linux guest reads its scale from: `1` or `2`.
pub const SCALE_FILE: &str = "opt/com.ruxn.guesthouse/scale";

/// The firmware file a Linux guest reads its keyboard's layout from, as XKB names it: the layout,
/// and the variant after a space (`de`, `ch fr`). Only when the Mac's is known.
pub const KEYBOARD_FILE: &str = "opt/com.ruxn.guesthouse/keyboard";

/// The clipboard's port: a serial port of virtio's with this name, which the Mac has as a socket
/// in the run folder (`clipboard`). A Linux guest has it as `/dev/virtio-ports/NAME`, a Windows
/// guest with virtio-win's serial driver (`vioser`) as `\\.\Global\NAME`.
pub const PORTS_DEVICE: &str = "virtio-serial-pci,id=ports";
pub const CLIPBOARD_PORT: &str = crate::clipboard::PORT_NAME;
pub const GUEST_AGENT_PORT: &str = crate::guest_channel::PORT_NAME;
pub const VDEC_PORT: &str = "com.ruxn.guesthouse.vdec";

/// The firmware file a Linux guest reads its shared folder type and access mode from.
pub const SHARE_FILE: &str = "opt/com.ruxn.guesthouse/share";
/// Mount tag used for `virtio-9p-pci` in Linux guests.
pub const SHARE_MOUNT_TAG: &str = "guesthouse-share";
/// Relative to the machine's private run folder, the working directory of QEMU and the server.
pub const WEBDAV_SOCKET: &str = "share.sock";
/// The VirtIO-FS mount tag stays the same for both access modes.
pub const VIRTIOFS_TAG: &str = "guesthouse-fs";

/// The firmware file a Linux guest learns from that its processors run in x86's memory ordering:
/// `1`, there only when they do. Only then may the guest turn off the ordering FEX makes for x86
/// programs.
pub const TSO_FILE: &str = "opt/com.ruxn.guesthouse/tso";

/// A Linux machine's source of random numbers (QEMU's built-in backend reads the Mac's). Windows
/// has no driver for it on the Mac's install path.
pub const RNG_DEVICE: &str = "virtio-rng-pci,id=rng";

/// A Linux machine's balloon, when its `machine.json` asks for memory to be given back
/// (`Launch::memory_give_back`). The guest reports blocks of memory it has free (free page
/// reporting, 2 MiB blocks in Linux), and QEMU gives them back to the Mac
/// (qemu/mac/patches/0014-physmem-darwin-discard.patch). With deflate-on-oom the guest takes
/// back from the balloon what it needs before it runs out, so an inflated balloon never starves it.
pub const BALLOON_DEVICE: &str = "virtio-balloon-pci,id=balloon,free-page-reporting=on,deflate-on-oom=on";

mod memory;
mod validate;

#[cfg(test)]
use memory::kosm_bus_services_with_override;
pub use memory::{
    COMPACT_HOST_RAM_MB, COMPACT_MAX_HOSTMEM_MB, DEFAULT_HOSTMEM_MB, GRAPHICS_FILE, GRAPHICS_KOSM,
    HOST_MEMORY_RESERVE_MB, HOST_SWAP_MB_ENV, HOSTMEM_ENV, INPUT_RING_FILE, INPUT_SOCKET_FILE,
    INPUT_WAKE_FILE, KOSM_BUS_DEFAULT_AUDIO_CHANNELS, KOSM_BUS_DEFAULT_AUDIO_RATE,
    KOSM_BUS_DEFAULT_AUDIO_VOLUME, KOSM_BUS_DEFAULT_NET_MTU, KOSM_BUS_DEFAULT_NET_QUEUES,
    KOSM_BUS_DEFAULT_SERVICES, KOSM_BUS_ENV, KOSM_BUS_GPU_ADDR, KOSM_BUS_HUB_ADDR, KOSM_BUS_SERVICES_ENV,
    KOSM_DYLIB, KOSM_INPUT_ENV, KOSM_ROM_FILE, KosmBusServices, MIN_AUTO_HOSTMEM_MB, MemoryBudget,
    VIRTIO_KEYBOARD, VIRTIO_MOUSE, VIRTIO_TABLET, budget_for_launch_with_override, host_swap_mb_override,
    hostmem_mb_for, kosm_bus_for, kosm_bus_services, kosm_cannot_start, kosm_input_for,
    resolve_memory_budget,
};
pub use validate::socket_problem;

/// QEMU's accelerator, and the same with every processor in the Mac's TSO mode, x86's ordering of
/// loads and stores (qemu/mac/patches/0013-hvf-tso.patch).
pub const ACCEL: &str = "hvf";
pub const ACCEL_TSO: &str = "hvf,tso=on";

/// A machine's second pointer, for games (Linux and Windows both have a stock driver for it): a game that holds the pointer reads how far it
/// moved, which the tablet cannot say. The window sends it motion while it has taken the pointer
/// (`input`), and the tablet has the pointer the rest of the time.
pub const RELATIVE_MOUSE: &str = "usb-mouse";

/// Whether a machine of this `kind` gets the clipboard's port: the guests there is a helper for.
/// A label of the person's own is a machine the app knows nothing of, and gets nothing.
pub fn has_clipboard_port(kind: &str) -> bool {
    kind == LINUX || kind == WINDOWS
}

/// A machine's sound card and what is plugged into it, as the Linux host gives a machine:
/// Intel's HD Audio with a line out and no input, so nothing ever asks for the Mac's microphone.
pub const SOUND_CARD: &str = "ich9-intel-hda";
pub const SOUND_OUTPUT: &str = "hda-output";

/// QEMU's sound through the Mac's own, for a QEMU built with it (`qemu/mac/build.sh`).
pub const SOUND_BACKEND: &str = "coreaudio";

/// The system's serial number in the firmware's tables while a Linux machine has its answers: what
/// cloud-init reads as "the seed is NoCloud's".
pub const NOCLOUD_SMBIOS: &str = "type=1,serial=ds=nocloud";

/// The scales a guest is started with: 2 for Sharp, 1 for Standard.
pub const SCALES: [u32; 2] = [1, 2];

/// The scale when the app says nothing: Sharp, as the app's own default is.
pub const DEFAULT_SCALE: u32 = 2;

/// The longest socket path macOS takes, less its ending nul.
pub const MAX_SOCKET_PATH: usize = 103;

/// An installer started by the firmware from a kernel QEMU hands it (`-kernel`), with the kernel
/// line the installer needs to run on its own. Ubuntu's installer asks before it writes the disk
/// unless its kernel line says `autoinstall`, and its own boot menu does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerBoot {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub command_line: String,
}

/// How a host folder is exposed to the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareWay {
    /// With a capable QEMU and helper, forward every stream to one server in the run folder.
    WebDav { program: PathBuf, key: String, socket: bool, folders: Vec<crate::share::folders::Grant> },
    /// Linux guest: QEMU `virtio-9p-pci` + `-fsdev local`.
    Virtio9p { mount_tag: String },
    /// Linux guest, with a separate file helper next to QEMU.
    VirtioFs { project_files: bool, cache_ms: u32, iothread: bool },
}

/// Shared folder configuration attached to a VM launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFolder {
    pub path: PathBuf,
    pub read_only: bool,
    pub quarantine: bool,
    pub way: ShareWay,
}

/// An extra raw disk image attached to a VM launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraDiskLaunch {
    pub path: PathBuf,
    pub read_only: bool,
    pub controller: DiskController,
}

/// What a guest flush asks of the Mac for each writable disk image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskFlush {
    /// Ask the drive to empty its write cache too (QEMU patch 0022).
    Full,
    /// QEMU's usual host sync. Keep existing machines on the same path.
    #[default]
    Fsync,
    /// Ignore guest flushes. A crash can corrupt the image.
    None,
}

impl DiskFlush {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Fsync => "fsync",
            Self::None => "none",
        }
    }
}

/// Everything the command line is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// `machine.json`'s `kind`: `windows`, `linux`, or a label of the person's own.
    pub kind: String,
    /// The scale a Linux guest draws its desktop at, from the app's Sharp or Standard when it
    /// starts the machine (`SCALES`). Not passed to other guests.
    pub scale: u32,
    /// The Mac's keyboard layout for a Linux guest, as XKB names it (`KEYBOARD_FILE`), when it is
    /// known: set when the machine starts. Not passed to other guests.
    pub keyboard: Option<String>,
    /// Whether the QEMU that runs a machine can play on the Mac (`SOUND_BACKEND`), which
    /// the agent asks it when the machine starts. The guest has its sound card either way; with
    /// a QEMU that cannot play, what it plays goes nowhere.
    pub sound: bool,
    /// The person's switch for the machine's sound (`sound` in `machine.json`, on unless turned
    /// off, as on the Linux host). Off, the card is still there and plays into nothing, as with a
    /// QEMU that cannot play.
    pub sound_on: bool,
    /// Whether a Linux machine's processors run in x86's memory ordering, from `machine.json`'s
    /// `tso`. The guest is told by `TSO_FILE`, so the VMM ends the start if the Mac refuses the mode:
    /// FEX would leave its own ordering out and nothing would take its place. Not passed to other
    /// guests.
    pub tso: bool,
    /// The agent checks that QEMU knows the user network MTU before enabling it.
    pub large_mtu: bool,
    /// Whether a Linux machine gets the balloon (`BALLOON_DEVICE`) that gives the memory its guest
    /// has free back to the Mac, from `machine.json`'s `memory_give_back`. Not passed to other
    /// guests.
    pub memory_give_back: bool,
    /// Paravirtual host-swap size in MiB for a Linux machine (`ram-swap` block device), from
    /// `machine.json`'s `host_swap_mb` or `GUESTHOUSE_HOST_SWAP_MB`. Always `0` for non-Linux.
    pub host_swap_mb: u64,
    /// Whether a Linux machine uses Kosm-Input (`virtio-keyboard-pci`, `virtio-mouse-pci`,
    /// `virtio-tablet-pci`, and `-object guesthouse-input-ring`). Always `false` for non-Linux.
    pub kosm_input: bool,
    /// Whether a Linux machine uses Kosm-Bus Profil B (`00:10.0` `pvg-fwd` multifunction +
    /// `00:10.1` `kosm-bus-pci`, replacing `virtio-input` and `virtio-serial`). Always `false` for non-Linux.
    pub kosm_bus: bool,
    /// Which Kosm-Bus services are active on `kosm-bus-pci` when `kosm_bus` is true.
    pub kosm_bus_services: KosmBusServices,
    /// Optional sibling `guesthouse-fsd` binary path passed as `fs-bin=` when Kosm-Bus FS is active.
    pub kosm_fs_bin: Option<PathBuf>,
    /// Kosmodrom's option ROM (`KOSM_ROM_FILE`), where there is one.
    pub kosm_rom: Option<PathBuf>,
    /// Size in MiB of Kosmodrom's BAR 2 shared hostmem aperture for Linux machines (`0` disables
    /// it; never emitted for Windows).
    pub hostmem_mb: u64,
    pub cores: u32,
    pub memory_mb: u64,
    pub disk: PathBuf,
    pub disk_flush: DiskFlush,
    /// Use `virtio-blk-pci` + dedicated IOThread (`sys-io`) for a Linux machine's main boot disk.
    pub system_disk_virtio: bool,
    pub firmware_code: PathBuf,
    pub firmware_vars: PathBuf,
    pub stick: Option<PathBuf>,
    /// Linux installed from a custom ISO, with an interactive serial console.
    pub manual_linux: bool,
    /// An installer disc to boot from, while a machine is being installed.
    pub installer: Option<PathBuf>,
    /// Boot the disk before the installer's disc: a Linux restarts, which may have been installed.
    pub disk_first: bool,
    /// The user's removable CD. Never a setup disc and never first in the boot order.
    pub disc: Option<PathBuf>,
    /// The answers the installer reads, on a disc of their own.
    pub answer_disc: Option<PathBuf>,
    /// The installer's kernel, when the installer disc is not to be booted by its own menu.
    pub installer_boot: Option<InstallerBoot>,
    pub modes: Vec<String>,
    /// The bootstrap name the device publishes its frames under.
    pub frame_name: String,
    /// The machine's run folder: sockets, the log and the pid file.
    pub run_dir: PathBuf,
    /// The QMP socket the agent controls the machine through.
    pub control_socket: PathBuf,
    /// The QMP socket the app's input goes to.
    pub input_socket: PathBuf,
    /// A QMP socket for the screen sharing process. A QMP socket takes one client at a time, so
    /// it cannot be the app's input socket: viewing from another device would lock the app's
    /// own window out of the keyboard, or the other way round.
    pub remote_socket: PathBuf,
    /// The clipboard's port of a Linux or Windows machine, as a socket the app's window connects to.
    pub clipboard_socket: PathBuf,
    /// The guest agent's virtio-serial port of a Linux or Windows machine (`run_dir/agent.sock`).
    pub guest_agent_socket: PathBuf,
    /// Dedicated, private connection to the interactive Windows session, when enabled.
    pub app_windows_socket: Option<PathBuf>,
    /// Where QEMU's `pvg-fwd` finds the graphics process, and the socket that
    /// process is controlled and asked its `status` through.
    pub host_socket: PathBuf,
    pub host_control: PathBuf,
    /// Shared folder exposed to the guest for this run, if configured.
    pub shared_folder: Option<SharedFolder>,
    /// Extra virtual disks attached after the main system disk.
    pub extra_disks: Vec<ExtraDiskLaunch>,
    /// Networking mode, port forwards, and optional custom MAC.
    pub network: crate::network::NetworkSettings,
    /// Persistent `swtpm` state directory inside the machine folder, when vTPM 2.0 is enabled.
    pub tpm_state: Option<PathBuf>,
    /// Unix socket for QEMU <-> `swtpm`, inside `run_dir`.
    pub tpm_socket: Option<PathBuf>,
    /// Whether to boot using Secure Boot firmware (`edk2-aarch64-secure-code.fd`).
    pub secure_boot: bool,
    /// Preferred VMM backend from `machine.json` (`"auto"`, `"qemu"`, or `"guesthouse-vmm"`).
    pub vmm: crate::vmm::VmmPreference,
}

pub(crate) fn share_env(share: &SharedFolder, key: &str, run_dir: &Path) -> Vec<(&'static str, String)> {
    let access = if share.read_only {
        guesthouse_share_core::Access::ReadOnly
    } else {
        guesthouse_share_core::Access::ReadWrite
    };
    let mut policy = access.word().to_owned();
    if share.quarantine {
        policy.push_str("-quarantine");
    }
    let mut env = crate::environment::share(&share.path, key, &policy);
    env.push((
        "SHARE_DRIVE_STATUS",
        run_dir.join(guesthouse_share_core::drive::STATUS).display().to_string(),
    ));
    env
}

/// Rewrites each `WxH@R` entry in `modes` to advertise `refresh_hz` (clamped to `1..=240`),
/// preserving any string that does not contain `@`.
pub fn modes_at_refresh(modes: &[String], refresh_hz: u16) -> Vec<String> {
    let hz = crate::screen_size::clamp_refresh_hz(u32::from(refresh_hz));
    modes
        .iter()
        .map(|mode| match mode.split_once('@') {
            Some((size, _)) => format!("{size}@{hz}"),
            None => mode.clone(),
        })
        .collect()
}

/// The arguments for `guesthouse-pvg-host`. The picture goes to the app through the frames it
/// publishes under the machine's name.
pub fn host_args(launch: &Launch) -> Vec<String> {
    vec![
        "--socket".into(),
        launch.host_socket.display().to_string(),
        "--control".into(),
        launch.host_control.display().to_string(),
        "--frames".into(),
        launch.frame_name.clone(),
        "--modes".into(),
        launch.modes.join(","),
    ]
}

#[cfg(test)]
#[path = "launch/tests.rs"]
mod tests;
