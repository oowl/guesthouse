// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Windows Express can stop at an interactive Windows page for a long time. Resume the
//! existing machine and require evidence from the running system before discarding its stick.

use super::{Ended, InstallInfo, POLL_MS, RealSteps, driver, driver_update, set_keys, setting};
use crate::guest_channel;
use crate::install::runner::{Progress, Report, StepError};
use crate::install::{plan::Step, state};
use driver_update::clipboard_parts::Said;
use guesthouse_update_check::{is_version, newer};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A repair reuses the stick. Do not mix a previous success with a later, incomplete attempt.
pub(super) fn latest_logon(text: &str) -> &str {
    text.rsplit_once(super::windows::marker::SYSTEM_INSTALLED).map_or(text, |(_, tail)| tail)
}

/// On a restart, only the installer owns this stick while its selected package
/// is still recorded. A later update can attach a different stick of the same name.
pub(crate) fn finish_express_cleanup(folder: &Path) -> Result<(), StepError> {
    if setting(folder, "installer_driver").is_none()
        || setting(folder, "stick").as_deref() != Some("stick.img")
        || driver_update::request::pending(folder).is_some()
    {
        return Ok(());
    }
    release_stick(folder)
}

fn release_stick(folder: &Path) -> Result<(), StepError> {
    set_keys(folder, &[("stick", None), ("installer_driver", None)])?;
    let _ = fs::remove_file(folder.join("stick.img"));
    Ok(())
}

impl RealSteps<'_> {
    pub(super) fn can_boot_express_disc(&mut self, prepared: bool) -> Result<bool, StepError> {
        if prepared && !matches!(self.control.machine_state(&self.setup.id).0.as_str(), "off" | "failed") {
            return Ok(false);
        }
        let disk = fs::symlink_metadata(self.disk_path())
            .map_err(|why| StepError::new(format!("Cannot check the Windows disk: {why}")))?;
        if !disk.is_file() || disk.len() == 0 {
            return Err(StepError::new("Check the Windows disk before trying again."));
        }
        if !prepared && disk.blocks() != 0 {
            return Err(StepError::new("Windows Setup needs an empty disk. The existing disk was kept."));
        }
        Ok(disk.blocks() == 0)
    }

    /// The status on the stick is the evidence needed to repeat FirstStart.
    /// Commit the result before releasing that evidence, even if the agent exits here.
    pub(super) fn complete_express(&self, info: &InstallInfo) -> Result<Ended, StepError> {
        let mut done = info.clone();
        done.finish_step(Step::FirstStart);
        let folder = self.folder();
        state::save(&folder, &done)
            .map_err(|why| StepError::new(format!("Cannot save the Windows installation result: {why}")))?;
        release_stick(&folder)?;
        Ok(Ended::Done)
    }

    /// Recheck the selected release at the point it goes on the stick. Never mix a cached
    /// package from another install or additional loose files into a signed release.
    pub(super) fn express_package(&self) -> Result<Vec<PathBuf>, StepError> {
        let invalid = || {
            StepError::coded(
                "driver_cache",
                "The saved Kosmodrom package changed. Try again to download a verified copy.",
            )
        };
        let version =
            setting(&self.folder(), "installer_driver").filter(|v| is_version(v)).ok_or_else(invalid)?;
        let folder = self.setup.downloads.join(driver::WINDOWS.folder).join(&version);
        driver::release_files(&driver::WINDOWS, &folder, &self.transport.release_keys()).ok_or_else(invalid)
    }

    /// Keep a confirmed update task available for a later repair through Display, without
    /// crediting the skipped driver or Tools with a successful installation.
    pub(super) fn keep_update_task(&mut self) {
        let said = self.control.serial(&self.setup.id);
        let said = latest_logon(&said);
        if said.lines().any(|line| line.trim() == "guesthouse: update task ready") {
            let start_task = driver_update::report::parse(said, false).start_task;
            driver_update::request::keep_heard(
                &self.folder(),
                &driver_update::report::Heard { start_task, ..Default::default() },
            );
        }
    }

    pub(super) fn resume_windows(&mut self) -> Result<(), StepError> {
        let id = &self.setup.id;
        if matches!(self.control.machine_state(id).0.as_str(), "off" | "failed") {
            self.control.start(id).map_err(StepError::new)?;
        }
        Ok(())
    }

    /// The display script ran after reboot. Verify the driver actually bound to Kosmodrom,
    /// that future updates can run and that Tools answers over the real serial channel.
    pub(super) fn verify_express(&mut self, said: &str, progress: Progress) -> Result<bool, StepError> {
        let heard = driver_update::report::parse(said, false);
        let expected = setting(&self.folder(), "installer_driver");
        if !heard.version.as_deref().is_some_and(|v| {
            !newer("0.3.239", v) && !expected.as_deref().is_some_and(|wanted| newer(wanted, v))
        }) {
            return Err(repair("Kosmodrom is not running the required display driver"));
        }
        if heard.start_task.is_none_or(|v| v < driver_update::windows_task::START_TASK_VERSION)
            || !said.lines().any(|line| line.trim() == "guesthouse: update task ready")
        {
            return Err(repair("The Windows driver update task did not register"));
        }
        if !matches!(heard.parts.serial, Some(Said::SerialIn { .. } | Said::SerialLater { .. })) {
            return Err(repair("The VirtIO serial driver did not install"));
        }
        let in_place = matches!(
            heard.parts.helper,
            Some(Said::HelperIn { .. } | Said::PortClosed { .. } | Said::OldPolicy { .. })
        );
        if !in_place {
            return Err(repair("The clipboard helper did not install"));
        }
        if !said.lines().any(|line| line.trim() == "guesthouse: network ready") {
            return Err(repair("The Windows network driver is not active"));
        }
        let began = self.control.now_ms();
        loop {
            if !progress(Report::Fraction(0.95)) {
                return Ok(false);
            }
            if let Ok(version) = self.control.windows_helper(&self.setup.id)
                && version >= guest_channel::WINDOWS_HELPER_VERSION
            {
                guest_channel::record_helper(&self.folder(), version);
                return Ok(true);
            }
            if self.control.now_ms().saturating_sub(began) >= 60_000 {
                return Err(StepError::coded(
                    "tools_offline",
                    "Guesthouse Tools did not answer after restart. Sign in, check that GuesthouseAgent is running in Task Scheduler, then try again.",
                ));
            }
            self.control.sleep_ms(POLL_MS);
        }
    }
}

fn repair(problem: &str) -> StepError {
    StepError::coded(
        "tools_setup",
        format!(
            "{problem}. Run guesthouse-first-logon.ps1 from the RUXN drive in an administrator PowerShell window. Sign in after the restart and try again."
        ),
    )
}
