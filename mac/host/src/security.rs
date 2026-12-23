// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Virtual TPM 2.0 (`swtpm`) and Secure Boot firmware configuration for managed VMs.

use crate::launch::WINDOWS;
use crate::snapshots::refuse_unless_stopped;
use crate::store;
use crate::tools;
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const TPM_DIR: &str = "tpm";
pub const TPM_SOCKET: &str = "tpm.sock";
pub const TPM_PID_FILE: &str = "swtpm.pid";
pub const TPM_LOG_FILE: &str = "swtpm.log";
pub const SECURE_CODE_FILE: &str = "edk2-aarch64-secure-code.fd";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecurityStatus {
    pub tpm: bool,
    pub secure_boot: bool,
    pub swtpm_available: bool,
    pub swtpm_path: Option<String>,
    pub secure_boot_firmware_available: bool,
    pub windows_testsigning_warning: Option<String>,
}

/// Command-line arguments passed to `swtpm socket` for TPM 2.0 emulation.
pub fn swtpm_args(state_dir: &Path, socket: &Path, log: &Path) -> Vec<String> {
    vec![
        "socket".into(),
        "--tpm2".into(),
        "--tpmstate".into(),
        format!("dir={}", state_dir.display()),
        "--ctrl".into(),
        format!("type=unixio,path={}", socket.display()),
        "--terminate".into(),
        "--log".into(),
        format!("file={}", log.display()),
    ]
}

/// Locates `swtpm` in bundled `Contents/Helpers`, `GUESTHOUSE_SWTPM` (unsigned only), or Homebrew.
pub fn find_swtpm(exe: Option<&Path>, signed: bool) -> Option<PathBuf> {
    if let Some(helpers) = exe.and_then(tools::helpers_beside) {
        let bundled = helpers.join("swtpm");
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    if !signed {
        if let Some(env_path) = crate::environment::development("GUESTHOUSE_SWTPM")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file())
        {
            return Some(env_path);
        }
        for candidate in ["/opt/homebrew/bin/swtpm", "/usr/local/bin/swtpm"] {
            let p = Path::new(candidate);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }
    }
    None
}

/// Locates a Secure Boot-capable `edk2-aarch64-secure-code.fd` image for a machine.
pub fn find_secure_boot_firmware(
    machine_folder: &Path,
    extra_dirs: &[PathBuf],
    signed: bool,
) -> Option<PathBuf> {
    let local = machine_folder.join(SECURE_CODE_FILE);
    if local.is_file() {
        return Some(local);
    }
    for dir in extra_dirs {
        let p = dir.join(SECURE_CODE_FILE);
        if p.is_file() {
            return Some(p);
        }
    }
    if !signed
        && let Some(env_path) = crate::environment::development("GUESTHOUSE_SECURE_BOOT_CODE")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file())
    {
        return Some(env_path);
    }
    None
}

fn default_firmware_dirs(exe: Option<&Path>, signed: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(helpers) = exe.and_then(tools::helpers_beside)
        && let Some(contents) = helpers.parent()
    {
        dirs.push(contents.join("Resources/firmware"));
    }
    if !signed
        && let Some(dir) = crate::environment::development("GUESTHOUSE_FIRMWARE_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    {
        dirs.push(dir);
    }
    dirs
}

/// Returns TPM 2.0 / Secure Boot status and host helper availability for machine `id`.
pub fn status(machines: &Path, id: &str) -> Result<SecurityStatus, String> {
    let machine = store::find(machines, id)?;
    let exe = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    let signed = false;
    let swtpm = find_swtpm(exe.as_deref(), signed);
    let dirs = default_firmware_dirs(exe.as_deref(), signed);
    let sb_fw = find_secure_boot_firmware(Path::new(&machine.folder), &dirs, signed);
    let windows_testsigning_warning = (machine.kind == WINDOWS).then(|| {
        "Windows' test-signed Guesthouse graphics driver (ruxnwddm) cannot load when Secure Boot is enabled unless the firmware trusts the driver certificate or WHQL signing is used."
            .to_owned()
    });
    Ok(SecurityStatus {
        tpm: machine.tpm,
        secure_boot: machine.secure_boot,
        swtpm_available: swtpm.is_some(),
        swtpm_path: swtpm.map(|p| p.display().to_string()),
        secure_boot_firmware_available: sb_fw.is_some(),
        windows_testsigning_warning,
    })
}

