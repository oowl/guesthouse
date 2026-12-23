// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Manages the per-VM `swtpm` TPM 2.0 emulator subprocess alongside QEMU or `guesthouse-vmm`,
//! wrapping it inside `guesthouse-kosm-helper swtpm-jail` whenever available (and failing closed
//! in signed builds when `guesthouse-kosm-helper` is absent). It is started before the VMM and
//! must open its control socket first; `--terminate` ends it when the VMM goes, and an end of its
//! own is only collected.

use super::helper::{Ends, Failed, Grace, Helper};
use super::{Agent, id_of};
use crate::launch::Launch;
use crate::security;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const SOCKET_WAIT: Duration = Duration::from_secs(5);
const MISSING_SWTPM_ERR: &str =
    "This machine has vTPM 2.0 enabled, but swtpm was not found (install with: brew install swtpm).";
const MISSING_HELPER_SIGNED_ERR: &str = "This machine has vTPM 2.0 enabled, but guesthouse-kosm-helper was not found; refusing to run swtpm unconfined in a signed build.";

#[derive(Debug, Clone, PartialEq, Eq)]
struct SwtpmCommand {
    program: PathBuf,
    args: Vec<OsString>,
}

/// Plans the `swtpm` command line: wraps `swtpm` inside `guesthouse-kosm-helper swtpm-jail`
/// whenever `kosm_helper_bin` is available, fails closed in signed builds if missing, and falls
/// back to raw `swtpm` only in unsigned dev/test environments without `guesthouse-kosm-helper`.
fn plan_swtpm_launch(
    swtpm_bin: Option<PathBuf>,
    kosm_helper_bin: Option<PathBuf>,
    state_dir: &Path,
    socket: &Path,
    log_path: &Path,
    signed: bool,
) -> Result<SwtpmCommand, String> {
    let swtpm = swtpm_bin.ok_or_else(|| MISSING_SWTPM_ERR.to_owned())?;
    let swtpm_args = security::swtpm_args(state_dir, socket, log_path);
    match kosm_helper_bin {
        Some(helper) => {
            let mut args = Vec::with_capacity(10 + swtpm_args.len());
            args.push(OsString::from("swtpm-jail"));
            args.push(OsString::from("--bin"));
            args.push(swtpm.into_os_string());
            args.push(OsString::from("--state-dir"));
            args.push(state_dir.as_os_str().to_owned());
            args.push(OsString::from("--sock"));
            args.push(socket.as_os_str().to_owned());
            args.push(OsString::from("--log"));
            args.push(log_path.as_os_str().to_owned());
            args.push(OsString::from("--"));
            args.extend(swtpm_args.into_iter().map(OsString::from));
            Ok(SwtpmCommand { program: helper, args })
        }
        None if signed => Err(MISSING_HELPER_SIGNED_ERR.to_owned()),
        None => {
            Ok(SwtpmCommand { program: swtpm, args: swtpm_args.into_iter().map(OsString::from).collect() })
        }
    }
}

/// Validates before launching auxiliary processes that `swtpm` (and in signed builds
/// `guesthouse-kosm-helper` for `swtpm-jail` confinement) is present.
pub(super) fn preflight(vmm_bin: Option<&Path>, signed: bool) -> Result<(), String> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).ok();
    if security::find_swtpm(exe.as_deref(), signed).is_none() {
        return Err(
            "Virtual TPM 2.0 is enabled, but swtpm was not found (install with: brew install swtpm)."
                .to_owned(),
        );
    }
    if signed && crate::tools::find_kosm_helper(vmm_bin, true).is_none() {
        return Err(MISSING_HELPER_SIGNED_ERR.to_owned());
    }
    Ok(())
}

impl Agent {
    /// `swtpm` of the machine with run folder `run_dir`; a start adds its arguments and socket.
    fn swtpm(&self, run_dir: &Path) -> Helper {
        let signed = self.shared.config.signed;
        Helper {
            name: "swtpm",
            machine: id_of(run_dir),
            run_dir: run_dir.to_path_buf(),
            program: Arc::new(move || {
                let exe = std::env::current_exe().and_then(fs::canonicalize).ok();
                security::find_swtpm(exe.as_deref(), signed)
            }),
            args: Vec::new(),
            log: security::TPM_LOG_FILE,
            pid_file: security::TPM_PID_FILE,
            socket: None,
            leaves: vec![run_dir.join(security::TPM_SOCKET)],
            in_run_dir: true,
            // launchd ends what is left in the agent's group when the agent ends, and the machine
            // would run on without its TPM.
            own_group: true,
            grace: Grace::TERM,
            ends: Ends::Collected,
            slot: None,
        }
    }

