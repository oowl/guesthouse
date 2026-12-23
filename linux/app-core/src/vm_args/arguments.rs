//! QEMU's arguments, in the order the guest has already seen.

use super::disk_node::Cache;
use super::qemu_jail::{GLOBAL_SOCKET, PID_FILE, TPM_SOCKET, VGPU_SOCKET};
use super::{Boot, DISPLAY_SOCKET, Sound, VmPlan};
use crate::firmware::{format_of, settings_format};
use crate::guest_memory::WINDOW_GIB;
use crate::share::Access;
use crate::text::qemu_value;
use guesthouse_daemon::handover::Part;
use std::path::{Path, PathBuf};

const HYPERV_FEATURES: &str = "hv-relaxed,hv-vapic,hv-spinlocks=0x1fff,hv-vpindex,hv-runtime,hv-time,hv-synic,\
                               hv-stimer,hv-stimer-direct,hv-frequencies,hv-reset,hv-ipi,hv-tlbflush";
/// With Secure Boot and a TPM Windows would turn on memory integrity if it could, and that puts its
/// own hypervisor under the guest, between GPU-PV and QEMU. It needs these CPU features. A Windows that
/// starts this PC too often has it on already.
const NO_NESTED_VIRTUALIZATION: &str = ",-svm,-vmx";
/// The instance our virtual GPU has on the bus.
const VGPU_INSTANCE: &str = "7a1e2f30-4c55-4d6e-9f10-0123456789ab";
/// The guest's graphics kernel looks for this fixed instance on the global channel.
const GLOBAL_INSTANCE: &str = "711dad3a-73ce-468b-90a9-ede6906841b2";
const VMBUS_WINDOW_BASE: &str = "0x10000000000";
const VMBUS_WINDOW_SIZE: &str = "0x1000000000";
/// Bit 0 makes the guest list the pages the GPU maps instead of using a GPADL.
const HOST_CAPABILITIES: u32 = 1;
/// The interface version the render device tells the guest, which is the newest whose questions
/// the daemon answers. From 43 Windows asks the host which of its graphics kernel's features are
/// on, and Task Manager lists a card only with one of them. The device's own default is 40.
const INTERFACE_VERSION: u32 = 43;
const MIB: u64 = 1 << 20;
const BYTES_PER_PIXEL: u64 = 4;
/// The relative mouse beside the tablet, which capturing the mouse moves.
pub(super) const RELATIVE_MOUSE: &str = "usb-mouse,bus=xhci.0";
/// xHCI controller with 7 USB2 and 7 USB3 root ports so high-speed passthrough devices
/// attach directly without overflowing onto a full-speed hub.
pub(super) const XHCI: &str = "qemu-xhci,id=xhci,p2=7,p3=7";
/// The `p2` and `p3` in `XHCI` and in macos.rs, which a test holds equal. The USB stream relay is told it.
pub const XHCI_PORTS: u8 = 7;
pub(super) const MONITOR_SOCKETS: [&str; 4] = ["qmp.sock", "watch.sock", "input.sock", DISPLAY_SOCKET];
/// The machine's disk where it was before NVMe, the first port of the SATA controller, which still has the CDs.
const SATA_DISK: &str = "ide-hd,bus=ahci.0,drive=hd0,bootindex=1";
/// QEMU's NVMe controller needs a serial number. Each machine has its own controller, so one for all
/// is enough, and it never changes under a guest.
const NVME_DISK: &str = "nvme,serial=guesthouse,drive=hd0,bootindex=1";
/// The disk on virtio, once Windows has the driver.
const VIRTIO_DISK: &str = "virtio-blk-pci,drive=hd0,bootindex=1";
/// The scratch disk Windows puts that driver on, read only and empty.
const SCRATCH_NODE: &str = "scratch";

impl VmPlan {
    /// The firmware only offers modes that fit the VGA memory, and with Windows' highestmode boot
    /// option the largest one wins, so this memory size picks the mode.
    pub(super) fn vga_memory_mib(&self) -> u64 {
        let (width, height) = self.screen_size();
        (width * height * BYTES_PER_PIXEL).div_ceil(MIB).next_power_of_two().max(1)
    }

    /// Where QEMU opens a part of the guest's memory: its own descriptor, or the file named for it.
    fn memory_path(&self, part: Part) -> PathBuf {
        match (&self.memory_by_path, part) {
            (None, _) => part.path_for_qemu(),
            (Some(files), Part::Window) => files.window.clone(),
            (Some(files), Part::Ram) => files.ram.clone(),
        }
    }

