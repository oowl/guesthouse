// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The Linux guests' own parts of the steps: Ubuntu's installer started by its kernel, Debian's
//! image unpacked into the disk and its answers, the driver from a disk labelled `RUXN`, and the
//! first start, with or without the driver.

use super::{
    DEBIAN_DRIVER_USUAL_MS, DISK_IMAGE_KEY, DRIVER_MAX_MS, FIRST_START_MAX_MS, GUESS_CEILING, POLL_MS,
    POWER_OFF_MAX_MS, RealSteps, UBUNTU_DRIVER_USUAL_MS, UBUNTU_UP_MS, path_key, set_keys,
};
use crate::install::driver::{self, LINUX, LINUX_DEBIAN, LINUX_FEDORA, Package};
use crate::install::plan::Guest;
use crate::install::runner::{Ended, Progress, Report, StepError};
use crate::install::{debian, fedora, ubuntu, ubuntu::marker};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

/// Where the installer's kernel and initrd are put in the machine's folder while it installs.
const BOOT_FOLDER: &str = "installer-boot";

/// The keys of `machine.json` that only the installer's start needs.
const INSTALLER_KEYS: [&str; 5] =
    ["installer", "answer_disc", "installer_kernel", "installer_initrd", "installer_command_line"];

/// A Linux guest's driver package; none for Windows.
pub(super) fn package_of(guest: Guest) -> Option<&'static Package> {
    match guest {
        Guest::Ubuntu => Some(&LINUX),
        Guest::Debian => Some(&LINUX_DEBIAN),
        Guest::Fedora => Some(&LINUX_FEDORA),
        Guest::Windows => None,
    }
}