    /// Starts `swtpm` when `launch.tpm_state` / `launch.tpm_socket` are configured.
    pub(super) fn start_tpm(&self, launch: &Launch, vmm_bin: Option<&Path>) -> Result<(), String> {
        let (Some(state_dir), Some(socket)) = (&launch.tpm_state, &launch.tpm_socket) else {
            return Ok(());
        };
        fs::create_dir_all(state_dir)
            .map_err(|e| format!("Cannot create TPM state folder {}: {e}", state_dir.display()))?;
        let _ = fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700));

        let log_path = launch.run_dir.join(security::TPM_LOG_FILE);
        let signed = self.shared.config.signed;
        let exe = std::env::current_exe().and_then(fs::canonicalize).ok();
        let swtpm_bin = security::find_swtpm(exe.as_deref(), signed);
        let kosm_helper_bin = crate::tools::find_kosm_helper(vmm_bin, signed);
        let planned = plan_swtpm_launch(swtpm_bin, kosm_helper_bin, state_dir, socket, &log_path, signed)?;
        let program = planned.program;
        let swtpm = Helper {
            program: Arc::new(move || Some(program.clone())),
            args: planned.args,
            socket: Some((socket.clone(), SOCKET_WAIT)),
            ..self.swtpm(&launch.run_dir)
        };
        self.start_helper(&swtpm).map(drop).map_err(|failed| match failed {
            Failed::NotFound => MISSING_SWTPM_ERR.to_owned(),
            Failed::Log(path, e) => format!("Cannot create {}: {e}", path.display()),
            Failed::Spawn(path, e) => format!("Cannot start swtpm ({}): {e}", path.display()),
            Failed::Ended(status, None) => format!("swtpm exited early ({status})."),
            Failed::Ended(_, Some(line)) => format!("swtpm failed to start: {line}"),
            Failed::NoSocket => "swtpm did not open its control socket in time.".to_owned(),
        })
    }

    /// Stops any `swtpm` process recorded in `run_dir`.
    pub(super) fn stop_tpm(&self, run_dir: &Path) {
        self.stop_helper(&self.swtpm(run_dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swtpm_is_not_in_the_agents_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Agent::new(crate::agent::pause::tests::config(dir.path().join("Machines")));
        let run_dir = dir.path().join("Run/m");
        fs::create_dir_all(&run_dir).unwrap();
        let swtpm = Helper {
            program: Arc::new(|| Some("/bin/sleep".into())),
            args: vec!["30".into()],
            ..agent.swtpm(&run_dir)
        };
        let pid = agent.start_helper(&swtpm).unwrap().pid;
        // SAFETY: getpgid only looks a process up.
        let group = unsafe { libc::getpgid(pid) };
        agent.stop_tpm(&run_dir);
        assert_eq!(group, pid);
    }

    #[test]
    fn swtpm_jail_argv_assembly_matches_helper_contract_and_signed_fails_closed() {
        let swtpm = PathBuf::from("/opt/homebrew/bin/swtpm");
        let helper = PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers/guesthouse-kosm-helper");
        let state = Path::new("/tmp/vm/tpm");
        let sock = Path::new("/tmp/run/tpm.sock");
        let log = Path::new("/tmp/run/swtpm.log");

        // When guesthouse-kosm-helper is present (both unsigned and signed), wrap swtpm in swtpm-jail.
        for signed in [false, true] {
            let cmd = plan_swtpm_launch(Some(swtpm.clone()), Some(helper.clone()), state, sock, log, signed)
                .expect("swtpm-jail command should assemble cleanly");
            assert_eq!(cmd.program, helper);
            let args: Vec<String> = cmd.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let mut expected = vec![
                "swtpm-jail".to_owned(),
                "--bin".to_owned(),
                swtpm.display().to_string(),
                "--state-dir".to_owned(),
                state.display().to_string(),
                "--sock".to_owned(),
                sock.display().to_string(),
                "--log".to_owned(),
                log.display().to_string(),
                "--".to_owned(),
            ];
            expected.extend(security::swtpm_args(state, sock, log));
            assert_eq!(args, expected);
        }

        // Signed build MUST fail closed when guesthouse-kosm-helper is absent.
        let err = plan_swtpm_launch(Some(swtpm.clone()), None, state, sock, log, true)
            .expect_err("signed build must refuse unconfined swtpm when helper is missing");
        assert!(err.contains("guesthouse-kosm-helper"), "{err}");
        assert!(err.contains("unconfined"), "{err}");

        // Unsigned dev/test build falls back to raw swtpm only when guesthouse-kosm-helper is absent.
        let raw = plan_swtpm_launch(Some(swtpm.clone()), None, state, sock, log, false)
            .expect("unsigned fallback should allow raw swtpm");
        assert_eq!(raw.program, swtpm);
        let raw_args: Vec<String> = raw.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(raw_args, security::swtpm_args(state, sock, log));

        // Missing swtpm always fails cleanly regardless of helper/signing.
        let no_swtpm = plan_swtpm_launch(None, Some(helper), state, sock, log, true)
            .expect_err("missing swtpm must error");
        assert!(no_swtpm.contains("swtpm was not found"), "{no_swtpm}");
    }
}
