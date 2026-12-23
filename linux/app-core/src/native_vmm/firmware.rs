// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The files the guest's firmware starts from, and its TPM.

use super::*;

pub(super) fn resolve_fw_cfg_file(path: &Path) -> Result<PathBuf> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return fs::canonicalize(path).map_err(|err| {
            Failure(format!(
                "Native guesthouse-vmm could not resolve fw_cfg file '{}': {err}",
                path.display()
            ))
        });
    }
    Ok(path.to_path_buf())
}

/// Validates that a UEFI firmware path is raw (never `.qcow2`) and canonicalizes existing paths
/// (including distro OVMF symlinks) so `guesthouse-vmm`'s `O_NOFOLLOW` open succeeds.
///
/// For read-only `--code` (`allow_sibling_fd = true`), if a `.qcow2` path has an adjacent raw
/// `.fd` sibling that exists and is verified non-qcow2, that sibling is selected and canonicalized.
pub(crate) fn resolve_native_firmware_path(
    path: &Path,
    role: &str,
    allow_sibling_fd: bool,
) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Ok(PathBuf::new());
    }

    let mut candidate = path.to_path_buf();
    if is_qcow2_extension(&candidate) {
        if allow_sibling_fd {
            let sibling = candidate.with_extension("fd");
            if sibling.exists() && !looks_like_qcow2(&sibling) {
                candidate = sibling;
            } else {
                return Err(Failure(format!(
                    "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' is .qcow2 and no raw .fd sibling exists beside it. \
                     Install raw OVMF .fd firmware or use the QEMU backend.",
                    path.display()
                )));
            }
        } else {
            return Err(Failure(format!(
                "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' is .qcow2. \
                 Use the QEMU backend for this machine.",
                path.display()
            )));
        }
    }

    if looks_like_qcow2(&candidate) {
        return Err(Failure(format!(
            "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' has a QCOW2 header (QFI\\xfb). \
             Use the QEMU backend for this machine.",
            candidate.display()
        )));
    }

    // Canonicalize existing files and symlinks so distro OVMF symlinks never trip `O_NOFOLLOW`.
    if fs::symlink_metadata(&candidate).is_ok() {
        let canonical = fs::canonicalize(&candidate).map_err(|err| {
            Failure(format!(
                "Native guesthouse-vmm could not resolve {role} '{}': {err}",
                candidate.display()
            ))
        })?;
        if is_qcow2_extension(&canonical) || looks_like_qcow2(&canonical) {
            return Err(Failure(format!(
                "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' resolves to QCOW2 file '{}'. \
                 Use raw .fd firmware or the QEMU backend.",
                path.display(),
                canonical.display()
            )));
        }
        return Ok(canonical);
    }

    Ok(candidate)
}

/// Validates both firmware code and vars paths for `plan` (no-op for direct Linux kernel boots).
pub(crate) fn validate_and_resolve_firmware(plan: &VmPlan) -> Result<Option<(PathBuf, Option<PathBuf>)>> {
    if matches!(plan.boot, Boot::UbuntuInstall(_)) {
        return Ok(None);
    }
    let raw_code = if plan.tpm.is_some() { &plan.firmware.code_secure } else { &plan.firmware.code };
    let code = resolve_native_firmware_path(raw_code, "UEFI firmware code", true)?;
    let vars = if plan.vars.is_empty() {
        None
    } else {
        Some(resolve_native_firmware_path(Path::new(&plan.vars), "UEFI NVRAM vars", false)?)
    };
    Ok(Some((code, vars)))
}

pub(super) fn build_native_tpm(
    plan: &VmPlan,
    binaries: &NativeVmmBinaries,
    require_sandbox: bool,
) -> Result<Option<NativeTpmSpec>> {
    let Some(state_dir) = plan.tpm.as_ref() else {
        return Ok(None);
    };
    let run_dir = &plan.run_folder;
    let tpm_dir = run_dir.join(TPM_SUBDIR);
    let socket = tpm_dir.join(TPM_SOCKET);
    let swtpm_log = tpm_dir.join(SWTPM_LOG);
    let log_file = run_dir.join(KOSM_SWTPM_LOG);

    // Run `swtpm` foreground (without `--daemon`) with its control socket and internal log inside
    // `<run>/tpm/` so directory-scoped Landlock `Grant::Own` never reaches sibling VMM sockets.
    let raw_swtpm_args = vec![
        "socket".to_owned(),
        "--tpm2".to_owned(),
        "--tpmstate".to_owned(),
        format!("dir={}", state_dir.display()),
        "--ctrl".to_owned(),
        format!("type=unixio,path={}", socket.display()),
        "--terminate".to_owned(),
        "--log".to_owned(),
        format!("file={}", swtpm_log.display()),
    ];
    let swtpm_bin = program_on_path(SWTPM_BINARY).unwrap_or_else(|| PathBuf::from(SWTPM_BINARY));

    if require_sandbox {
        if let Some(helper_bin) = binaries.kosm_helper.as_deref() {
            let mut args = vec![
                "swtpm-jail".to_owned(),
                "--detached".to_owned(),
                "--bin".to_owned(),
                swtpm_bin.display().to_string(),
                "--state-dir".to_owned(),
                state_dir.display().to_string(),
                "--sock".to_owned(),
                socket.display().to_string(),
                "--log".to_owned(),
                swtpm_log.display().to_string(),
                "--".to_owned(),
            ];
            args.extend(raw_swtpm_args);
            return Ok(Some(NativeTpmSpec {
                program: helper_bin.to_path_buf(),
                args,
                state_dir: state_dir.clone(),
                socket,
                swtpm_log,
                log_file,
                jailed: true,
            }));
        }
        if plan.jail.is_some()
            && let Some(command) = plan.swtpm_command()
            && let Some((program, rest)) = command.split_first()
            && let Some(sep) = rest.iter().position(|arg| arg == "--")
        {
            let run_str = run_dir.display().to_string();
            let tpm_dir_str = tpm_dir.display().to_string();
            let mut args: Vec<String> = rest[..=sep]
                .iter()
                .map(|arg| if arg == &run_str { tpm_dir_str.clone() } else { arg.clone() })
                .collect();
            args.push(rest.get(sep + 1).cloned().unwrap_or_else(|| swtpm_bin.display().to_string()));
            args.extend(raw_swtpm_args);
            return Ok(Some(NativeTpmSpec {
                program: PathBuf::from(program),
                args,
                state_dir: state_dir.clone(),
                socket,
                swtpm_log,
                log_file,
                jailed: true,
            }));
        }
        return Err(Failure::new(
            "Native guesthouse-vmm requires guesthouse-kosm-helper (swtpm-jail) or guesthouse-jail to confine swtpm; \
             refusing to start an unjailed TPM unless Start without a jail is enabled.",
        ));
    }

    Ok(Some(NativeTpmSpec {
        program: swtpm_bin,
        args: raw_swtpm_args,
        state_dir: state_dir.clone(),
        socket,
        swtpm_log,
        log_file,
        jailed: false,
    }))
}
