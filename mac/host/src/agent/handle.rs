// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Request dispatch for `Agent::handle`.

use super::install::{Sizes, Tools};
use super::{Agent, StartAgain, StartAsk};
use crate::protocol::{self, Op, Response};
use crate::tools::requested;
use guesthouse_remote_view_core::pairing::Event as PairEvent;
use std::path::PathBuf;

impl Agent {
    /// Snapshots, simulated sleep and disc changes can wait for QEMU before answering.
    pub fn handle(&self, line: &str) -> String {
        let request = match protocol::parse_request(line) {
            Ok(request) => request,
            Err((id, why)) => return Response::error(id, why).to_line(),
        };
        let id = request.id;
        let signed = self.shared.config.signed;
        let result = match request.op {
            Op::List => {
                let mut response = Response::ok(id);
                response.machines = Some(self.list());
                response.shares = Some(self.shares());
                response.installs = Some(self.installs());
                response.agent = self.shared.build.get().cloned();
                return response.to_line();
            }
            Op::Start { machine, qemu, rmhost, pvg_host, scale, refresh_hz, share_program } => self
                .start(
                    &machine,
                    requested(signed, qemu.as_deref()),
                    requested(signed, rmhost.as_deref()),
                    requested(signed, pvg_host.as_deref()),
                    StartAsk {
                        scale,
                        refresh_hz,
                        share_program: requested(signed, share_program.as_deref()),
                        ..StartAsk::default()
                    },
                )
                .map_err(String::from),
            Op::Share { machine, on, pairing, pairing_seconds, rmhost } => self.share(
                &machine,
                on,
                pairing.then(|| pairing_seconds.unwrap_or(crate::remote::PAIRING_SECONDS)),
                requested(signed, rmhost.as_deref()),
            ),
            Op::Disc { machine, path, force } => self.change_disc(&machine, path.as_deref(), force),
            Op::Close { machine, shutdown_by_default } => self.close_machine(&machine, shutdown_by_default),
            Op::Shutdown { machine } => self.shut_down(&machine, None),
            Op::SyncClock { machine } => {
                self.sync_clock(Some(&machine));
                Ok(())
            }
            Op::ForceOff { machine } => self.force_off(&machine),
            Op::Restart { machine, qemu, rmhost, pvg_host, scale, refresh_hz, share_program } => {
                let again = StartAgain {
                    qemu: requested(signed, qemu),
                    rmhost: requested(signed, rmhost),
                    pvg_host: requested(signed, pvg_host),
                    scale,
                    refresh_hz,
                    share_program: requested(signed, share_program),
                };
                self.shut_down(&machine, Some(again))
            }
            Op::Reset { machine } => self.reset(&machine),
            Op::Pause { machine } => self.pause(&machine),
            Op::Continue { machine } => self.resume(&machine, None),
            Op::DebugPower { event } => self.debug_power(&event),
            Op::DebugPressure { level } => self.debug_pressure(&level),
            Op::TrimCaches { machine, level, force, compact } => {
                match self.trim_caches_request(&machine, &level, force, compact) {
                    Ok(report) => {
                        let mut response = Response::ok(id);
                        response.trim = Some(report);
                        return response.to_line();
                    }
                    Err(why) => Err(why),
                }
            }
            Op::Snapshot { machine, name } => match self.snapshot(&machine, &name) {
                Ok(taken) => {
                    let mut response = Response::ok(id);
                    response.snapshot = Some(taken);
                    return response.to_line();
                }
                Err(why) => Err(why),
            },
            Op::Install {
                name,
                guest,
                file,
                windows_express,
                keep_windows_auto_logon,
                windows_sha256,
                qemu,
                pvg_host,
                driver_dir,
                cores,
                memory_mb,
                disk_gb,
                desktop,
                account,
                keychain_id,
                password,
                remote_desktop,
                ssh,
                disk_folder,
                lean,
            } => match self.install_start(
                &name,
                &guest,
                file,
                Tools {
                    windows_express,
                    keep_windows_auto_logon,
                    windows_sha256,
                    qemu: requested(signed, qemu),
                    pvg_host: requested(signed, pvg_host),
                    driver_dir: requested(signed, driver_dir).map(PathBuf::from),
                    account,
                    keychain_id,
                    password,
                    desktop,
                    remote_access: crate::install::remote_access::RemoteAccess {
                        remote_desktop: remote_desktop.unwrap_or(false),
                        ssh: ssh.unwrap_or(false),
                    },
                    disk_folder: disk_folder.as_deref().filter(|s| !s.trim().is_empty()).map(PathBuf::from),
                    lean: lean.unwrap_or(false),
                    sizes: Sizes { cores, memory_mb, disk_gb },
                },
            ) {
                Ok(machine) => {
                    let mut response = Response::ok(id);
                    response.machine = Some(machine);
                    return response.to_line();
                }
                Err(why) => Err(why),
            },
            Op::InstallChoose { machine, choice, path, password } => {
                self.install_choose(&machine, &choice, path, password)
            }
            Op::InstallStatus { machine } => {
                let mut response = Response::ok(id);
                response.installs =
                    Some(self.installs().into_iter().filter(|i| i.machine == machine).collect());
                return response.to_line();
            }
            Op::InstallCancel { machine } => self.install_cancel(&machine),
            Op::StartOver {
                machine,
                keep_windows_auto_logon,
                guest,
                file,
                qemu,
                pvg_host,
                driver_dir,
                cores,
                memory_mb,
                disk_gb,
                desktop,
                account,
                password,
                remote_desktop,
                ssh,
                lean,
            } => self.start_over(
                &machine,
                guest.as_deref(),
                file,
                Tools {
                    qemu: requested(signed, qemu),
                    pvg_host: requested(signed, pvg_host),
                    driver_dir: requested(signed, driver_dir).map(PathBuf::from),
                    account,
                    password,
                    desktop,
                    remote_access: crate::install::remote_access::RemoteAccess {
                        remote_desktop: remote_desktop.unwrap_or(false),
                        ssh: ssh.unwrap_or(false),
                    },
                    disk_folder: None,
                    windows_express: false,
                    keep_windows_auto_logon,
                    windows_sha256: None,
                    keychain_id: None,
                    lean: lean.unwrap_or(false),
                    sizes: Sizes { cores, memory_mb, disk_gb },
                },
            ),
            Op::PairClose { machine } => self.pair_event(&machine, PairEvent::Stop),
            Op::PairAccept { machine } => self.pair_event(&machine, PairEvent::Accept),
            Op::PairDecline { machine } => self.pair_event(&machine, PairEvent::Decline),
            Op::DeviceAllow { machine, fingerprint, what, on } => {
                self.device_command(&machine, |policy| policy.device_allow(&fingerprint, &what, on))
            }
            Op::DeviceRevoke { machine, fingerprint } => {
                self.device_command(&machine, |policy| policy.device_revoke(&fingerprint))
            }
            Op::DeviceDrop { machine } => {
                self.device_command(&machine, |_| Ok(guesthouse_remote_view_core::ctl::device_drop()))
            }
        };
        match result {
            Ok(()) => Response::ok(id),
            Err(why) => Response::error(id, why),
        }
        .to_line()
    }
}