impl RealSteps<'_> {
    /// The answer disc's files for Ubuntu: the answers, the seed's name, and the driver's service
    /// the answers put into the installed system.
    pub(super) fn ubuntu_answers(
        &mut self,
        answers: &Path,
        account: &str,
        secret: &str,
    ) -> Result<(), StepError> {
        let files = [
            (
                "user-data",
                ubuntu::user_data_with_ssh(
                    account,
                    &self.setup.id,
                    &ubuntu::mac_time_zone(),
                    self.setup.desktop,
                    crate::keyboard_layout::mac_layout(),
                    self.setup.remote_access.ssh,
                ),
            ),
            (ubuntu::ACCOUNT_FILE, ubuntu::account_file(account, secret)),
            ("meta-data", ubuntu::meta_data(&self.setup.id)),
            (ubuntu::DRIVER_SERVICE_FILE, ubuntu::DRIVER_SERVICE.to_string()),
            (ubuntu::DRIVER_RUNNER_FILE, ubuntu::DRIVER_RUNNER.to_string()),
            (ubuntu::SHARE_SERVICE_FILE, ubuntu::SHARE_SERVICE.to_string()),
            (ubuntu::SHARE_RUNNER_FILE, ubuntu::SHARE_RUNNER.to_string()),
            (ubuntu::AGENT_SERVICE_FILE, crate::guest_channel::scripts::LINUX_SERVICE.to_string()),
            (ubuntu::AGENT_RUNNER_FILE, crate::guest_channel::scripts::LINUX_AGENT_SCRIPT.to_string()),
        ];
        for (name, text) in files {
            fs::write(answers.join(name), text).map_err(|e| StepError::new(e.to_string()))?;
        }
        Ok(())
    }

    /// The seed disc's files for a guest set up from a cloud image, Debian or Fedora: cloud-init's
    /// answers, the instance (new at each start of the answers, so a Try Again runs them again),
    /// the setup script and what it puts in the system: the account file and the driver's service.
    pub(super) fn cloud_answers(
        &mut self,
        answers: &Path,
        account: &str,
        secret: &str,
    ) -> Result<(), StepError> {
        let attempt = self.control.now_ms();
        let (user_data, setup): (fn(_, _, _, _, _, _) -> String, String) = match self.setup.guest {
            Guest::Fedora => (fedora::user_data_with_ssh, fedora::setup_script()),
            _ => (debian::user_data_with_ssh, debian::setup_script()),
        };
        let files = [
            (
                "user-data",
                user_data(
                    account,
                    &self.setup.id,
                    &ubuntu::mac_time_zone(),
                    self.setup.desktop,
                    crate::keyboard_layout::mac_layout(),
                    self.setup.remote_access.ssh,
                ),
            ),
            ("meta-data", debian::meta_data(&self.setup.id, attempt)),
            (debian::SETUP_FILE, setup),
            (debian::ACCOUNT_FILE, ubuntu::account_file(account, secret)),
            (ubuntu::DRIVER_SERVICE_FILE, ubuntu::DRIVER_SERVICE.to_string()),
            (ubuntu::DRIVER_RUNNER_FILE, ubuntu::DRIVER_RUNNER.to_string()),
            (ubuntu::SHARE_SERVICE_FILE, ubuntu::SHARE_SERVICE.to_string()),
            (ubuntu::SHARE_RUNNER_FILE, ubuntu::SHARE_RUNNER.to_string()),
            (ubuntu::AGENT_SERVICE_FILE, crate::guest_channel::scripts::LINUX_SERVICE.to_string()),
            (ubuntu::AGENT_RUNNER_FILE, crate::guest_channel::scripts::LINUX_AGENT_SCRIPT.to_string()),
        ];
        for (name, text) in files {
            fs::write(answers.join(name), text).map_err(|e| StepError::new(e.to_string()))?;
        }
        Ok(())
    }

    /// A cloud image's disk: the image the fetch named unpacked into it (Debian's `.tar.xz`) or
    /// copied by QEMU (Fedora's qcow2), under another name until it is whole, then made `size`
    /// bytes long, the rest a hole that cloud-init's first start gives to the root partition. A
    /// disk asked for that is smaller than the image is refused.
    pub(super) fn image_disk(&mut self, folder: &Path, disk: &Path, size: u64) -> Result<(), StepError> {
        let title = self.setup.guest.title();
        let image = path_key(folder, DISK_IMAGE_KEY).ok_or_else(|| {
            StepError::coded("bad_installer", format!("{title}'s image is not known. Download it again."))
        })?;
        let mut part_name = disk.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        part_name.push(".part");
        let part = disk.with_file_name(part_name);
        let _ = fs::remove_file(&part);
        let made = match self.setup.guest {
            Guest::Fedora => self.control.convert_disk(&image, &part),
            _ => self.control.unpack_disk(&image, debian::DISK_IN_IMAGE, &part),
        };
        made.map_err(|m| StepError::coded("bad_installer", m))?;
        let unpacked = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if unpacked > size {
            let _ = fs::remove_file(&part);
            return Err(StepError::new(format!(
                "{title}'s image is {} GB, more than the {} GB disk asked for.",
                unpacked.div_ceil(1 << 30),
                size >> 30
            )));
        }
        OpenOptions::new()
            .write(true)
            .open(&part)
            .and_then(|file| file.set_len(size))
            .and_then(|()| fs::rename(&part, disk))
            .map_err(|e| StepError::new(format!("Cannot make the disk: {e}")))
    }

    /// The installer's kernel and initrd taken off its disc, for the firmware to start with the
    /// kernel line that runs the installer with no questions.
    pub(super) fn ubuntu_installer_boot(&mut self, installer: &Path) -> Result<(), StepError> {
        let folder = self.folder();
        let boot = folder.join(BOOT_FOLDER);
        let _ = fs::remove_dir_all(&boot);
        self.control
            .extract(installer, &[ubuntu::INSTALLER_KERNEL, ubuntu::INSTALLER_INITRD], &boot)
            .map_err(|m| {
                StepError::coded(
                    "installer_boot",
                    format!(
                        "Express Linux Install needs an Ubuntu ARM64 live-server ISO. \
                         For another distribution, choose Custom Linux ISO in New Machine. {m}"
                    ),
                )
            })?;
        let kernel = format!("{BOOT_FOLDER}/{}", ubuntu::INSTALLER_KERNEL);
        let initrd = format!("{BOOT_FOLDER}/{}", ubuntu::INSTALLER_INITRD);
        set_keys(
            &folder,
            &[
                ("installer_kernel", Some(&kernel)),
                ("installer_initrd", Some(&initrd)),
                ("installer_command_line", Some(ubuntu::INSTALLER_COMMAND_LINE)),
            ],
        )
    }

    /// A lab folder is explicitly selected. For releases, verify the signature and the
    /// package contents again, including when a later retry can run from the cache.
    fn linux_files(&mut self, package: &Package) -> Result<Vec<PathBuf>, StepError> {
        if let Some(dir) = self.lab_folder(driver::LINUX_SCRIPT) {
            return driver::package_files_of(package, &dir).map_err(|m| StepError::coded("no_driver", m));
        }
        let keys = self.transport.release_keys();
        if let Some(files) = driver::kept_release_files(package, &self.setup.downloads, &keys) {
            return Ok(files);
        }
        let dir = driver::fetch_package_of(package, self.transport, &self.setup.downloads).map_err(|e| {
            let message = match self.setup.guest {
                Guest::Debian => debian::driver_download_failed(&e.message),
                Guest::Fedora => fedora::driver_download_failed(&e.message),
                _ => ubuntu::driver_download_failed(&e.message),
            };
            StepError::coded(e.code.as_deref().unwrap_or("driver_download"), message)
        })?;
        driver::release_files(package, &dir, &keys).ok_or_else(|| {
            StepError::coded("driver_download", "Could not verify the downloaded Linux driver. Try again.")
        })
    }

    /// The driver on its disk and the machine started from its own disk with it. The service the
    /// answers put in installs it and says how it went; it restarts into the desktop when it
    /// worked and turns the machine off when it did not, so Try Again starts it once more.
    pub(super) fn linux_driver(&mut self, progress: Progress) -> Result<Ended, StepError> {
        let guest = self.setup.guest;
        let package = package_of(guest).unwrap_or(&LINUX);
        let files = self.linux_files(package)?;
        let folder = self.folder();
        self.control
            .make_stick(&folder.join("stick.img"), &files)
            .map_err(|m| StepError::coded("stick", m))?;
        let mut changes: Vec<(&str, Option<&str>)> = INSTALLER_KEYS.iter().map(|key| (*key, None)).collect();
        changes.push(("stick", Some("stick.img")));
        set_keys(&folder, &changes)?;
        let _ = fs::remove_dir_all(folder.join(BOOT_FOLDER));
        let id = self.setup.id.clone();
        // One whose guest restarts just then is on its way back up by itself.
        if matches!(self.control.machine_state(&id).0.as_str(), "off" | "failed") {
            self.control.start(&id).map_err(StepError::new)?;
        }
        let usual = match guest {
            Guest::Debian | Guest::Fedora => DEBIAN_DRIVER_USUAL_MS,
            _ => UBUNTU_DRIVER_USUAL_MS,
        };
        let heard = self.wait_for(DRIVER_MAX_MS, usual, 0, progress, |text| {
            if let Some(line) = text.lines().find(|l| l.contains(marker::DRIVER_FAILED)) {
                let code = line.rsplit(' ').next().unwrap_or("").trim().to_string();
                return Some(Ok(Some(code)));
            }
            text.contains(marker::DRIVER_INSTALLED).then_some(Ok(None))
        })?;
        match heard {
            None => Ok(Ended::Stopped),
            Some(None) => Ok(Ended::Done),
            Some(Some(code)) => {
                // The guest turns itself off after a failure; Try Again is then a start of its own.
                self.wait_stopped(&id);
                Err(StepError {
                    message: format!("{} could not install the driver ({code}).", guest.title()),
                    code: Some(code),
                })
            }
        }
    }

    /// Waits a while for the machine to stop by itself.
    fn wait_stopped(&mut self, id: &str) {
        let began = self.control.now_ms();
        while self.control.machine_state(id).0 == "running"
            && self.control.now_ms() - began < POWER_OFF_MAX_MS
        {
            self.control.sleep_ms(POLL_MS);
        }
    }

    /// With the driver the guest has restarted into its desktop by itself and says so; without
    /// it the machine is started from its own disk and must stay up for half a minute.
    pub(super) fn linux_first_start(
        &mut self,
        with_driver: bool,
        progress: Progress,
    ) -> Result<Ended, StepError> {
        if with_driver {
            // On its way back up from that restart it is starting already.
            if matches!(self.control.machine_state(&self.setup.id).0.as_str(), "off" | "failed") {
                self.control.start(&self.setup.id).map_err(StepError::new)?;
            }
            let heard = self.wait_for(FIRST_START_MAX_MS, FIRST_START_MAX_MS, 0, progress, |text| {
                text.contains(marker::FIRST_START).then(|| Ok(text.to_owned()))
            })?;
            // Its driver's version and its start-time service, as it reported them.
            if let Some(said) = &heard {
                crate::driver_update::note_install(&self.folder(), said);
            }
            return Ok(if heard.is_some() { Ended::Done } else { Ended::Stopped });
        }
        self.control.start(&self.setup.id).map_err(StepError::new)?;
        let began = self.control.now_ms();
        let mut up_since: Option<u64> = None;
        loop {
            let (state, why) = self.control.machine_state(&self.setup.id);
            let now = self.control.now_ms();
            match state.as_str() {
                "running" => {
                    let since = *up_since.get_or_insert(now);
                    if now - since >= UBUNTU_UP_MS {
                        return Ok(Ended::Done);
                    }
                }
                "failed" | "off" if now - began > POLL_MS => {
                    return Err(StepError::new(
                        why.unwrap_or_else(|| "The machine stopped soon after it started.".into()),
                    ));
                }
                _ => up_since = None,
            }
            if now - began >= FIRST_START_MAX_MS {
                return Err(StepError::coded("timeout", "The machine did not come up."));
            }
            if !progress(Report::Fraction(((now - began) as f64 / UBUNTU_UP_MS as f64).min(GUESS_CEILING))) {
                return Ok(Ended::Stopped);
            }
            self.control.sleep_ms(POLL_MS);
        }
    }
}

#[cfg(test)]
mod tests;
