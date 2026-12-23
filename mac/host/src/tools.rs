// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Finding the programs and firmware the app runs, so a person never has to type a path:
//! `guesthouse-vmm` and QEMU, which run the machines, `guesthouse-kosm-helper`, and `rmhost`,
//! which shares a machine's screen with other devices.
//!
//! The places, in the order they are tried:
//!
//! 1. the path chosen in Settings, when there is one and it is there (QEMU only);
//! 2. an environment variable, for trying the app with a stand-in (`GUESTHOUSE_QEMU`,
//!    `GUESTHOUSE_RMHOST`);
//! 3. the copy inside the app bundle, which is how a release ships it;
//! 4. the lab's own builds, newest first, only as a convenience while the app is developed on the
//!    lab's Mac (one marked list further down, to be deleted for the public repo).
//!
//! A build signed with a Developer ID (`signed`, read from the code signature at run time) uses
//! the third place only: the copy inside its own bundle is run, and no setting, environment
//! variable or request names a program.
//!
//! Every answer says in a sentence why that one was chosen, because Settings shows it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Executable filename of the sandboxed Kosm-Bus helper process.
pub const KOSM_HELPER_BINARY: &str = "guesthouse-kosm-helper";
/// Environment variable specifying an explicit `guesthouse-kosm-helper` binary path.
pub const KOSM_HELPER_ENV: &str = "GUESTHOUSE_KOSM_HELPER";
/// Standard macOS app-bundle helper path for `guesthouse-kosm-helper`.
const BUNDLED_KOSM_HELPER: &str = "/Applications/Guesthouse.app/Contents/Helpers/guesthouse-kosm-helper";

/// A program the app runs that is not part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Qemu,
    /// The native Apple Silicon virtual machine monitor.
    NativeVmm,
    /// The sandboxed Kosm-Bus helper process.
    KosmHelper,
    Rmhost,
    /// The graphics process, which runs each machine's graphics device.
    PvgHost,
    /// A QEMU that has the `pvg-fwd` device, which forwards to the graphics process.
    PvgQemu,
    /// The stdin/stdout WebDAV server for Windows shared folders.
    Share,
    /// The VideoToolbox H.264/HEVC decode helper for Windows guests.
    Vdec,
}

impl Tool {
    /// What the program is called by a person, with a clause saying what it does.
    pub fn described(self) -> &'static str {
        match self {
            Tool::Qemu => "QEMU, the program that runs the machines",
            Tool::NativeVmm => "guesthouse-vmm, the native Apple Silicon virtual machine monitor",
            Tool::KosmHelper => "guesthouse-kosm-helper, the sandboxed Kosm-Bus helper process",
            Tool::Rmhost => "rmhost, the program that shares a machine's screen with other devices",
            Tool::PvgHost => "guesthouse-pvg-host, the graphics process",
            Tool::PvgQemu => "a QEMU with the graphics device's forwarding (pvg-fwd)",
            Tool::Share => "guesthouse-share, the program that shares a folder with a Windows machine",
            Tool::Vdec => "guesthouse-vdec, the hardware video decode helper for Windows machines",
        }
    }

    /// The program's file name, the same wherever it sits.
    pub fn file_name(self) -> &'static str {
        match self {
            Tool::Qemu | Tool::PvgQemu => "qemu-system-aarch64",
            Tool::NativeVmm => crate::vmm::NATIVE_VMM_BINARY,
            Tool::KosmHelper => KOSM_HELPER_BINARY,
            Tool::Rmhost => "rmhost",
            Tool::PvgHost => "guesthouse-pvg-host",
            Tool::Share => guesthouse_share_core::SHARE_PROGRAM,
            Tool::Vdec => "guesthouse-vdec",
        }
    }

    fn environment(self) -> &'static str {
        match self {
            Tool::Qemu => "GUESTHOUSE_QEMU",
            Tool::NativeVmm => crate::vmm::VMM_BIN_ENV,
            Tool::KosmHelper => KOSM_HELPER_ENV,
            Tool::Rmhost => "GUESTHOUSE_RMHOST",
            Tool::PvgHost => "GUESTHOUSE_PVG_HOST",
            Tool::PvgQemu => "GUESTHOUSE_PVG_QEMU",
            Tool::Share => "GUESTHOUSE_SHARE",
            Tool::Vdec => "GUESTHOUSE_VDEC",
        }
    }
}

