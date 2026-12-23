// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Keep Kali's interactive installer on the display. Its reopen-console script
//! looks up tty1 instead of tty0 and otherwise picks the serial port alone.

use crate::install::fetch::sha256_of;
use crate::launch::{InstallerBoot, Launch};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use tempfile::TempDir;

// kali-linux-2026.3-installer-arm64.iso, https://cdimage.kali.org/kali-2026.3/SHA256SUMS.
// Never replace a custom boot menu or a remaster's choice of kernel or preseed.
const SIZE: u64 = 4_051_513_344;
const SHA256: &str = "c4a7f9bf3a0ff07c8263fe9e9b0edba0cc3d9b408f1d8f06c066df0afce23072";
const KERNEL: &str = "install.a64/vmlinuz";
const INITRD: &str = "install.a64/gtk/initrd.gz";
const HOOK: &str = "usr/lib/finish-install.d/09guesthouse-display";
const DISPLAY: &[u8] = include_bytes!("kali-display.finish");
const PAYLOAD: &str = "guesthouse-kosm";
const PACKAGES: [&str; 2] = ["guesthouse-kosm-kmod.deb", "guesthouse-kosm-mesa.deb"];
// The ISO's Graphical install entry with console=tty1. Nothing after the
// separator changes, so the installed kernel keeps its normal consoles.
const ARGS: &str = "net.ifnames=0 console=tty1 preseed/file=/cdrom/simple-cdd/default.preseed simple-cdd/profiles=kali,offline --- quiet";

pub(super) fn prepare(launch: &mut Launch) -> Option<TempDir> {
    let iso = launch.installer.as_deref()?;
    // The prepared kernel is the installer's own, so a guest that restarts would install again.
    if !launch.manual_linux
        || launch.disk_first
        || launch.answer_disc.is_some()
        || launch.installer_boot.is_some()
        || fs::metadata(iso).ok()?.len() != SIZE
        || sha256_of(iso).ok()? != SHA256
    {
        return None;
    }
    match stage(iso, &launch.run_dir, driver_bundle().as_deref()) {
        Ok((dir, boot)) => {
            launch.installer_boot = Some(boot);
            Some(dir)
        }
        Err(e) => {
            eprintln!("guesthouse-agent: using Kali's own boot menu after display preparation failed: {e}");
            None
        }
    }
}

// Only the app's own sealed resources can supply packages that run as root.
fn driver_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let helpers = crate::tools::helpers_beside(&exe)?;
    let dir = helpers.parent()?.join("Resources/kali/2026.3/arm64");
    (dir.canonicalize().ok()? == dir).then_some(dir)
}

fn stage(iso: &Path, run: &Path, bundle: Option<&Path>) -> io::Result<(TempDir, InstallerBoot)> {
    let dir = tempfile::tempdir_in(run)?;
    let root = dir.path();
    let kernel = root.join("kernel");
    let initrd = root.join("initrd");
    // Write only to fresh regular files. No archive paths are unpacked on the host.
    for (entry, dest) in [(KERNEL, &kernel), (INITRD, &initrd)] {
        let out = crate::environment::Child::Tool
            .command("/usr/bin/tar")
            .arg("-xOf")
            .arg(iso)
            .arg(entry)
            .stdout(File::create_new(dest)?)
            .output()?;
        if !out.status.success() || dest.metadata()?.len() == 0 {
            return Err(io::Error::other(format!(
                "cannot read {entry}: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
    }
    append_hook(root, &initrd, bundle)?;
    Ok((dir, InstallerBoot { kernel, initrd, command_line: ARGS.to_owned() }))
}

// Linux accepts concatenated initramfs archives. Leave the compressed installer
// intact and align the following uncompressed newc header to four bytes.
fn append_hook(root: &Path, initrd: &Path, bundle: Option<&Path>) -> io::Result<()> {
    let hook = root.join(HOOK);
    fs::create_dir_all(hook.parent().unwrap())?;
    fs::write(&hook, DISPLAY)?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    let mut tar = crate::environment::Child::Archive.command("/usr/bin/tar");
    tar.current_dir(root).args(["-cf", "-", "--format", "newc", "--uid", "0", "--gid", "0", HOOK]);
    if let Some(bundle) = bundle {
        match stage_drivers(bundle, &root.join(PAYLOAD)) {
            Ok(()) => {
                tar.arg(PAYLOAD);
            }
            Err(error) => eprintln!("guesthouse-agent: using the Kali framebuffer only: {error}"),
        }
    }
    let archive = tar.output()?;
    if !archive.status.success() {
        return Err(io::Error::other(String::from_utf8_lossy(&archive.stderr).into_owned()));
    }
    let mut file = File::options().append(true).open(initrd)?;
    let padding = (4 - file.metadata()?.len() % 4) % 4;
    file.write_all(&[0; 3][..padding as usize])?;
    file.write_all(&archive.stdout)
}

// Never pass an arbitrary file list to tar or to the guest's checksum tool.
// Verify the staged bytes and include the directory only as a complete set.
fn stage_drivers(bundle: &Path, dest: &Path) -> io::Result<()> {
    fs::create_dir(dest)?;
    let mut sums = String::new();
    for name in PACKAGES.into_iter().chain(["SHA256SUMS"]) {
        let source = bundle.join(name);
        let meta = source.symlink_metadata()?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(io::Error::other(format!("invalid Kali driver file: {name}")));
        }
        let target = dest.join(name);
        fs::copy(source, &target)?;
        if name != "SHA256SUMS" {
            sums.push_str(&format!("{}  {name}\n", sha256_of(&target)?));
        }
    }
    if fs::read(dest.join("SHA256SUMS"))? != sums.as_bytes() {
        return Err(io::Error::other("Kali driver checksums do not match"));
    }
    fs::write(dest.join("install.sh"), include_bytes!("kali-kosm.sh"))?;
    fs::write(dest.join("guesthouse-kosm.service"), include_bytes!("kali-kosm.service"))
}

#[cfg(test)]
mod tests;
