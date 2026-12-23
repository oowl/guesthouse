// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Discovery of the native `guesthouse-vmm` executable and companion `guesthouse-fsd` helper.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Environment variable specifying an explicit `guesthouse-vmm` binary path.
pub const VMM_BIN_ENV: &str = "GUESTHOUSE_VMM_BIN";
/// Executable filename of the native Apple Silicon VMM.
pub const NATIVE_VMM_BINARY: &str = "guesthouse-vmm";
/// Standard macOS app-bundle helper path for `guesthouse-vmm`.
const BUNDLED_NATIVE_VMM: &str = "/Applications/Guesthouse.app/Contents/Helpers/guesthouse-vmm";
/// Companion VirtIO-FS / Kosm-FS helper executable name.
const FSD_BINARY: &str = "guesthouse-fsd";

/// Pure testable native `guesthouse-vmm` binary lookup.
///
/// Search order:
/// 1. Explicit `env_bin` (`GUESTHOUSE_VMM_BIN`).
/// 2. Sibling `guesthouse-vmm` next to `qemu` (and its canonical path).
/// 3. `Contents/Helpers/guesthouse-vmm` in the app bundle `current_exe` belongs to.
/// 4. `/Applications/Guesthouse.app/Contents/Helpers/guesthouse-vmm` when `allow_app_bundle` is set.
pub fn find_native_vmm_binary_in(
    env_bin: Option<&Path>,
    qemu: Option<&Path>,
    current_exe: Option<&Path>,
    allow_app_bundle: bool,
) -> Option<PathBuf> {
    if let Some(path) = env_bin.filter(|p| !p.as_os_str().is_empty() && is_executable_file(p)) {
        return Some(path.to_path_buf());
    }
    if let Some(q) = qemu {
        let direct = q.with_file_name(NATIVE_VMM_BINARY);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        if let Ok(canon) = q.canonicalize() {
            let sibling = canon.with_file_name(NATIVE_VMM_BINARY);
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
    }
    if let Some(helpers) = current_exe.and_then(crate::tools::helpers_beside) {
        let candidate = helpers.join(NATIVE_VMM_BINARY);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    if allow_app_bundle {
        let bundled = PathBuf::from(BUNDLED_NATIVE_VMM);
        if is_executable_file(&bundled) {
            return Some(bundled);
        }
    }
    None
}

/// Locates the native `guesthouse-vmm` binary on this Mac:
/// checks `GUESTHOUSE_VMM_BIN` first, then sibling `guesthouse-vmm` next to `GUESTHOUSE_QEMU`
/// (`qemu-system-aarch64`), then the app bundle's `Contents/Helpers/guesthouse-vmm`.
pub fn find_native_vmm_binary() -> Option<PathBuf> {
    let qemu = crate::environment::development("GUESTHOUSE_QEMU")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    find_native_vmm_binary_for(qemu.as_deref(), false)
}

/// Locates `guesthouse-vmm` for a launch given an optional sibling path and code-signing status.
///
/// Signed builds ignore `GUESTHOUSE_VMM_BIN` and only accept a sibling inside their own bundle.
pub fn find_native_vmm_binary_for(qemu: Option<&Path>, signed: bool) -> Option<PathBuf> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).ok();
    if signed {
        return find_native_vmm_binary_in(None, qemu, exe.as_deref(), false);
    }
    let env_bin = crate::environment::development(VMM_BIN_ENV).filter(|v| !v.is_empty()).map(PathBuf::from);
    // Only fall back to /Applications/Guesthouse.app when no explicit bundle path was given.
    let allow_app_bundle = qemu.is_none() && !crate::environment::isolated();
    find_native_vmm_binary_in(env_bin.as_deref(), qemu, exe.as_deref(), allow_app_bundle)
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
}

/// Finds a sibling executable `guesthouse-fsd` beside `vmm_bin` (or fallback `qemu`).
pub fn find_fsd_binary(vmm_bin: &Path, qemu: Option<&Path>) -> Option<PathBuf> {
    for base in std::iter::once(vmm_bin).chain(qemu) {
        let direct = base.with_file_name(FSD_BINARY);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        if let Ok(canon) = base.canonicalize() {
            let sibling = canon.with_file_name(FSD_BINARY);
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
    }
    None
}
