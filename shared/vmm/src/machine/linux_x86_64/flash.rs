// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The firmware and the files it is given.

use super::*;

/// Loaded x86_64 OVMF CFI flash banks (`pflash0` read-only code + optional `pflash1` NVRAM vars).
pub(crate) struct OvmfFlashImages {
    pub(crate) code_flash: X86PFlash,
    pub(crate) code_base: u64,
    pub(crate) vars: Option<(u64, u64, Arc<X86PFlash>)>,
}

pub(crate) fn load_ovmf_flash(
    code_path: &Path,
    vars_path: &Path,
    smm_enabled: bool,
) -> Result<OvmfFlashImages, String> {
    let page = host_page_size() as u64;
    let code_meta =
        fs::symlink_metadata(code_path).map_err(|e| format!("stat --code {}: {e}", code_path.display()))?;
    if code_meta.file_type().is_symlink() {
        return Err(format!(
            "--code {} must not be a symlink (resolve the target path first)",
            code_path.display()
        ));
    }
    if !code_meta.file_type().is_file() {
        return Err(format!("--code {} must be a regular file", code_path.display()));
    }
    let code_size = code_meta.len();
    if code_size == 0 || code_size > MAX_OVMF_FLASH_BYTES {
        return Err(format!(
            "--code {} size {code_size} must be in 1..={MAX_OVMF_FLASH_BYTES}",
            code_path.display()
        ));
    }
    if !code_size.is_multiple_of(4096) || !code_size.is_multiple_of(page) {
        return Err(format!(
            "--code {} size 0x{code_size:x} must be aligned to 4 KiB and {page}",
            code_path.display()
        ));
    }
    let code_flash =
        X86PFlash::open_rom(code_path).map_err(|e| format!("open --code {}: {e}", code_path.display()))?;
    let actual_code_size = code_flash.size();
    if actual_code_size != code_size {
        return Err(format!(
            "--code {} size changed during load ({code_size} -> {actual_code_size})",
            code_path.display()
        ));
    }
    if vars_path.as_os_str().is_empty() {
        let code_base = X86_HIGH_RAM_BASE
            .checked_sub(actual_code_size)
            .filter(|&b| b >= X86_LAPIC_BASE + 4096)
            .ok_or_else(|| "OVMF code image overlaps Q35 chipset".to_string())?;
        return Ok(OvmfFlashImages { code_flash, code_base, vars: None });
    }
    let vars_meta =
        fs::symlink_metadata(vars_path).map_err(|e| format!("stat --vars {}: {e}", vars_path.display()))?;
    if vars_meta.file_type().is_symlink() {
        return Err(format!("--vars {} must not be a symlink", vars_path.display()));
    }
    if !vars_meta.file_type().is_file() {
        return Err(format!("--vars {} must be a regular file", vars_path.display()));
    }
    let vars_size = vars_meta.len();
    let total = actual_code_size
        .checked_add(vars_size)
        .ok_or_else(|| "OVMF code + vars size overflow".to_string())?;
    if total > MAX_OVMF_FLASH_BYTES {
        return Err(format!("OVMF flash total size {total} bytes exceeds {MAX_OVMF_FLASH_BYTES}-byte limit"));
    }
    let (code_base, vars_base) = ovmf_flash_layout(actual_code_size, vars_size)?;
    let vars_flash = Arc::new(
        X86PFlash::open_nvram(vars_path, smm_enabled)
            .map_err(|e| format!("open --vars {}: {e}", vars_path.display()))?,
    );
    if vars_flash.size() != vars_size {
        return Err(format!(
            "--vars {} size changed during load ({vars_size} -> {})",
            vars_path.display(),
            vars_flash.size()
        ));
    }
    Ok(OvmfFlashImages { code_flash, code_base, vars: Some((vars_base, vars_size, vars_flash)) })
}

pub(super) fn read_fw_cfg_file(path: &Path, name: &str) -> Result<Vec<u8>, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open --fw-cfg-file {name}={}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("stat --fw-cfg-file {name}={}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("--fw-cfg-file {name}={} must be a regular file", path.display()));
    }
    let len_u64 = meta.len();
    if len_u64 > MAX_FW_CFG_FILE_BYTES as u64 {
        return Err(format!(
            "--fw-cfg-file {name}={} size {len_u64} exceeds cap {MAX_FW_CFG_FILE_BYTES}",
            path.display()
        ));
    }
    let mut buf = Vec::with_capacity(len_u64 as usize);
    file.take((MAX_FW_CFG_FILE_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read --fw-cfg-file {name}={}: {e}", path.display()))?;
    if buf.len() > MAX_FW_CFG_FILE_BYTES {
        return Err(format!(
            "--fw-cfg-file {name}={} grew past cap {MAX_FW_CFG_FILE_BYTES} during read",
            path.display()
        ));
    }
    Ok(buf)
}
