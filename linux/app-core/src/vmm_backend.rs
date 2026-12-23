//! Selection and binary discovery for the VM hypervisor backend (`qemu` vs native `guesthouse-vmm`).
//!
//! Existing `machine.json` files omit `vmm_backend` and default to [`VmmBackend::Qemu`].
//! [`VmmBackend::Auto`] means QEMU. Users and tests opt into `guesthouse-vmm` explicitly
//! via `machine.vmm_backend = VmmBackend::Native` or `GUESTHOUSE_VMM_BACKEND=native`.

use crate::failure::{Failure, Result};
use crate::machine::Machine;
use crate::paths::Paths;
use rustix::fs::{Access, access};
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Environment variable overriding a machine's configured VMM backend (`qemu`, `native`, or `auto`).
pub const VMM_BACKEND_ENV: &str = "GUESTHOUSE_VMM_BACKEND";
/// Environment variable overriding the `guesthouse-vmm` executable path.
pub const VMM_BIN_ENV: &str = "GUESTHOUSE_VMM_BIN";
/// Environment variable overriding the `guesthouse-kosm-helper` executable path.
pub const KOSM_HELPER_BIN_ENV: &str = "GUESTHOUSE_KOSM_HELPER_BIN";
/// Environment variable overriding the `guesthouse-nvfwd-worker` executable path.
pub const NVFWD_WORKER_BIN_ENV: &str = "GUESTHOUSE_NVFWD_WORKER_BIN";
/// Environment variable overriding the `guesthouse-virgl-worker` executable path.
pub const VIRGL_WORKER_BIN_ENV: &str = "GUESTHOUSE_VIRGL_WORKER_BIN";
/// Filename of the native Linux KVM VMM binary.
pub const NATIVE_VMM_BINARY: &str = "guesthouse-vmm";
/// Filename of the companion out-of-process Kosm-Bus helper binary.
pub const KOSM_HELPER_BINARY: &str = "guesthouse-kosm-helper";
/// Filename of the companion out-of-process NVIDIA forwarding worker binary.
pub const NVFWD_WORKER_BINARY: &str = "guesthouse-nvfwd-worker";
/// Filename of the companion out-of-process VirtIO-GPU virgl/venus worker binary.
pub const VIRGL_WORKER_BINARY: &str = "guesthouse-virgl-worker";

/// Which hypervisor backend runs a machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VmmBackend {
    #[default]
    Qemu,
    Native,
    Auto,
}

impl VmmBackend {
    /// Whether this is the default (`qemu`), omitted when serializing `machine.json`.
    pub fn is_default(&self) -> bool {
        *self == Self::Qemu
    }

    /// Parses a backend token (`"qemu"`, `"native"`, `"guesthouse-vmm"`, or `"auto"`),
    /// case-insensitively with surrounding whitespace ignored.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "qemu" => Some(Self::Qemu),
            "native" | "guesthouse-vmm" => Some(Self::Native),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// Reads [`VMM_BACKEND_ENV`] from the current process environment, returning `None` if unset,
    /// empty, or unrecognized.
    pub fn from_env() -> Option<Self> {
        let value = env::var(VMM_BACKEND_ENV).ok()?;
        Self::parse(&value)
    }

    /// Whether a start of a machine with this setting runs `guesthouse-vmm` and not QEMU.
    pub fn starts_native(machine_setting: Self) -> bool {
        Self::from_env().unwrap_or(machine_setting) == Self::Native
    }

    /// Canonical lowercase name matching `machine.json` and [`VMM_BACKEND_ENV`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qemu => "qemu",
            Self::Native => "native",
            Self::Auto => "auto",
        }
    }

    /// Resolves the concrete backend ([`Self::Qemu`] or [`Self::Native`]) to launch.
    ///
    /// Precedence: `env_override` overrides `machine_setting`.
    /// - `Qemu` always selects QEMU.
    /// - `Native` always selects `guesthouse-vmm`, returning a clear [`Failure`] if the binary is
    ///   not available (`!native_available`).
    /// - `Auto` selects QEMU, also where the native backend is there.
    pub fn resolve(
        machine_setting: Self,
        env_override: Option<Self>,
        native_available: bool,
    ) -> Result<Self> {
        match env_override.unwrap_or(machine_setting) {
            Self::Qemu => Ok(Self::Qemu),
            Self::Native => {
                if native_available {
                    Ok(Self::Native)
                } else {
                    Err(Failure::new(
                        "The native guesthouse-vmm backend was requested, but the guesthouse-vmm binary was not found.",
                    ))
                }
            }
            Self::Auto => Ok(Self::Qemu),
        }
    }
}