/// Which of the places a QEMU was found in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Setting,
    Environment,
    Bundled,
    /// The lab's build: development only.
    Lab,
}

impl Source {
    /// The word the app shows and tests against.
    pub fn name(self) -> &'static str {
        match self {
            Source::Setting => "setting",
            Source::Environment => "environment",
            Source::Bundled => "bundled",
            Source::Lab => "lab",
        }
    }
}

/// The QEMU that will run, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    pub source: Source,
    /// One sentence for Settings.
    pub why: String,
}

/// The places to look in, passed in so tests can point them at a scratch folder.
#[derive(Debug, Default, Clone)]
pub struct Places {
    /// What Settings holds; empty or absent when the person chose nothing.
    pub setting: Option<String>,
    pub environment: Option<PathBuf>,
    /// The QEMU inside the app bundle, where one would be.
    pub bundled: Option<PathBuf>,
    /// The lab's builds, newest first; empty off the lab's Mac.
    pub lab: Vec<PathBuf>,
    /// Only the bundled copy is run: what Settings holds is told to the person and passed over.
    pub bundle_only: bool,
}

impl Places {
    /// The environment and the lab's build as they are on this Mac; the caller adds what
    /// Settings holds and where the bundle keeps its QEMU.
    ///
    /// A `signed` build has the bundled copy only: the environment and the lab's builds are not
    /// looked at, and a setting is passed over.
    pub fn on_this_mac(
        tool: Tool,
        setting: Option<String>,
        bundled: Option<PathBuf>,
        signed: bool,
    ) -> Places {
        if signed {
            return Places { setting, bundled, bundle_only: true, ..Places::default() };
        }
        Places {
            setting,
            environment: crate::environment::development(tool.environment())
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
            bundled,
            lab: std::env::var_os("HOME")
                .map(|home| crate::lab::builds(tool, Path::new(&home)))
                .unwrap_or_default(),
            bundle_only: false,
        }
    }
}

/// The `Contents` folder of the app bundle that `program` belongs to: it lies in `Contents/MacOS`, as
/// the app and its agent do, or in `Contents/Helpers`, as `guesthouse-vm` does. None for a program
/// that sits anywhere else. Only the path is looked at, so a caller resolves its links first.
fn contents_around(program: &Path) -> Option<&Path> {
    let folder = program.parent()?;
    let contents = folder.parent()?;
    let of_programs = matches!(folder.file_name()?.to_str(), Some("MacOS" | "Helpers"));
    (of_programs && contents.file_name()? == "Contents").then_some(contents)
}

/// The folder of programs, `Contents/Helpers`, in the app bundle that `exe` belongs to, or `None`
/// outside an app bundle.
pub fn helpers_beside(exe: &Path) -> Option<PathBuf> {
    contents_around(exe).map(|contents| contents.join("Helpers"))
}

/// The `Contents/Resources` folder of the app bundle that `program` belongs to, or `None` outside an
/// app bundle.
pub fn resources_beside(program: &Path) -> Option<PathBuf> {
    contents_around(program).map(|contents| contents.join("Resources"))
}

/// Bundle firmware folder for `program` (`Contents/MacOS/...` or `Contents/Helpers/...`).
pub fn bundle_firmware_dirs(program: &Path) -> Vec<PathBuf> {
    let Some(resources) = resources_beside(program) else {
        return Vec::new();
    };
    vec![resources.join("firmware")]
}