    pub(super) fn sound_backend(&self) -> (String, &'static str) {
        match &self.sound {
            None => ("none,id=silent".to_owned(), "silent"),
            Some(Sound { sink: None }) => ("pipewire,id=sound".to_owned(), "sound"),
            Some(Sound { sink: Some(sink) }) => (format!("pipewire,out.name={sink},id=sound"), "sound"),
        }
    }

    fn firmware_drives(&self) -> Vec<String> {
        let code = if self.tpm.is_some() { &self.firmware.code_secure } else { &self.firmware.code };
        let format = format_of(code);
        let vars_format = settings_format(code, Path::new(&self.vars));
        words(&[
            "-global",
            "driver=cfi.pflash01,property=secure,value=on",
            "-drive",
            &format!("if=pflash,format={format},unit=0,readonly=on,file={}", code.display()),
            "-drive",
            &format!("if=pflash,format={vars_format},unit=1,file={}", qemu_value(&self.vars)),
        ])
    }

    /// The guest's CPUs: each a core of its own, or two threads to a core where its vCPUs are
    /// pinned to both threads of the host's cores.
    pub(super) fn smp(&self) -> String {
        if self.thread_pairs && self.cores.is_multiple_of(2) {
            format!("{},sockets=1,cores={},threads=2", self.cores, self.cores / 2)
        } else {
            format!("{0},sockets=1,cores={0}", self.cores)
        }
    }