/// Whether a start of this machine goes to the native backend, whose program may still be missing.
pub fn runs_native(machine: &Machine) -> bool {
    VmmBackend::from_env().unwrap_or(machine.vmm_backend) == VmmBackend::Native
}

/// Discovered executables required to run a native `guesthouse-vmm` VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeVmmBinaries {
    pub vmm: PathBuf,
    pub kosm_helper: Option<PathBuf>,
    pub nvfwd_worker: Option<PathBuf>,
    pub virgl_worker: Option<PathBuf>,
}

/// Discovers `guesthouse-vmm` and optional companion workers (`guesthouse-kosm-helper`,
/// `guesthouse-nvfwd-worker`, `guesthouse-virgl-worker`) from environment overrides, bundled app
/// directories (`paths.binaries`, `paths.program`, `paths.program/bin`), and siblings of
/// `current_exe()`.
pub fn find_native_vmm_binaries(paths: &Paths) -> Option<NativeVmmBinaries> {
    let env_path = |key: &str| env::var_os(key).filter(|value| !value.is_empty()).map(PathBuf::from);
    let vmm_env = env_path(VMM_BIN_ENV);
    let helper_env = env_path(KOSM_HELPER_BIN_ENV);
    let nvfwd_env = env_path(NVFWD_WORKER_BIN_ENV);
    let virgl_env = env_path(VIRGL_WORKER_BIN_ENV);
    let current_exe = env::current_exe().ok();
    let program_bin = paths.program.join("bin");
    let extra_dirs = [paths.binaries.as_path(), paths.program.as_path(), program_bin.as_path()];
    find_native_vmm_binaries_with_workers(
        vmm_env.as_deref(),
        helper_env.as_deref(),
        nvfwd_env.as_deref(),
        virgl_env.as_deref(),
        current_exe.as_deref(),
        &extra_dirs,
    )
}

/// Pure, testable binary discovery without reading process environment variables or `current_exe()`.
///
/// Search order for `guesthouse-vmm`:
/// 1. Explicit `vmm_env` (`GUESTHOUSE_VMM_BIN`).
/// 2. `extra_dirs` (bundled `binaries`, `program`, and `program/bin` directories).
/// 3. Sibling to `current_exe` (and parent directory when `current_exe` is under Cargo's `deps/`).
///
/// Search order for each companion binary (`guesthouse-kosm-helper`, `guesthouse-nvfwd-worker`,
/// `guesthouse-virgl-worker`):
/// 1. Explicit environment override (`GUESTHOUSE_*_BIN`).
/// 2. Sibling next to the discovered `vmm` binary (and its canonicalized target).
/// 3. `extra_dirs` and `current_exe` sibling directories.
pub fn find_native_vmm_binaries_in(
    vmm_env: Option<&Path>,
    helper_env: Option<&Path>,
    current_exe: Option<&Path>,
    extra_dirs: &[&Path],
) -> Option<NativeVmmBinaries> {
    find_native_vmm_binaries_with_workers(vmm_env, helper_env, None, None, current_exe, extra_dirs)
}

/// Pure, testable binary discovery supporting explicit overrides for all companion workers
/// (`guesthouse-kosm-helper`, `guesthouse-nvfwd-worker`, and `guesthouse-virgl-worker`).
pub fn find_native_vmm_binaries_with_workers(
    vmm_env: Option<&Path>,
    helper_env: Option<&Path>,
    nvfwd_env: Option<&Path>,
    virgl_env: Option<&Path>,
    current_exe: Option<&Path>,
    extra_dirs: &[&Path],
) -> Option<NativeVmmBinaries> {
    let exe_dirs = exe_search_dirs(current_exe);
    let vmm = find_binary(vmm_env, NATIVE_VMM_BINARY, extra_dirs, &exe_dirs)?;
    let kosm_helper = find_companion_binary(helper_env, KOSM_HELPER_BINARY, &vmm, extra_dirs, &exe_dirs);
    let nvfwd_worker = find_companion_binary(nvfwd_env, NVFWD_WORKER_BINARY, &vmm, extra_dirs, &exe_dirs);
    let virgl_worker = find_companion_binary(virgl_env, VIRGL_WORKER_BINARY, &vmm, extra_dirs, &exe_dirs);
    Some(NativeVmmBinaries { vmm, kosm_helper, nvfwd_worker, virgl_worker })
}