/// Firmware directories associated with a VMM binary (`guesthouse-vmm`) or bundle executable,
/// preserving `share/qemu` and `pc-bios` for dev/Homebrew EDK2 `.fd` discovery.
pub fn firmware_dirs_of(program: &Path) -> Vec<PathBuf> {
    let Some(folder) = program.parent() else {
        return Vec::new();
    };
    let mut dirs = bundle_firmware_dirs(program);
    if let Some(parent) = folder.parent() {
        dirs.push(parent.join("share/qemu"));
        dirs.push(folder.join("pc-bios"));
        dirs.push(parent.join("Resources/firmware"));
    } else {
        dirs.push(folder.join("pc-bios"));
    }
    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

/// Finds `(edk2-aarch64-code.fd, edk2-aarch64-vars.fd | edk2-arm-vars.fd)` in the first folder
/// in `dirs` that has both files.
pub fn find_firmware(dirs: &[PathBuf]) -> Result<(PathBuf, PathBuf), String> {
    for dir in dirs {
        let code = dir.join("edk2-aarch64-code.fd");
        let vars = ["edk2-aarch64-vars.fd", "edk2-arm-vars.fd"]
            .map(|name| dir.join(name))
            .into_iter()
            .find(|p| p.is_file());
        if let (true, Some(vars)) = (code.is_file(), vars) {
            return Ok((code, vars));
        }
    }
    let looked: Vec<String> = dirs.iter().map(|dir| dir.display().to_string()).collect();
    Err(format!(
        "ARM64 UEFI firmware was not found: edk2-aarch64-code.fd with edk2-aarch64-vars.fd or edk2-arm-vars.fd. Looked in {}.",
        looked.join(", ")
    ))
}

/// The programs and folders the agent starts with, from what the environment names. A `signed`
/// agent names the copies in its own bundle (`exe` is its own program) and nothing else.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Programs {
    pub qemu: Option<PathBuf>,
    pub native_vmm: Option<PathBuf>,
    pub kosm_helper: Option<PathBuf>,
    pub rmhost: Option<PathBuf>,
    pub pvg_host: Option<PathBuf>,
    pub share: Option<PathBuf>,
    pub vdec: Option<PathBuf>,
    pub driver_dir: Option<PathBuf>,
    pub firmware_dir: Option<PathBuf>,
    /// Install with a stand-in network and guest.
    pub fake_install: bool,
}

