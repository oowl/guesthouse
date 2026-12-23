// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a machine may be made of.

use super::*;

impl MachineConfig {
    /// Validate a guest-facing `opt/...` `fw_cfg` filename for `--fw-cfg-file` / `--fw-cfg-string`.
    pub(crate) fn validate_fw_cfg_opt_name(flag: &str, name: &str) -> Result<(), String> {
        if !name.starts_with("opt/") || name.len() <= 4 {
            return Err(format!("{flag} name '{name}' must start with 'opt/' and be non-empty"));
        }
        if name.bytes().any(|b| b == 0) {
            return Err(format!("{flag} name '{name}' must not contain NUL bytes"));
        }
        if name.len() > MAX_FW_CFG_OPT_NAME_LEN {
            return Err(format!(
                "{flag} name '{name}' exceeds maximum fw_cfg path length ({MAX_FW_CFG_OPT_NAME_LEN} bytes)"
            ));
        }
        Ok(())
    }

    /// Validate required fields and numeric ranges before creating a VM.
    pub fn validate(&self) -> Result<(), String> {
        if self.cpus == 0 || self.cpus > 64 {
            return Err(format!("--cpus {} must be in 1..=64", self.cpus));
        }
        if self.memory_mb < 64 {
            return Err(format!("--memory-mb {} must be at least 64 MiB", self.memory_mb));
        }
        let ram_bytes =
            self.memory_mb.checked_mul(1024 * 1024).ok_or_else(|| "--memory-mb overflow".to_string())?;
        if let Some(bits) = self.ipa_bits
            && !matches!(bits, 36 | 40)
        {
            return Err(format!("--ipa-bits {bits} must be 36 or 40"));
        }
        let max_ram_size = match self.ipa_bits {
            Some(bits) => crate::layout::IpaLayout::for_max_ipa_bits(bits)?.max_ram_size,
            None => crate::layout::MAX_RAM_SIZE,
        };
        if ram_bytes > max_ram_size {
            let label = self.ipa_bits.unwrap_or(crate::layout::IPA_BITS);
            return Err(format!("--memory-mb {} exceeds {label}-bit IPA RAM ceiling", self.memory_mb));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            if self.kernel.is_none() && self.code_path.as_os_str().is_empty() {
                return Err("either --kernel <bzImage> or --code <OVMF_CODE.fd> is required".to_string());
            }
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            let has_code = !self.code_path.as_os_str().is_empty();
            let has_vars = !self.vars_path.as_os_str().is_empty();
            if has_code != has_vars {
                return Err("ARM64 UEFI requires --code and --vars together".to_string());
            }
            if !has_code && self.kernel.is_none() {
                return Err(
                    "either --kernel <Image> or --code <edk2-aarch64-code.fd> + --vars <vars.fd> is required"
                        .to_string(),
                );
            }
        }
        #[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
        {
            if self.code_path.as_os_str().is_empty() {
                return Err("--code <edk2-aarch64-code.fd> is required".to_string());
            }
            if self.vars_path.as_os_str().is_empty() {
                return Err("--vars <vars.fd> is required".to_string());
            }
        }
        if let Some(ref spec) = self.cpu_pin
            && spec.trim().is_empty()
        {
            return Err("--cpu-pin specification must not be empty".to_string());
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(ref spec) = self.cpu_pin {
            crate::hypervisor::kvm::CpuAffinity::parse(spec)
                .map_err(|e| format!("invalid --cpu-pin '{spec}': {e}"))?;
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        if let Some(ref spec) = self.cpu_pin {
            crate::hypervisor::kvm::aarch64::arm64_cpu_affinity(spec)
                .map_err(|e| format!("invalid --cpu-pin '{spec}': {e}"))?;
        }
        let mut inherited_fds = vec![
            ("--kvm-fd", self.kvm_fd),
            ("--ram-fd", self.ram_fd),
            ("--gpupv-iomem-fd", self.gpupv_iomem_fd),
        ];
        let handed_drives = self.disks.iter().filter_map(|disk| disk.handed);
        inherited_fds.extend(handed_drives.map(|drive| ("--disk-spec fd", Some(drive.fd))));
        let scratch_files = self.disks.iter().filter_map(|disk| disk.scratch_fd);
        inherited_fds.extend(scratch_files.map(|fd| ("--disk-spec scratch_fd", Some(fd))));
        for &(flag, fd_opt) in &inherited_fds {
            if let Some(fd) = fd_opt
                && fd < 3
            {
                return Err(format!("{flag} {fd} must be >= 3"));
            }
        }
        for i in 0..inherited_fds.len() {
            let (flag_a, Some(fd_a)) = inherited_fds[i] else {
                continue;
            };
            for &(flag_b, fd_b_opt) in &inherited_fds[i + 1..] {
                if fd_b_opt == Some(fd_a) {
                    return Err(format!(
                        "{flag_a} and {flag_b} must not refer to the same file descriptor ({fd_a})"
                    ));
                }
            }
        }
        if let Some(ref p) = self.gpupv_global_sock
            && p.as_os_str().is_empty()
        {
            return Err("--gpupv-global-sock path must not be empty".to_string());
        }
        if let Some(ref p) = self.gpupv_vgpu_sock
            && p.as_os_str().is_empty()
        {
            return Err("--gpupv-vgpu-sock path must not be empty".to_string());
        }
        if let Some(ref p) = self.nvfwd_sock
            && p.as_os_str().is_empty()
        {
            return Err("--nvfwd-sock path must not be empty".to_string());
        }
        if let Some(ref p) = self.virgl_sock
            && p.as_os_str().is_empty()
        {
            return Err("--virgl-sock path must not be empty".to_string());
        }
        if self.nvfwd_sock.is_some() && self.virgl_sock.is_some() {
            return Err("--nvfwd-sock and --virgl-sock cannot be enabled simultaneously".to_string());
        }
        if (self.nvfwd_sock.is_some() || self.virgl_sock.is_some()) && self.has_any_gpupv_option() {
            return Err(
                "--nvfwd-sock/--virgl-sock cannot be combined with Windows GPU-PV (--gpupv-*) options"
                    .to_string(),
            );
        }
        if self.smm == SmmMode::On && (self.nvfwd_sock.is_some() || self.virgl_sock.is_some()) {
            return Err(
                "--smm on cannot be combined with out-of-process GPU workers (--nvfwd-sock / --virgl-sock) because they map the shared guest RAM memfd directly without dynamic SMRAM revocation"
                    .to_string(),
            );
        }
        if !self.nvfwd_win_gb.is_power_of_two()
            || !(MIN_NVFWD_WIN_GB..=MAX_NVFWD_WIN_GB).contains(&self.nvfwd_win_gb)
        {
            return Err(format!(
                "--nvfwd-win-gb {} must be a power of 2 in {MIN_NVFWD_WIN_GB}..={MAX_NVFWD_WIN_GB}",
                self.nvfwd_win_gb
            ));
        }
        if !self.virgl_hostmem_mb.is_power_of_two()
            || !(MIN_VIRGL_HOSTMEM_MB..=MAX_VIRGL_HOSTMEM_MB).contains(&self.virgl_hostmem_mb)
        {
            return Err(format!(
                "--virgl-hostmem-mb {} must be a power of 2 in {MIN_VIRGL_HOSTMEM_MB}..={MAX_VIRGL_HOSTMEM_MB}",
                self.virgl_hostmem_mb
            ));
        }
        if !(MIN_VIRGL_DIM..=MAX_VIRGL_DIM).contains(&self.virgl_width) {
            return Err(format!(
                "--virgl-width {} must be in {MIN_VIRGL_DIM}..={MAX_VIRGL_DIM}",
                self.virgl_width
            ));
        }
        if !(MIN_VIRGL_DIM..=MAX_VIRGL_DIM).contains(&self.virgl_height) {
            return Err(format!(
                "--virgl-height {} must be in {MIN_VIRGL_DIM}..={MAX_VIRGL_DIM}",
                self.virgl_height
            ));
        }
        for (name, path) in &self.fw_cfg_files {
            Self::validate_fw_cfg_opt_name("--fw-cfg-file", name)?;
            if path.as_os_str().is_empty() {
                return Err(format!("--fw-cfg-file '{name}' path must not be empty"));
            }
        }
        for (name, _) in &self.fw_cfg_strings {
            Self::validate_fw_cfg_opt_name("--fw-cfg-string", name)?;
        }
        if self.gpupv_global_sock.is_some() != self.gpupv_vgpu_sock.is_some() {
            return Err(
                "--gpupv-global-sock and --gpupv-vgpu-sock must both be specified when enabling GPU-PV"
                    .to_string(),
            );
        }
        if self.has_any_gpupv_option() && self.hyperv == HypervMode::Off {
            return Err("GPU-PV options require Hyper-V (cannot be combined with --hyperv off)".to_string());
        }
        if let Some(vendor) = self.gpupv_render_vendor
            && (vendor == 0x0000 || vendor == 0xFFFF)
        {
            return Err(format!("--gpupv-render-vendor 0x{vendor:04x} is not a valid PCI vendor ID"));
        }
        if let Some(ref guid) = self.gpupv_vgpu_guid {
            VmbusGuid::parse(guid).map_err(|e| format!("invalid --gpupv-vgpu-guid '{guid}': {e}"))?;
        }
        let page = (host_page_size() as u64).max(4096);
        if self.vmbus_mmio_base == 0 || !self.vmbus_mmio_base.is_multiple_of(page) {
            return Err(format!(
                "--vmbus-mmio-base 0x{:x} must be non-zero and {page}-byte aligned",
                self.vmbus_mmio_base
            ));
        }
        if self.vmbus_mmio_size == 0 || !self.vmbus_mmio_size.is_multiple_of(page) {
            return Err(format!(
                "--vmbus-mmio-size 0x{:x} must be non-zero and {page}-byte aligned",
                self.vmbus_mmio_size
            ));
        }
        if self.vmbus_mmio_base.checked_add(self.vmbus_mmio_size).is_none() {
            return Err(format!(
                "--vmbus-mmio-base 0x{:x} + --vmbus-mmio-size 0x{:x} overflows u64",
                self.vmbus_mmio_base, self.vmbus_mmio_size
            ));
        }
        if usize::try_from(self.vmbus_mmio_size).is_err() {
            return Err(format!("--vmbus-mmio-size 0x{:x} overflows usize", self.vmbus_mmio_size));
        }
        if let Some(ref p) = self.frame_sock
            && p.as_os_str().is_empty()
        {
            return Err("--frame-sock path must not be empty".to_string());
        }
        if let Some(ref p) = self.input_sock {
            if p.as_os_str().is_empty() {
                return Err("--input-sock path must not be empty".to_string());
            }
            if !cfg!(target_os = "linux") {
                return Err("--input-sock is only served on Linux".to_string());
            }
        }
        if !(1..=31).contains(&self.pvg_slot) {
            return Err(format!("--pvg-slot {} (0x{:02x}) must be in 1..=31", self.pvg_slot, self.pvg_slot));
        }
        if let Some(ref sock) = self.tpm_socket
            && sock.as_os_str().is_empty()
        {
            return Err("--tpm-socket path must not be empty".to_string());
        }
        if self.tpm_socket.is_some() && self.tpm_builtin {
            return Err("--tpm-socket and --tpm-builtin 1 are mutually exclusive".to_string());
        }
        if self.no_net && self.kosm_net_active() {
            return Err("--no-net 1 conflicts with --kosm-bus containing 'net'".to_string());
        }
        for (idx, disk) in self.disks.iter().enumerate() {
            if disk.handed.is_some() {
                if !cfg!(target_os = "linux") {
                    return Err(format!("disk[{idx}] fd is only taken on Linux"));
                }
                if !disk.path.as_os_str().is_empty() {
                    return Err(format!("disk[{idx}] has both a path and an fd"));
                }
                if disk.read_only {
                    return Err(format!("disk[{idx}] is a handed drive, which is never read-only"));
                }
                // Two drives with a serial made up from their place would swap identities in the guest
                // when one before them is taken out.
                if disk.serial.is_none() {
                    return Err(format!("disk[{idx}] is a handed drive and needs a serial"));
                }
            } else if disk.path.as_os_str().is_empty() {
                return Err(format!("disk[{idx}] path must not be empty"));
            }
            if let Some(ref serial) = disk.serial
                && serial.trim().is_empty()
            {
                return Err(format!("disk[{idx}] serial must not be empty"));
            }
        }
        if let Some(ref p) = self.cdrom
            && p.as_os_str().is_empty()
        {
            return Err("--cdrom path must not be empty".to_string());
        }
        if let Some(ref p) = self.answer_disc
            && p.as_os_str().is_empty()
        {
            return Err("--answer-disc path must not be empty".to_string());
        }
        if let Some(ref p) = self.usb_stick {
            if p.as_os_str().is_empty() {
                return Err("--usb-stick path must not be empty".to_string());
            }
            if self.xhci == Some(false) {
                return Err("--usb-stick requires xHCI (incompatible with --xhci 0)".to_string());
            }
        }
        if let Some(ref p) = self.kernel
            && p.as_os_str().is_empty()
        {
            return Err("--kernel path must not be empty".to_string());
        }
        if let Some(ref p) = self.initrd {
            if p.as_os_str().is_empty() {
                return Err("--initrd path must not be empty".to_string());
            }
            if self.kernel.is_none() {
                return Err("--initrd requires --kernel <path>".to_string());
            }
        }
        if self.append.is_some() && self.kernel.is_none() {
            return Err("--append requires --kernel <path>".to_string());
        }
        for (flag, path) in [
            ("--serial-sock", &self.serial_sock),
            ("--fs-supervisor-sock", &self.fs_supervisor_sock),
            ("--audio-helper-sock", &self.audio_helper_sock),
            ("--sound-sock", &self.sound_sock),
            ("--net-helper-sock", &self.net_helper_sock),
            ("--camera-sock", &self.camera_sock),
        ] {
            if path.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
                return Err(format!("{flag} path must not be empty"));
            }
        }
        if self.sound_microphone && self.sound_sock.is_none() {
            return Err("--sound-microphone 1 requires --sound-sock <path>".to_string());
        }
        if self.sound_sock.is_some() && !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err("--sound-sock is for x86_64 Linux hosts only".to_string());
        }
        self.virtio_serial.validate()?;
        match (&self.link_net_helper_sock, self.link_net_mac) {
            (None, None) => {}
            (Some(_), _) if !cfg!(target_os = "linux") => {
                return Err("--link-net-helper-sock is only supported on Linux".to_string());
            }
            (Some(p), Some(mac)) => {
                if p.as_os_str().is_empty() {
                    return Err("--link-net-helper-sock path must not be empty".to_string());
                }
                if self.run_dir.as_os_str().is_empty() {
                    return Err("--link-net-helper-sock requires --run-dir <path>".to_string());
                }
                if self.net_helper_sock.as_ref() == Some(p) {
                    return Err("--link-net-helper-sock and --net-helper-sock must differ".to_string());
                }
                if mac == self.mac {
                    return Err("--link-net-mac must differ from --mac".to_string());
                }
            }
            _ => return Err("--link-net-helper-sock and --link-net-mac go together".to_string()),
        }
        if let Some(ref p) = self.usb_helper_sock {
            if p.as_os_str().is_empty() {
                return Err("--usb-helper-sock path must not be empty".to_string());
            }
            if !self.xhci_active() {
                return Err("--usb-helper-sock requires xHCI (cannot be combined with --xhci 0)".to_string());
            }
        }
        let _ = PciSlotPlan::from_config(self)?;
        if self.disk_queues == 0 || self.disk_queues > 8 {
            return Err(format!("--disk-queues {} must be in 1..=8", self.disk_queues));
        }
        if self.mtu < 576 {
            return Err(format!("--mtu {} must be at least 576", self.mtu));
        }
        if self.pvg_hostmem_mb != 0 {
            if !self.pvg_hostmem_mb.is_power_of_two()
                || !(MIN_PVG_HOSTMEM_MB..=MAX_PVG_HOSTMEM_MB).contains(&self.pvg_hostmem_mb)
            {
                return Err(format!(
                    "--pvg-hostmem-mb {} must be 0 or a power of 2 in {MIN_PVG_HOSTMEM_MB}..={MAX_PVG_HOSTMEM_MB}",
                    self.pvg_hostmem_mb
                ));
            }
            if self.pvg_socket.is_some() && !self.pvg_kosm_only {
                return Err("--pvg-hostmem-mb requires --pvg-kosm-only 1".to_string());
            }
        }
        if let Some(ref spec) = self.kosm_bus {
            if self.run_dir.as_os_str().is_empty() {
                return Err("--kosm-bus requires --run-dir <path>".to_string());
            }
            let mask = crate::pci::parse_kosm_bus_services(spec)?;
            if (mask & KOSM_BUS_HOST_SVC_FS) != 0
                && self.fs_path.is_none()
                && self.fs_supervisor_sock.is_none()
            {
                return Err(
                    "--kosm-bus includes 'fs' which requires --fs-path <path> or --fs-supervisor-sock <path>"
                        .to_string(),
                );
            }
        }
        if self.net_queues == 0 || self.net_queues > 4 {
            return Err(format!("--net-queues {} must be in 1..=4", self.net_queues));
        }
        if self.audio_rate == 0 {
            return Err("--audio-rate must be greater than 0".to_string());
        }
        if self.audio_channels == 0 || self.audio_channels > 2 {
            return Err(format!("--audio-channels {} must be 1 or 2", self.audio_channels));
        }
        Ok(())
    }
}