/// Saves `tpm` and `secure_boot` preferences in stopped machine `id`'s `machine.json`.
pub fn set_security(machines: &Path, id: &str, tpm: bool, secure_boot: bool) -> Result<(), String> {
    let machine = store::find(machines, id)?;
    refuse_unless_stopped(machines, &machine)?;
    store::update_settings_json(machines, id, |settings| {
        settings["tpm"] = tpm.into();
        settings["secure_boot"] = secure_boot.into();
        Ok(())
    })
}

/// Copies a VM's TPM state directory (`tpm/`) to `to`, cloning/copying regular files recursively.
pub(crate) fn copy_tpm_state(from: &Path, to: &Path) -> Result<(), String> {
    if !from.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(to).map_err(|e| format!("Cannot make {}: {e}", to.display()))?;
    for entry in std::fs::read_dir(from).map_err(|e| format!("Cannot read {}: {e}", from.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        if ty.is_dir() {
            copy_tpm_state(&src, &dst)?;
        } else if ty.is_file() {
            crate::create::clone_or_copy(&src, &dst)
                .map_err(|e| format!("Cannot copy {}: {e}", src.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::PID_FILE;
    use crate::process;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gh-sec-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn swtpm_and_firmware_are_found_from_either_folder_of_the_bundle() {
        let dir = scratch();
        let contents = dir.0.join("Guesthouse.app/Contents");
        let helpers = contents.join("Helpers");
        fs::create_dir_all(&helpers).unwrap();
        let swtpm = helpers.join("swtpm");
        fs::write(&swtpm, "").unwrap();
        for exe in [contents.join("MacOS/guesthouse-agent"), helpers.join("guesthouse-vm")] {
            for signed in [false, true] {
                assert_eq!(find_swtpm(Some(&exe), signed), Some(swtpm.clone()), "{exe:?}");
            }
            assert_eq!(default_firmware_dirs(Some(&exe), true), [contents.join("Resources/firmware")]);
        }
        // Beside the program is not enough for a signed one: it has to be a bundle.
        let loose = dir.0.join("Helpers");
        fs::create_dir_all(&loose).unwrap();
        fs::write(loose.join("swtpm"), "").unwrap();
        assert_eq!(find_swtpm(Some(&loose.join("guesthouse-vm")), true), None);
    }

    #[test]
    fn swtpm_args_and_round_trip_and_running_refusal() {
        let args =
            swtpm_args(Path::new("/m/win/tpm"), Path::new("/r/win/tpm.sock"), Path::new("/r/win/swtpm.log"));
        assert_eq!(args[0], "socket");
        assert!(args.contains(&"--tpm2".to_owned()));
        assert!(args.iter().any(|a| a == "dir=/m/win/tpm"));
        assert!(args.iter().any(|a| a == "type=unixio,path=/r/win/tpm.sock"));

        let dir = scratch();
        let machines = dir.0.join("Machines");
        let run = store::run_folder(&machines, "win");
        fs::create_dir_all(machines.join("win")).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::write(
            machines.join("win/machine.json"),
            r#"{"name":"Windows 11","kind":"windows","cores":4,"memory_mb":4096,"disk":"win.img"}"#,
        )
        .unwrap();

        set_security(&machines, "win", true, false).unwrap();
        let m = store::find(&machines, "win").unwrap();
        assert!(m.tpm);
        assert!(!m.secure_boot);
        let st = status(&machines, "win").unwrap();
        assert!(st.tpm);
        assert!(st.windows_testsigning_warning.is_some());

        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &me).unwrap();
        assert!(set_security(&machines, "win", false, false).is_err());
    }
}