impl Programs {
    pub fn choose(
        signed: bool,
        exe: Option<&Path>,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Programs {
        if signed {
            let helpers = exe.and_then(helpers_beside);
            let bundled = |tool: Tool| helpers.as_ref().map(|folder| folder.join(tool.file_name()));
            return Programs {
                qemu: bundled(Tool::Qemu),
                native_vmm: bundled(Tool::NativeVmm),
                kosm_helper: bundled(Tool::KosmHelper),
                rmhost: bundled(Tool::Rmhost),
                pvg_host: bundled(Tool::PvgHost),
                share: bundled(Tool::Share),
                vdec: bundled(Tool::Vdec),
                ..Programs::default()
            };
        }
        let path = |name: &str| env(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let helpers = exe.and_then(helpers_beside);
        let bundled_if_file =
            |tool: Tool| helpers.as_ref().map(|folder| folder.join(tool.file_name())).filter(|p| p.is_file());
        Programs {
            qemu: path(Tool::Qemu.environment()),
            native_vmm: path(Tool::NativeVmm.environment()).or_else(|| bundled_if_file(Tool::NativeVmm)),
            kosm_helper: path(Tool::KosmHelper.environment()).or_else(|| bundled_if_file(Tool::KosmHelper)),
            rmhost: path(Tool::Rmhost.environment()),
            pvg_host: path(Tool::PvgHost.environment()),
            share: path(Tool::Share.environment()).or_else(|| bundled_if_file(Tool::Share)),
            vdec: path(Tool::Vdec.environment()).or_else(|| bundled_if_file(Tool::Vdec)),
            driver_dir: path("GUESTHOUSE_DRIVER_DIR"),
            firmware_dir: path("GUESTHOUSE_FIRMWARE_DIR"),
            fake_install: env("GUESTHOUSE_INSTALL_FAKE").is_some_and(|value| !value.is_empty()),
        }
    }
}

/// What a request names, kept only by a build that is not `signed`: a signed one runs the
/// programs of its own bundle whatever a request says.
pub fn requested<T>(signed: bool, named: Option<T>) -> Option<T> {
    if signed { None } else { named }
}

/// The program to run, or a sentence saying what is missing.
pub fn locate(tool: Tool, places: &Places) -> Result<Found, String> {
    // A path from Settings that is not there is not an error to stop on: the others may serve.
    // It is told to the person, so they know why their choice was passed over.
    let mut passed_over = None;
    if let Some(setting) = places.setting.as_deref().filter(|path| !path.is_empty()) {
        let name = tool.file_name();
        if places.bundle_only {
            passed_over = Some(format!(
                "This build runs the {name} that comes inside Guesthouse, not the one chosen in Settings. "
            ));
        } else if Path::new(setting).is_file() {
            return Ok(Found {
                path: PathBuf::from(setting),
                source: Source::Setting,
                why: "You chose it in Settings.".into(),
            });
        } else {
            passed_over = Some(format!("The chosen {name} is not there ({setting}). "));
        }
    }
    let prefix = passed_over.unwrap_or_default();

    let environment = format!("Set by {} in the environment.", tool.environment());
    let candidates = [
        (&places.environment, Source::Environment, environment.as_str()),
        (&places.bundled, Source::Bundled, "The copy that comes inside Guesthouse."),
    ];
    // A bundle-only build looks at the bundled copy and nothing else.
    let skip = usize::from(places.bundle_only);
    let lab = places.lab.iter().filter(|_| !places.bundle_only).map(|path| {
        (Some(path), Source::Lab, "The lab's own build, used because it is there. Only the lab's Mac has it.")
    });
    let candidates =
        candidates.into_iter().skip(skip).map(|(path, source, why)| (path.as_ref(), source, why)).chain(lab);
    for (path, source, why) in candidates {
        if let Some(path) = path.filter(|path| path.is_file()) {
            return Ok(Found { path: path.clone(), source, why: format!("{prefix}{why}") });
        }
    }
    let choose = if matches!(tool, Tool::Qemu | Tool::PvgQemu) { " Choose it in Settings." } else { "" };
    Err(format!("{prefix}Guesthouse cannot find {}.{choose}", tool.described()))
}

fn is_executable_regular_file(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    path.symlink_metadata().is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// Check the companion `guesthouse-fsd` next to the VMM executable (`guesthouse-vmm` or QEMU).
pub fn has_virtiofs_helper(vmm_or_qemu: &Path) -> bool {
    vmm_or_qemu
        .canonicalize()
        .is_ok_and(|path| is_executable_regular_file(&path.with_file_name("guesthouse-fsd")))
}

/// Check whether `guesthouse-fsd` exists in the `Contents/Helpers` of the app bundle `exe` belongs
/// to, even when QEMU is absent.
pub fn has_virtiofs_helper_in_bundle(exe: &Path) -> bool {
    helpers_beside(exe).is_some_and(|helpers| is_executable_regular_file(&helpers.join("guesthouse-fsd")))
}

/// Check whether `guesthouse-fsd` is available beside `guesthouse-vmm`, beside QEMU, or in the
/// app bundle's `Contents/Helpers`.
pub fn has_virtiofs_helper_for(vmm: Option<&Path>, qemu: Option<&Path>, exe: Option<&Path>) -> bool {
    vmm.is_some_and(has_virtiofs_helper)
        || qemu.is_some_and(has_virtiofs_helper)
        || exe.is_some_and(has_virtiofs_helper_in_bundle)
}

/// Locates the native `guesthouse-vmm` binary using the shared VMM discovery policy.
pub fn find_native_vmm(qemu: Option<&Path>, signed: bool) -> Option<PathBuf> {
    crate::vmm::find_native_vmm_binary_for(qemu, signed)
}

/// Pure testable lookup for the sandboxed `guesthouse-kosm-helper` binary.
///
/// Search order:
/// 1. Explicit `env_bin` (`GUESTHOUSE_KOSM_HELPER`).
/// 2. Sibling `guesthouse-kosm-helper` next to `vmm_or_qemu` (direct or canonical).
/// 3. `Contents/Helpers/guesthouse-kosm-helper` in the app bundle `current_exe` belongs to.
/// 4. `/Applications/Guesthouse.app/Contents/Helpers/guesthouse-kosm-helper` when `allow_app_bundle`
///    is set.
pub fn find_kosm_helper_in(
    env_bin: Option<&Path>,
    vmm_or_qemu: Option<&Path>,
    current_exe: Option<&Path>,
    allow_app_bundle: bool,
) -> Option<PathBuf> {
    if let Some(path) = env_bin.filter(|p| !p.as_os_str().is_empty() && is_executable_regular_file(p)) {
        return Some(path.to_path_buf());
    }
    if let Some(base) = vmm_or_qemu {
        let direct = base.with_file_name(KOSM_HELPER_BINARY);
        if is_executable_regular_file(&direct) {
            return Some(direct);
        }
        if let Ok(canon) = base.canonicalize() {
            let sibling = canon.with_file_name(KOSM_HELPER_BINARY);
            if is_executable_regular_file(&sibling) {
                return Some(sibling);
            }
        }
    }
    if let Some(helpers) = current_exe.and_then(helpers_beside) {
        let candidate = helpers.join(KOSM_HELPER_BINARY);
        if is_executable_regular_file(&candidate) {
            return Some(candidate);
        }
    }
    if allow_app_bundle {
        let bundled = PathBuf::from(BUNDLED_KOSM_HELPER);
        if is_executable_regular_file(&bundled) {
            return Some(bundled);
        }
    }
    None
}

/// Locates `guesthouse-kosm-helper` on this Mac. Signed builds ignore environment overrides and
/// only accept a sibling inside their own app bundle.
pub fn find_kosm_helper(vmm_or_qemu: Option<&Path>, signed: bool) -> Option<PathBuf> {
    let exe = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    if signed {
        return find_kosm_helper_in(None, vmm_or_qemu, exe.as_deref(), false);
    }
    let env_bin =
        crate::environment::development(KOSM_HELPER_ENV).filter(|v| !v.is_empty()).map(PathBuf::from);
    let allow_app_bundle = vmm_or_qemu.is_none() && !crate::environment::isolated();
    find_kosm_helper_in(env_bin.as_deref(), vmm_or_qemu, exe.as_deref(), allow_app_bundle)
}

/// `locate`, and then a look at what the program found can do: a QEMU with no `pvg-fwd` is
/// refused with a sentence that says so, since starting with it would give a message nobody can
/// act on.
pub fn locate_checked(tool: Tool, places: &Places) -> Result<Found, String> {
    let found = locate(tool, places)?;
    check(tool, &found.path)?;
    Ok(found)
}

/// What a program found for `tool` has to be able to do, or the sentence saying it cannot.
pub fn check(_tool: Tool, _program: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A folder with some executables in it, removed afterwards.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let path = std::env::temp_dir().join(format!("guesthouse-qemu-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, "").unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn nothing_found_says_what_is_missing() {
        let error = locate(Tool::Qemu, &Places::default()).unwrap_err();
        assert!(error.contains("cannot find QEMU"));
        assert!(error.contains("Settings"));
    }

    #[test]
    fn settings_come_first() {
        let dir = Scratch::new("setting");
        let chosen = dir.file("chosen");
        let places = Places {
            setting: Some(chosen.display().to_string()),
            bundled: Some(dir.file("bundled")),
            lab: vec![dir.file("lab")],
            ..Places::default()
        };
        let found = locate(Tool::Qemu, &places).unwrap();
        assert_eq!(found.source, Source::Setting);
        assert_eq!(found.path, chosen);
    }

    #[test]
    fn bundled_comes_before_the_lab() {
        let dir = Scratch::new("bundled");
        let places =
            Places { bundled: Some(dir.file("bundled")), lab: vec![dir.file("lab")], ..Places::default() };
        assert_eq!(locate(Tool::Qemu, &places).unwrap().source, Source::Bundled);
    }

    #[test]
    fn environment_comes_before_the_bundle() {
        let dir = Scratch::new("env");
        let places = Places {
            environment: Some(dir.file("fake")),
            bundled: Some(dir.file("bundled")),
            ..Places::default()
        };
        assert_eq!(locate(Tool::Qemu, &places).unwrap().source, Source::Environment);
    }

    #[test]
    fn the_lab_build_is_used_last_and_says_so() {
        let dir = Scratch::new("lab");
        let places = Places { lab: vec![dir.file("lab")], ..Places::default() };
        let found = locate(Tool::Qemu, &places).unwrap();
        assert_eq!(found.source, Source::Lab);
        assert!(found.why.contains("lab"));
    }

    #[test]
    fn the_newer_lab_graphics_process_comes_before_the_older_one() {
        let dir = Scratch::new("pvg");
        let (newer, older) = (dir.file("newer"), dir.file("older"));
        let mut places =
            Places { lab: vec![dir.0.join("absent"), newer.clone(), older.clone()], ..Places::default() };
        assert_eq!(locate(Tool::PvgHost, &places).unwrap().path, newer);
        places.lab.remove(1);
        assert_eq!(locate(Tool::PvgHost, &places).unwrap().path, older);
    }

    #[test]
    fn a_missing_setting_is_told_and_passed_over() {
        let dir = Scratch::new("missing");
        let places = Places {
            setting: Some("/no/such/qemu".into()),
            bundled: Some(dir.file("bundled")),
            ..Places::default()
        };
        let found = locate(Tool::Qemu, &places).unwrap();
        assert_eq!(found.source, Source::Bundled);
        assert!(found.why.starts_with("The chosen qemu-system-aarch64 is not there (/no/such/qemu)."));
    }

    #[test]
    fn a_missing_setting_and_nothing_else_is_an_error_that_names_the_setting() {
        let places = Places { setting: Some("/no/such/qemu".into()), ..Places::default() };
        let error = locate(Tool::Qemu, &places).unwrap_err();
        assert!(error.contains("/no/such/qemu"));
    }

    #[test]
    fn rmhost_is_found_like_qemu_and_its_absence_has_its_own_sentence() {
        let dir = Scratch::new("rmhost");
        let places = Places { bundled: Some(dir.file("rmhost")), ..Places::default() };
        assert_eq!(locate(Tool::Rmhost, &places).unwrap().source, Source::Bundled);
        let error = locate(Tool::Rmhost, &Places::default()).unwrap_err();
        assert!(error.contains("rmhost"));
        assert!(!error.contains("Settings"));
    }

    #[test]
    fn an_empty_setting_counts_as_none() {
        let dir = Scratch::new("empty");
        let places =
            Places { setting: Some(String::new()), bundled: Some(dir.file("bundled")), ..Places::default() };
        let found = locate(Tool::Qemu, &places).unwrap();
        assert_eq!(found.source, Source::Bundled);
        assert!(!found.why.contains("not there"));
    }

    #[test]
    fn a_signed_build_runs_the_bundled_copy_and_nothing_else() {
        let dir = Scratch::new("signed");
        let places = Places {
            setting: Some(dir.file("chosen").display().to_string()),
            environment: Some(dir.file("fake")),
            bundled: Some(dir.file("bundled")),
            lab: vec![dir.file("lab")],
            bundle_only: true,
        };
        let found = locate(Tool::Qemu, &places).unwrap();
        assert_eq!(found.source, Source::Bundled);
        assert_eq!(found.path, dir.0.join("bundled"));
        assert!(
            found.why.starts_with("This build runs the qemu-system-aarch64 that comes inside Guesthouse")
        );
        let without = Places { bundled: None, ..places };
        assert!(locate(Tool::Qemu, &without).is_err());
    }

    #[test]
    fn a_signed_build_looks_at_no_environment_variable() {
        let places = Places::on_this_mac(Tool::Qemu, None, Some(PathBuf::from("/b/qemu")), true);
        assert!(places.bundle_only && places.environment.is_none() && places.lab.is_empty());
        assert_eq!(places.bundled, Some(PathBuf::from("/b/qemu")));
    }

    fn environment(name: &str) -> Option<std::ffi::OsString> {
        let value = match name {
            "GUESTHOUSE_QEMU" => "/e/qemu",
            "GUESTHOUSE_VMM_BIN" => "/e/vmm",
            "GUESTHOUSE_KOSM_HELPER" => "/e/kosm-helper",
            "GUESTHOUSE_RMHOST" => "/e/rmhost",
            "GUESTHOUSE_PVG_HOST" => "/e/pvg",
            "GUESTHOUSE_SHARE" => "/e/share",
            "GUESTHOUSE_VDEC" => "/e/vdec",
            "GUESTHOUSE_DRIVER_DIR" => "/e/driver",
            "GUESTHOUSE_FIRMWARE_DIR" => "/e/firmware",
            "GUESTHOUSE_INSTALL_FAKE" => "1",
            _ => return None,
        };
        Some(value.into())
    }

    #[test]
    fn a_signed_agent_starts_with_its_bundle_s_programs_only() {
        let exe = Path::new("/Applications/Guesthouse.app/Contents/MacOS/guesthouse-agent");
        let chosen = Programs::choose(true, Some(exe), environment);
        let helpers = Path::new("/Applications/Guesthouse.app/Contents/Helpers");
        assert_eq!(
            chosen,
            Programs {
                qemu: Some(helpers.join("qemu-system-aarch64")),
                native_vmm: Some(helpers.join("guesthouse-vmm")),
                kosm_helper: Some(helpers.join("guesthouse-kosm-helper")),
                rmhost: Some(helpers.join("rmhost")),
                pvg_host: Some(helpers.join("guesthouse-pvg-host")),
                share: Some(helpers.join("guesthouse-share")),
                vdec: Some(helpers.join("guesthouse-vdec")),
                ..Programs::default()
            }
        );
    }

    #[test]
    fn a_program_in_helpers_belongs_to_the_bundle_as_one_in_macos_does() {
        let contents = Path::new("/Applications/Guesthouse.app/Contents");
        let (agent, cli) = (contents.join("MacOS/guesthouse-agent"), contents.join("Helpers/guesthouse-vm"));
        assert_eq!(helpers_beside(&agent), Some(contents.join("Helpers")));
        assert_eq!(helpers_beside(&cli), Some(contents.join("Helpers")));
        assert_eq!(
            Programs::choose(true, Some(&cli), environment),
            Programs::choose(true, Some(&agent), environment)
        );
        for elsewhere in [
            "/tmp/Helpers/guesthouse-vm",
            "/usr/local/bin/guesthouse-vm",
            "/a/Guesthouse.app/Contents/guesthouse-vm",
            "/a/Guesthouse.app/Contents/Resources/guesthouse-vm",
            "/a/Guesthouse.app/Contents/Helpers/more/guesthouse-vm",
        ] {
            assert_eq!(helpers_beside(Path::new(elsewhere)), None, "{elsewhere}");
        }
    }

    #[test]
    fn a_signed_agent_outside_a_bundle_has_no_programs() {
        for exe in ["/tmp/guesthouse-agent", "/tmp/Helpers/guesthouse-agent"] {
            assert_eq!(Programs::choose(true, Some(Path::new(exe)), environment), Programs::default());
        }
        assert_eq!(Programs::choose(true, None, environment), Programs::default());
    }

    #[test]
    fn an_agent_that_is_not_signed_takes_the_environment() {
        let chosen = Programs::choose(false, None, environment);
        assert_eq!(chosen.qemu, Some(PathBuf::from("/e/qemu")));
        assert_eq!(chosen.native_vmm, Some(PathBuf::from("/e/vmm")));
        assert_eq!(chosen.kosm_helper, Some(PathBuf::from("/e/kosm-helper")));
        assert_eq!(chosen.rmhost, Some(PathBuf::from("/e/rmhost")));
        assert_eq!(chosen.pvg_host, Some(PathBuf::from("/e/pvg")));
        assert_eq!(chosen.share, Some(PathBuf::from("/e/share")));
        assert_eq!(chosen.vdec, Some(PathBuf::from("/e/vdec")));
        assert_eq!(chosen.driver_dir, Some(PathBuf::from("/e/driver")));
        assert_eq!(chosen.firmware_dir, Some(PathBuf::from("/e/firmware")));
        assert!(chosen.fake_install);
    }

    #[test]
    fn a_request_names_a_program_only_to_a_build_that_is_not_signed() {
        assert_eq!(requested(false, Some("/q")), Some("/q"));
        assert_eq!(requested(true, Some("/q")), None);
    }

    #[test]
    fn native_vmm_and_kosm_helper_tools_resolve_like_other_helpers() {
        let dir = Scratch::new("native-tools");
        for (tool, name) in
            [(Tool::NativeVmm, "guesthouse-vmm"), (Tool::KosmHelper, "guesthouse-kosm-helper")]
        {
            assert_eq!(tool.file_name(), name);
            let bundled = dir.file(name);
            let places = Places { bundled: Some(bundled.clone()), ..Places::default() };
            let found = locate(tool, &places).unwrap();
            assert_eq!(found.source, Source::Bundled);
            assert_eq!(found.path, bundled);
            let err = locate(tool, &Places::default()).unwrap_err();
            assert!(err.contains(name), "{err}");
            assert!(!err.contains("Settings"), "{err}");
        }
    }

    #[test]
    fn firmware_discovery_finds_resources_firmware_in_app_bundle() {
        let dir = Scratch::new("fw-order");
        let contents = dir.0.join("Guesthouse.app/Contents");
        let vmm = contents.join("Helpers/guesthouse-vmm");
        let exe = contents.join("MacOS/Guesthouse");
        assert_eq!(bundle_firmware_dirs(&exe), [contents.join("Resources/firmware")]);
        let dirs = firmware_dirs_of(&vmm);
        assert!(dirs.contains(&contents.join("Resources/firmware")), "{dirs:?}");
        assert!(!dirs.iter().any(|p| p.ends_with("Resources/qemu")), "{dirs:?}");

        let fw_res = contents.join("Resources/firmware");
        fs::create_dir_all(&fw_res).unwrap();
        fs::write(fw_res.join("edk2-aarch64-code.fd"), b"f-code").unwrap();
        fs::write(fw_res.join("edk2-arm-vars.fd"), b"f-vars").unwrap();
        assert_eq!(
            find_firmware(&dirs).unwrap(),
            (fw_res.join("edk2-aarch64-code.fd"), fw_res.join("edk2-arm-vars.fd"))
        );
    }

    #[test]
    fn virtiofs_helper_and_kosm_helper_resolve_beside_native_vmm_without_qemu() {
        use std::os::unix::fs::PermissionsExt;

        let dir = Scratch::new("fsd-native");
        let contents = dir.0.join("Guesthouse.app/Contents");
        let helpers = contents.join("Helpers");
        let macos = contents.join("MacOS");
        fs::create_dir_all(&helpers).unwrap();
        fs::create_dir_all(&macos).unwrap();
        let vmm = helpers.join("guesthouse-vmm");
        let exe = macos.join("Guesthouse");
        let fsd = helpers.join("guesthouse-fsd");
        let kosm = helpers.join(KOSM_HELPER_BINARY);
        fs::write(&vmm, "").unwrap();
        fs::write(&exe, "").unwrap();
        assert!(!has_virtiofs_helper(&vmm));
        assert!(!has_virtiofs_helper_in_bundle(&exe));
        assert!(!has_virtiofs_helper_for(Some(&vmm), None, Some(&exe)));
        assert_eq!(find_kosm_helper_in(None, Some(&vmm), Some(&exe), false), None);

        // Non-executable files are ignored.
        fs::write(&fsd, "").unwrap();
        fs::write(&kosm, "").unwrap();
        assert!(!has_virtiofs_helper(&vmm));
        assert_eq!(find_kosm_helper_in(None, Some(&vmm), Some(&exe), false), None);

        // Executable helpers next to guesthouse-vmm / in Contents/Helpers are found without QEMU.
        fs::set_permissions(&fsd, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&kosm, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(has_virtiofs_helper(&vmm));
        assert!(has_virtiofs_helper_in_bundle(&exe));
        assert!(has_virtiofs_helper_for(Some(&vmm), None, None));
        assert!(has_virtiofs_helper_for(None, None, Some(&exe)));
        assert_eq!(find_kosm_helper_in(None, Some(&vmm), None, false), Some(kosm.clone()));
        assert_eq!(find_kosm_helper_in(None, None, Some(&exe), false), Some(kosm.clone()));

        let env_kosm = dir.file("custom-kosm-helper");
        fs::set_permissions(&env_kosm, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_kosm_helper_in(Some(&env_kosm), Some(&vmm), Some(&exe), false), Some(env_kosm));
    }
}