fn find_binary(
    explicit: Option<&Path>,
    name: &str,
    extra_dirs: &[&Path],
    exe_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|p| !p.as_os_str().is_empty())
        && is_executable_file(path)
    {
        return Some(path.to_path_buf());
    }
    for dir in extra_dirs {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    for dir in exe_dirs {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn find_companion_binary(
    explicit: Option<&Path>,
    name: &str,
    vmm_bin: &Path,
    extra_dirs: &[&Path],
    exe_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|p| !p.as_os_str().is_empty())
        && is_executable_file(path)
    {
        return Some(path.to_path_buf());
    }
    let sibling = vmm_bin.with_file_name(name);
    if is_executable_file(&sibling) {
        return Some(sibling);
    }
    if let Ok(canonical) = vmm_bin.canonicalize() {
        let canon_sibling = canonical.with_file_name(name);
        if is_executable_file(&canon_sibling) {
            return Some(canon_sibling);
        }
    }
    find_binary(None, name, extra_dirs, exe_dirs)
}

fn exe_search_dirs(current_exe: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Some(exe) = current_exe else { return dirs };
    let Some(parent) = exe.parent() else { return dirs };
    dirs.push(parent.to_path_buf());
    if parent.file_name() == Some(OsStr::new("deps"))
        && let Some(target_dir) = parent.parent()
    {
        dirs.push(target_dir.to_path_buf());
    }
    dirs
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    access(path, Access::EXEC_OK).is_ok() && path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    #[test]
    fn vmm_backend_serde_roundtrip_and_default_omission() {
        assert_eq!(VmmBackend::default(), VmmBackend::Qemu);
        assert!(VmmBackend::Qemu.is_default());
        assert!(!VmmBackend::Native.is_default());
        assert!(!VmmBackend::Auto.is_default());

        for (backend, expected_json) in [
            (VmmBackend::Qemu, "\"qemu\""),
            (VmmBackend::Native, "\"native\""),
            (VmmBackend::Auto, "\"auto\""),
        ] {
            let text = serde_json::to_string(&backend).unwrap();
            assert_eq!(text, expected_json);
            assert_eq!(serde_json::from_str::<VmmBackend>(&text).unwrap(), backend);
        }

        // Default `Machine` omits `vmm_backend` for backwards compatibility with older builds.
        let default_machine = Machine::new("vm", "VM", "/d", "/v");
        let default_json = serde_json::to_string(&default_machine).unwrap();
        assert!(!default_json.contains("vmm_backend"), "{default_json}");
        let parsed_default: Machine = serde_json::from_str(&default_json).unwrap();
        assert_eq!(parsed_default.vmm_backend, VmmBackend::Qemu);

        // Explicit `native` and `auto` serialize and deserialize cleanly.
        for backend in [VmmBackend::Native, VmmBackend::Auto] {
            let machine = Machine { vmm_backend: backend, ..Machine::new("vm", "VM", "/d", "/v") };
            let text = serde_json::to_string(&machine).unwrap();
            assert!(text.contains(&format!("\"vmm_backend\":\"{}\"", backend.as_str())), "{text}");
            let parsed: Machine = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed.vmm_backend, backend);
        }

        // Legacy machine JSON without `vmm_backend` deserializes cleanly to `Qemu`.
        let legacy = r#"{"name":"Legacy","disk":"/d","vars":"/v"}"#;
        let parsed_legacy: Machine = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed_legacy.vmm_backend, VmmBackend::Qemu);
    }

    #[test]
    fn vmm_backend_parse_handles_case_whitespace_and_aliases() {
        assert_eq!(VmmBackend::parse("qemu"), Some(VmmBackend::Qemu));
        assert_eq!(VmmBackend::parse(" QEMU "), Some(VmmBackend::Qemu));
        assert_eq!(VmmBackend::parse("native"), Some(VmmBackend::Native));
        assert_eq!(VmmBackend::parse("guesthouse-vmm"), Some(VmmBackend::Native));
        assert_eq!(VmmBackend::parse("Auto"), Some(VmmBackend::Auto));
        assert_eq!(VmmBackend::parse(""), None);
        assert_eq!(VmmBackend::parse("kvm"), None);
    }

    #[test]
    fn resolve_matrix_respects_setting_env_override_and_availability() {
        // `Qemu` always selects QEMU regardless of native availability.
        assert_eq!(VmmBackend::resolve(VmmBackend::Qemu, None, false), Ok(VmmBackend::Qemu));
        assert_eq!(VmmBackend::resolve(VmmBackend::Qemu, None, true), Ok(VmmBackend::Qemu));

        // `Native` requires binary availability and returns a clear Failure when absent.
        assert_eq!(VmmBackend::resolve(VmmBackend::Native, None, true), Ok(VmmBackend::Native));
        let err = VmmBackend::resolve(VmmBackend::Native, None, false).unwrap_err();
        assert!(err.0.contains("guesthouse-vmm"), "{err}");

        // `Auto` selects QEMU even when native is available.
        assert_eq!(VmmBackend::resolve(VmmBackend::Auto, None, false), Ok(VmmBackend::Qemu));
        assert_eq!(VmmBackend::resolve(VmmBackend::Auto, None, true), Ok(VmmBackend::Qemu));

        // Env override always wins over machine setting.
        assert_eq!(
            VmmBackend::resolve(VmmBackend::Qemu, Some(VmmBackend::Native), true),
            Ok(VmmBackend::Native)
        );
        assert!(VmmBackend::resolve(VmmBackend::Qemu, Some(VmmBackend::Native), false).is_err());
        assert_eq!(
            VmmBackend::resolve(VmmBackend::Native, Some(VmmBackend::Qemu), true),
            Ok(VmmBackend::Qemu)
        );
        assert_eq!(
            VmmBackend::resolve(VmmBackend::Native, Some(VmmBackend::Auto), true),
            Ok(VmmBackend::Qemu)
        );
    }

    #[test]
    fn binary_discovery_honors_env_override_bundled_dirs_and_current_exe_siblings() {
        let scratch = Scratch::new();
        let bundled = scratch.path("bundled");
        let target_dir = scratch.path("target/debug");
        let deps_exe = scratch.path("target/debug/deps/test-bin");
        let explicit_dir = scratch.path("override");

        assert_eq!(find_native_vmm_binaries_in(None, None, Some(&deps_exe), &[&bundled]), None);

        // Sibling in target/debug discovered from target/debug/deps/test-bin.
        let target_vmm = scratch.program("target/debug/guesthouse-vmm", "#!/bin/sh\n");
        let target_helper = scratch.program("target/debug/guesthouse-kosm-helper", "#!/bin/sh\n");
        let found = find_native_vmm_binaries_in(None, None, Some(&deps_exe), &[&bundled]).unwrap();
        assert_eq!(
            found,
            NativeVmmBinaries {
                vmm: target_vmm.clone(),
                kosm_helper: Some(target_helper),
                nvfwd_worker: None,
                virgl_worker: None,
            }
        );

        // Bundled directory wins over current_exe sibling.
        let bundled_vmm = scratch.program("bundled/guesthouse-vmm", "#!/bin/sh\n");
        let bundled_helper = scratch.program("bundled/guesthouse-kosm-helper", "#!/bin/sh\n");
        let found = find_native_vmm_binaries_in(None, None, Some(&deps_exe), &[&bundled]).unwrap();
        assert_eq!(
            found,
            NativeVmmBinaries {
                vmm: bundled_vmm,
                kosm_helper: Some(bundled_helper.clone()),
                nvfwd_worker: None,
                virgl_worker: None,
            }
        );

        // Explicit env overrides take top priority.
        let env_vmm = scratch.program("override/custom-vmm", "#!/bin/sh\n");
        let env_helper = scratch.program("override/custom-helper", "#!/bin/sh\n");
        let found = find_native_vmm_binaries_in(
            Some(&env_vmm),
            Some(&env_helper),
            Some(&deps_exe),
            &[&bundled, &target_dir],
        )
        .unwrap();
        assert_eq!(
            found,
            NativeVmmBinaries {
                vmm: env_vmm,
                kosm_helper: Some(env_helper),
                nvfwd_worker: None,
                virgl_worker: None,
            }
        );

        // Non-executable files are ignored.
        let non_exec = scratch.write("override/not-exec", "data");
        let found =
            find_native_vmm_binaries_in(Some(&non_exec), None, Some(&deps_exe), &[&explicit_dir]).unwrap();
        assert_eq!(found.vmm, target_vmm);
        assert_ne!(found.kosm_helper.as_deref(), Some(bundled_helper.as_path()));
    }

    #[test]
    fn gpu_worker_binary_discovery_honors_env_overrides_bundled_dirs_and_siblings() {
        let scratch = Scratch::new();
        let bundled = scratch.path("bundled");
        let deps_exe = scratch.path("target/debug/deps/test-bin");

        // 1. Discovered as siblings to `current_exe` (Cargo `deps/` parent `target/debug`).
        let target_vmm = scratch.program("target/debug/guesthouse-vmm", "#!/bin/sh\n");
        let target_nvfwd = scratch.program("target/debug/guesthouse-nvfwd-worker", "#!/bin/sh\n");
        let target_virgl = scratch.program("target/debug/guesthouse-virgl-worker", "#!/bin/sh\n");

        let found =
            find_native_vmm_binaries_with_workers(None, None, None, None, Some(&deps_exe), &[&bundled])
                .unwrap();
        assert_eq!(found.vmm, target_vmm);
        assert_eq!(found.nvfwd_worker, Some(target_nvfwd.clone()));
        assert_eq!(found.virgl_worker, Some(target_virgl.clone()));

        // 2. Bundled directory wins over `current_exe` sibling.
        let bundled_vmm = scratch.program("bundled/guesthouse-vmm", "#!/bin/sh\n");
        let bundled_nvfwd = scratch.program("bundled/guesthouse-nvfwd-worker", "#!/bin/sh\n");
        let bundled_virgl = scratch.program("bundled/guesthouse-virgl-worker", "#!/bin/sh\n");
        let found =
            find_native_vmm_binaries_with_workers(None, None, None, None, Some(&deps_exe), &[&bundled])
                .unwrap();
        assert_eq!(found.vmm, bundled_vmm);
        assert_eq!(found.nvfwd_worker, Some(bundled_nvfwd.clone()));
        assert_eq!(found.virgl_worker, Some(bundled_virgl.clone()));

        // 3. Explicit env overrides (`GUESTHOUSE_NVFWD_WORKER_BIN` / `GUESTHOUSE_VIRGL_WORKER_BIN`) win.
        let env_nvfwd = scratch.program("override/custom-nvfwd", "#!/bin/sh\n");
        let env_virgl = scratch.program("override/custom-virgl", "#!/bin/sh\n");
        let found = find_native_vmm_binaries_with_workers(
            None,
            None,
            Some(&env_nvfwd),
            Some(&env_virgl),
            Some(&deps_exe),
            &[&bundled],
        )
        .unwrap();
        assert_eq!(found.nvfwd_worker, Some(env_nvfwd));
        assert_eq!(found.virgl_worker, Some(env_virgl));

        // 4. Non-executable env overrides are ignored and fall back to valid executables.
        let bad_nvfwd = scratch.write("override/not-exec-nvfwd", "nope");
        let bad_virgl = scratch.write("override/not-exec-virgl", "nope");
        let found = find_native_vmm_binaries_with_workers(
            None,
            None,
            Some(&bad_nvfwd),
            Some(&bad_virgl),
            Some(&deps_exe),
            &[&bundled],
        )
        .unwrap();
        assert_eq!(found.nvfwd_worker, Some(bundled_nvfwd));
        assert_eq!(found.virgl_worker, Some(bundled_virgl));

        // 5. Custom VMM binary without sibling GPU workers still finds workers in bundled/target dirs.
        let custom_vmm = scratch.program("override/custom-vmm", "#!/bin/sh\n");
        let found =
            find_native_vmm_binaries_with_workers(Some(&custom_vmm), None, None, None, Some(&deps_exe), &[])
                .unwrap();
        assert_eq!(found.vmm, custom_vmm);
        assert_eq!(found.nvfwd_worker, Some(target_nvfwd));
        assert_eq!(found.virgl_worker, Some(target_virgl));
    }
}