    /// An AMD CPU's guest learns of threads only with this, and QEMU leaves it out unless asked.
    pub(super) fn topoext_word(&self) -> &'static str {
        if self.thread_pairs && self.topoext { ",topoext=on" } else { "" }
    }

    fn common_arguments(&self) -> Vec<String> {
        let mut hyperv = HYPERV_FEATURES.replace(' ', "");
        if self.tpm.is_some() || self.system_drive.is_some() {
            hyperv += NO_NESTED_VIRTUALIZATION;
        }
        let (width, height) = self.screen_size();
        let (sound, sound_id) = self.sound_backend();
        let audio_device = if self.microphone && self.sound.is_some() {
            format!("hda-duplex,audiodev={sound_id}")
        } else {
            format!("hda-output,audiodev={sound_id}")
        };
        let mut arguments = words(&[
            "-name",
            "gpupv",
            "-machine",
            "q35,accel=kvm,smm=on",
            "-cpu",
            &format!("host,{hyperv}{}", self.topoext_word()),
            "-smp",
            &self.smp(),
            "-m",
            &self.ram,
        ]);
        arguments.extend(self.firmware_drives());
        arguments.extend(self.no_sleep_arguments());
        arguments.extend(words(&[
            "-rtc",
            "base=utc,driftfix=slew",
            "-global",
            "kvm-pit.lost_tick_policy=discard",
            "-device",
            "ahci,id=ahci",
            "-nic",
            &self.first_nic(),
            "-device",
            XHCI,
            "-device",
            "usb-tablet",
            "-audiodev",
            &sound,
            "-device",
            "ich9-intel-hda",
            "-device",
            &audio_device,
        ]));
        arguments.extend(self.screen_arguments(width, height));
        arguments.extend(self.monitor_arguments());
        if self.passes_unix_sockets() {
            // No monitor's path names the run folder then, and the app finds QEMU by this.
            arguments.extend(words(&["-pidfile", &self.in_run_folder(PID_FILE)]));
        }
        arguments.extend(self.serial_arguments("serial.log"));
        arguments.extend(words(&["-D", &self.in_run_folder("qemu.log")]));
        // Each of the devices below names its drive hd0.
        arguments.extend(self.system_node("hd0"));
        let controller = if self.virtio_disk {
            VIRTIO_DISK
        } else if self.nvme {
            NVME_DISK
        } else {
            SATA_DISK
        };
        arguments.extend(words(&["-device", &(controller.to_owned() + &self.disk_sectors)]));
        if let Some(scratch) = &self.scratch_disk {
            let node = format!(
                "driver=raw,node-name={SCRATCH_NODE},read-only=on,file.driver=file,file.filename={}",
                qemu_value(scratch)
            );
            arguments.extend(words(&[
                "-blockdev",
                &node,
                "-device",
                &format!("virtio-blk-pci,drive={SCRATCH_NODE}"),
            ]));
        }
        arguments
    }

    /// How QEMU caches the disk. `writeback` passes the guest's flushes on to the host's disk, so
    /// what Windows was told is written survives a power cut or a panic of the host. `unsafe` drops
    /// them, which only suits a disk nothing is kept from: Windows setup, which flushes a lot and is
    /// started over on a new disk if it is cut short, and a throwaway run's overlay, which goes when
    /// the run ends.
    pub(super) fn disk_cache(&self) -> Cache {
        if matches!(self.boot, Boot::Install { .. }) || self.throwaway.is_some() {
            Cache::Unsafe
        } else {
            Cache::Writeback
        }
    }

    /// The plain screen, or for a Linux on an AMD card, the GL screen in its place.
    fn screen_arguments(&self, width: u64, height: u64) -> Vec<String> {
        if let Some(amd) = self.amd_boot() {
            return Self::amd_screen_arguments(amd, Some((width, height)));
        }
        words(&[
            "-vga",
            "std",
            "-global",
            &format!("VGA.xres={width}"),
            "-global",
            &format!("VGA.yres={height}"),
            "-global",
            &format!("VGA.vgamem_mb={}", self.vga_memory_mib()),
            "-display",
            "dbus,p2p=yes",
        ])
    }

    /// A disc is raw: QEMU is told so, rather than guessing from its first bytes. An empty tray has no
    /// format to name.
    fn cdrom(id: &str, file: &str) -> String {
        match file {
            "" => format!("if=none,id={id},media=cdrom,readonly=on"),
            _ => format!("if=none,id={id},format=raw,media=cdrom,readonly=on,file={}", qemu_value(file)),
        }
    }

    fn gpu_arguments(&self) -> Vec<String> {
        let disc = self.driver_disc.as_ref().or(self.tools_disc.as_ref());
        let tools = disc.map_or_else(String::new, |path| path.display().to_string());
        let mut arguments = Vec::new();
        if let Some(iso) = &self.mounted_iso {
            arguments.extend(words(&[
                "-drive",
                &Self::cdrom("cd0", iso),
                "-device",
                "ide-cd,bus=ahci.1,drive=cd0",
            ]));
        }
        arguments.extend(words(&[
            "-drive",
            &Self::cdrom("cd1", &tools),
            "-device",
            "ide-cd,bus=ahci.2,drive=cd1",
            "-device",
            &format!("vmbus-bridge,mmio-base={VMBUS_WINDOW_BASE},mmio-size={VMBUS_WINDOW_SIZE}"),
            // Windows keeps its clock on the host's through this. OpenGL needs the two close.
            "-device",
            "hv-timesync",
            "-chardev",
            &self.client_socket("gpg", GLOBAL_SOCKET),
            // The app's memfds, which the daemon has too: see `guesthouse_daemon::handover`.
            "-object",
            &format!(
                "memory-backend-file,id=gpio,size={WINDOW_GIB}G,mem-path={},share=on",
                self.memory_path(Part::Window).display()
            ),
            "-device",
            &format!(
                "gpupv-global,chardev=gpg,instanceid={GLOBAL_INSTANCE},iomem=gpio,iomem-base={VMBUS_WINDOW_BASE}"
            ),
            "-chardev",
            &self.client_socket("gpv", VGPU_SOCKET),
            "-device",
            &format!("gpupv-vgpu,chardev=gpv,instanceid={VGPU_INSTANCE}"),
            // Shared, because the GPU maps some of the guest's own pages. Mapped on a 2 MiB
            // boundary, so that where the host gives the file huge pages (shmem_enabled set to
            // within_size or always) KVM maps the guest's RAM with them too.
            "-object",
            &format!(
                "memory-backend-file,id=ram0,size={},mem-path={},share=on,align=2M",
                self.ram,
                self.memory_path(Part::Ram).display()
            ),
            "-machine",
            "memory-backend=ram0",
            "-device",
            &format!(
                "gpupv-render,channel={VGPU_INSTANCE},hostcaps={HOST_CAPABILITIES},version={INTERFACE_VERSION}{}",
                self.render_identity.qemu_properties()
            ),
        ]));
        arguments
    }

    fn boot_arguments(&self) -> Vec<String> {
        match &self.boot {
            Boot::Plain { iso } | Boot::OwnLinux { iso, .. } => words(&[
                "-drive",
                &Self::cdrom("cd0", iso),
                "-device",
                "ide-cd,bus=ahci.1,drive=cd0,bootindex=0",
            ]),
            Boot::Install { iso, answer } => words(&[
                "-drive",
                &Self::cdrom("cd0", iso),
                "-device",
                "ide-cd,bus=ahci.1,drive=cd0,bootindex=0",
                "-drive",
                &Self::cdrom("cd1", &answer.to_string_lossy()),
                "-device",
                "ide-cd,bus=ahci.2,drive=cd1",
            ]),
            Boot::Gpu => self.gpu_arguments(),
            Boot::UbuntuInstall(_) | Boot::Ubuntu(_) | Boot::Macos(_) | Boot::Android(_) => Vec::new(),
        }
    }

    /// The program's arguments.
    pub(super) fn qemu_files_arguments(&self) -> Vec<String> {
        self.qemu_files.iter().flat_map(|folder| words(&["-L", &folder.to_string_lossy()])).collect()
    }

    pub fn qemu_arguments(&self) -> Vec<String> {
        let mut arguments = self.line_arguments();
        arguments.extend(self.throwaway_arguments());
        arguments
    }

    /// The arguments of this kind of machine's own line.
    fn line_arguments(&self) -> Vec<String> {
        if let Some(arguments) = self.ubuntu_arguments() {
            return arguments;
        }
        if let Some(arguments) = self.macos_arguments() {
            return arguments;
        }
        if let Some(arguments) = self.android_arguments() {
            return arguments;
        }
        let mut arguments = self.qemu_files_arguments();
        arguments.extend(self.common_arguments());
        arguments.extend(self.boot_arguments());
        // The balloon extends -m from the common arguments and shares the GPU boot's RAM file.
        #[cfg(feature = "live-ram-preview")]
        if matches!(self.boot, Boot::Gpu)
            && let Some(layout) = self.live_ram
        {
            layout.add_device(&mut arguments, &self.memory_path(Part::Ram));
        }
        if self.mouse {
            arguments.extend(words(&["-device", RELATIVE_MOUSE]));
        }
        if self.tpm.is_some() {
            arguments.extend(words(&[
                "-chardev",
                &self.client_socket("tpm", TPM_SOCKET),
                "-tpmdev",
                "emulator,id=tpm0,chardev=tpm",
                "-device",
                "tpm-crb,tpmdev=tpm0",
            ]));
        }
        arguments.extend(self.agent_controller_arguments());
        arguments.extend(self.clipboard_port_arguments());
        arguments.extend(self.second_nic());
        arguments.extend(self.qemu_sandbox_arguments());
        // Last, so the devices the guest was installed with keep their places.
        arguments.extend(self.own_linux_arguments());
        arguments.extend(self.drive_arguments());
        arguments.extend(self.plugin_serial_arguments());
        arguments
    }

    /// The words to run, with `taskset` first if the VM is pinned.
    pub fn qemu_command(&self) -> Vec<String> {
        let qemu = self.qemu.to_string_lossy().into_owned();
        let mut command = self.jail_words(&self.address_layout());
        if let Some(cpus) = &self.pin {
            command.extend(words(&["taskset", "-c", cpus]));
        }
        command.push(qemu);
        command.extend(self.qemu_arguments());
        command
    }

    /// What QEMU needs in its environment: the share's program finds its folder, key and access there,
    /// out of QEMU's command line, which other users of the PC can read. A jailed QEMU
    /// gets this and no more, and the rest of the app's is cleared: see [`Self::clears_environment`].
    pub fn qemu_environment(&self) -> Vec<(String, String)> {
        let mut environment =
            self.jail.as_ref().map(|jail| self.jailed_environment(jail)).unwrap_or_default();
        if let Some(folder) = &self.share {
            let access = if self.share_read_only { Access::ReadOnly } else { Access::ReadWrite };
            environment.extend([
                ("SHARE".to_owned(), folder.clone()),
                ("SHARE_KEY".to_owned(), self.share_key.clone()),
                ("SHARE_ACCESS".to_owned(), access.word().to_owned()),
            ]);
        }
        environment.extend(self.amd_environment());
        environment.extend(self.macos_environment());
        environment.extend(self.android_environment());
        environment
    }

    pub fn clears_environment(&self) -> bool {
        self.jail.is_some()
    }

    /// The virtual TPM's process. It ends when QEMU lets go of it, so nothing has to stop it.
    pub fn swtpm_arguments(&self) -> Option<Vec<String>> {
        let state = self.tpm.as_ref()?;
        Some(words(&[
            "socket",
            "--tpm2",
            "--tpmstate",
            &format!("dir={}", state.display()),
            "--ctrl",
            &format!("type=unixio,path={}", self.in_run_folder("tpm.sock")),
            "--terminate",
            "--daemon",
            "--log",
            &format!("file={}", self.in_run_folder("swtpm.log")),
        ]))
    }
}

pub(super) fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|word| (*word).to_owned()).collect()
}
