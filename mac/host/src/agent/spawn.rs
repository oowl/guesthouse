// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VMM process spawning, startup readiness polling, and child exit watching.

use super::{Agent, PID_FILE, POLL, StartAsk, alpine, ending, kali, kosm_helpers, lock, vdec, webdav};
use crate::launch::{self, Launch};
use crate::process::{self, Pid};
use crate::snapshots::Denied;
use crate::state::{Event, Status};
use crate::store;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::Instant;

impl Agent {
    /// Checks what starting needs, and starts it. The graphics process is started first, and a
    /// thread waits for its socket and then starts native `guesthouse-vmm`, so the request does
    /// not wait for it.
    pub(super) fn spawn(
        &self,
        run: u64,
        machine: &store::Machine,
        launch: &mut Launch,
        qemu: Option<&str>,
        pvg_host: Option<&str>,
        ask: StartAsk,
    ) -> Result<(), Denied> {
        let id = machine.id.as_str();
        if let Some(problem) = launch.problem() {
            return Err(problem.into());
        }
        let qemu_opt = self.start_qemu(qemu);
        let native_bin = self.shared.config.native_vmm.clone().or_else(|| {
            crate::vmm::find_native_vmm_binary_for(qemu_opt.as_deref(), self.shared.config.signed)
        });
        let mut routing = crate::vmm::VmmRoutingContext::from_machine_launch(
            machine,
            launch,
            crate::vmm::NativeBackend::is_available(native_bin.as_deref()),
            false,
        );
        if launch.kind == crate::launch::LINUX || launch.kind == crate::launch::WINDOWS {
            routing.kosm_bus_disabled = !crate::vmm::native::kosm_bus_for(&launch.kind);
        }
        routing.require_confinement = machine.require_confinement;
        let vmm_kind = crate::vmm::resolve_vmm_decision(launch.vmm, &routing)?;

        let vmm_bin =
            native_bin.ok_or("guesthouse-vmm was requested, but the native VMM backend is not available.")?;
        let tpm_builtin = crate::vmm::native::tpm_builtin_from_env();
        if launch.tpm_socket.is_some() && !tpm_builtin {
            super::tpm::preflight(Some(&vmm_bin), self.shared.config.signed)?;
        }
        let resolved_fsd = self.resolve_shared_folder_native(
            machine,
            &vmm_bin,
            qemu_opt.as_deref(),
            ask.share_program,
            launch,
        )?;
        if let Some(problem) = launch.problem() {
            return Err(problem.into());
        }
        let sound = launch.sound_on;
        let tso = launch.tso;
        let host_swap_mb = launch.host_swap_mb;
        let budget = launch::resolve_memory_budget(launch, launch.kind == launch::LINUX, host_swap_mb);
        if let Some(line) = budget.log_line(id) {
            eprintln!("{line}");
        }
        let hostmem_mb = budget.hostmem_bar2_mb;
        let kosm_bus = crate::vmm::native::kosm_bus_for(&launch.kind);
        let mut kosm_bus_services = if kosm_bus {
            let mut svc = launch::kosm_bus_services();
            if launch.kind != launch::LINUX {
                svc.fs = false;
            }
            svc
        } else {
            launch::KosmBusServices { input: false, stream: false, fs: false, net: false, audio: false }
        };
        if kosm_bus
            && launch.kind == launch::LINUX
            && crate::environment::development(launch::KOSM_BUS_SERVICES_ENV).is_none()
            && matches!(
                &launch.shared_folder,
                Some(launch::SharedFolder { way: launch::ShareWay::VirtioFs { .. }, .. })
            )
        {
            kosm_bus_services.fs = true;
        }
        if kosm_bus
            && (launch.kind == launch::LINUX || launch.kind == launch::WINDOWS)
            && sound
            && crate::environment::development(launch::KOSM_BUS_SERVICES_ENV).is_none()
        {
            kosm_bus_services.audio = true;
        }
        if matches!(
            &launch.shared_folder,
            Some(launch::SharedFolder { way: launch::ShareWay::VirtioFs { .. }, .. })
        ) && !(kosm_bus && kosm_bus_services.fs)
        {
            return Err(
                "VirtIO-FS on guesthouse-vmm requires Kosm-Bus with the fs service enabled (unset GUESTHOUSE_KOSM_BUS=0)."
                    .into(),
            );
        }
        let kosm_fs_bin = resolved_fsd.or_else(|| {
            (kosm_bus && kosm_bus_services.fs)
                .then(|| crate::vmm::find_fsd_binary(&vmm_bin, qemu_opt.as_deref()))
                .flatten()
        });
        let large_mtu = kosm_bus && kosm_bus_services.net;
        let mut launch = Launch {
            sound,
            tso,
            large_mtu,
            hostmem_mb,
            host_swap_mb,
            kosm_input: false,
            kosm_bus,
            kosm_bus_services,
            kosm_fs_bin,
            control_socket: launch.run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET),
            ..launch.clone()
        };
        if tpm_builtin {
            launch.tpm_state = None;
            launch.tpm_socket = None;
        }
        if launch.secure_boot {
            let mut dirs = Vec::new();
            for bin in std::iter::once(vmm_bin.as_path()).chain(qemu_opt.as_deref()) {
                if let Some(dir) = bin.parent() {
                    if let Some(contents) = dir.parent() {
                        dirs.push(contents.join("Resources/firmware"));
                    }
                    dirs.push(dir.to_path_buf());
                }
            }
            if let Some(fw) = &self.shared.config.install.firmware_dir {
                dirs.push(fw.clone());
            }
            launch.firmware_code = crate::security::find_secure_boot_firmware(
                Path::new(&machine.folder),
                &dirs,
                self.shared.config.signed,
            )
            .ok_or_else(|| {
                "Secure Boot is enabled, but edk2-aarch64-secure-code.fd was not found.".to_owned()
            })?;
        }
        let host = self.find_graphics_host(pvg_host)?;
        let mut search_bins: Vec<&Path> = vec![vmm_bin.as_path()];
        if let Some(q) = qemu_opt.as_deref() {
            search_bins.push(q);
        }
        self.settle_kosm_for(&mut launch, true, &search_bins, &host)?;
        kosm_helpers::preflight(&vmm_bin, &launch, self.shared.config.signed)?;

        let machines = &self.shared.config.machines;
        let starting =
            crate::snapshots::lock_stopped(machines, machine, &|waited| self.waits(id, &ask, waited))?;
        let run_dir = launch.run_dir.clone();
        store::make_run_folder_private(&run_dir)
            .map_err(|error| format!("cannot make {}: {error}", run_dir.display()))?;
        webdav::stop_leftover(&run_dir);
        // The last run's agent may not have come to it yet.
        kosm_helpers::stop_leftovers(&run_dir);
        // By their pid files, which go next.
        self.stop_vdec(&machine.id, &run_dir);
        self.stop_tpm(&run_dir);
        for stale in [
            &launch.control_socket,
            &run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET),
            &run_dir.join(crate::vmm::NATIVE_PID_FILE),
            &run_dir.join(crate::vmm::BACKEND_MARKER_FILE),
            &launch.input_socket,
            &run_dir.join(launch::INPUT_RING_FILE),
            &run_dir.join(launch::INPUT_WAKE_FILE),
            &run_dir.join(crate::input_ring::KOSM_BUS_INPUT_SHM_FILE),
            &run_dir.join(crate::input_ring::KOSM_BUS_INPUT_WAKE_FILE),
            &run_dir.join(crate::guest_files::KOSM_STREAM_SHM_FILE),
            &run_dir.join(crate::guest_files::KOSM_STREAM_WAKE_FILE),
            &run_dir.join(crate::guest_files::KOSM_DROP_SPACE_WAKE_FILE),
            &launch.remote_socket,
            &launch.clipboard_socket,
            &launch.guest_agent_socket,
            &run_dir.join("serial.sock"),
            &run_dir.join(PID_FILE),
            &run_dir.join(crate::security::TPM_PID_FILE),
            &run_dir.join(crate::security::TPM_SOCKET),
            &run_dir.join("apps.sock"),
            &run_dir.join(vdec::VDEC_SOCKET_FILE),
            &run_dir.join(vdec::VDEC_PID_FILE),
            &run_dir.join(vdec::VDEC_LOG_FILE),
            &run_dir.join(kosm_helpers::FSD_SUP_SOCK),
            &run_dir.join(kosm_helpers::AUDIO_SUP_SOCK),
            &run_dir.join(kosm_helpers::NET_SUP_SOCK),
            &run_dir.join(kosm_helpers::MIC_SOCK),
        ] {
            let _ = fs::remove_file(stale);
        }
        if !ask.again {
            // A guest that restarts adds to what it said: an install and a driver update read there
            // what it said just before.
            let _ = fs::remove_file(run_dir.join("serial.log"));
        }
        crate::throwaway::prepare_run(machine, &mut launch, ask.again)?;
        let agent = self.clone();
        let id = id.to_string();
        // A copy that deletes itself has run if this was to go on with that run. An older version may
        // have left the mark in one that is no throwaway any more.
        let may_go = ask.again && machine.throwaway;
        let machine_folder = PathBuf::from(&machine.folder);
        thread::spawn(move || {
            // The PID is published by spawn_vmm. Do not lose the lock when
            // the request returns to the client before this worker starts.
            let starting = starting;
            // A force off finds nothing to end before there is a VMM.
            let wanted = || match agent.is_starting(&id, run) {
                true => Ok(()),
                false => Err("The start was called off.".to_owned()),
            };
            let started = wanted().and_then(|()| agent.start_host(&id, run, &launch, &host)).and_then(|()| {
                agent
                    .start_tpm(&launch, Some(&vmm_bin))
                    .and_then(|()| {
                        wanted().inspect_err(|_| agent.stop_tpm(&launch.run_dir))?;
                        agent
                            .spawn_vmm(&id, run, &machine_folder, &mut launch, vmm_kind, &vmm_bin)
                            .inspect(|_| agent.start_vdec(&id, &launch))
                            .inspect_err(|_| {
                                agent.stop_tpm(&launch.run_dir);
                            })
                    })
                    .inspect_err(|_| agent.stop_host(&id))
            });
            match started {
                Ok(watch) => {
                    // Clearing up after a VMM that ended at once needs the lock.
                    drop(starting);
                    watch();
                }
                Err(reason) => {
                    crate::throwaway::cleanup_after_stop(
                        &agent.shared.config.machines,
                        &id,
                        &launch.run_dir,
                        may_go,
                    );
                    agent.apply(&id, Some(run), Event::StartRefused { reason });
                }
            }
        });
        Ok(())
    }

    /// Starts the selected VMM process (`QEMU` or native `guesthouse-vmm`). Returns what starts the
    /// threads that watch it.
    fn spawn_vmm(
        &self,
        id: &str,
        run: u64,
        machine_folder: &Path,
        launch: &mut Launch,
        vmm_kind: crate::vmm::VmmKind,
        binary: &Path,
    ) -> Result<impl FnOnce() + use<>, String> {
        let overlay = alpine::prepare(launch).or_else(|| kali::prepare(launch));
        let run_dir = &launch.run_dir;
        let _ =
            fs::write(run_dir.join(crate::vmm::BACKEND_MARKER_FILE), format!("{}\n", vmm_kind.marker_name()));
        let log_file = vmm_kind.log_file_name();
        let log = crate::agent_log::output(&run_dir.join(log_file), false)
            .map_err(|error| format!("cannot write {}: {error}", run_dir.join(log_file).display()))?;
        let webdav = webdav::start(launch)?;
        let kosm_helpers =
            kosm_helpers::KosmHelperGuard::start(binary, launch, run_dir, self.shared.config.signed)?;
        let mut command = crate::environment::Child::Tool.command(binary);
        command.args(crate::vmm::native::command_args_with_helpers(
            launch,
            run_dir,
            launch.kosm_fs_bin.as_deref(),
            launch.kosm_bus_services,
            kosm_helpers.sockets(),
        ));
        command
            .current_dir(run_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|error| error.to_string())?)
            .stderr(log)
            // Its own process group, so a signal meant for the agent does not reach it.
            .process_group(0);
        let mut child =
            command.spawn().map_err(|error| format!("cannot run {}: {error}", binary.display()))?;
        let pid = process::identify(child.id() as i32).unwrap_or(Pid {
            pid: child.id() as i32,
            // It was gone before it could be looked at; the watcher is about to say so.
            started: "0.000000".into(),
        });
        if let Err(error) = process::write_file(&run_dir.join(PID_FILE), &pid) {
            // Another client must never find writable disks with an untracked VMM.
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Cannot record the machine process: {error}"));
        }
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.pid = Some(pid);
        }
        if vmm_kind == crate::vmm::VmmKind::GuesthouseVmm
            && launch.kind == launch::WINDOWS
            && let Err(err) = crate::vmm::VmmRoutingContext::mark_windows_kosm_bus_ready(machine_folder)
        {
            eprintln!("guesthouse-agent: {id}: cannot persist kosm-bus-ready marker: {err}");
        }
        let agent = self.clone();
        let (id, run_dir) = (id.to_string(), run_dir.clone());
        Ok(move || {
            let (ready, ready_id) = (agent.clone(), id.clone());
            let socket = run_dir.join(vmm_kind.control_socket_name());
            thread::spawn(move || {
                agent.watch_child(&id, run, child, &run_dir, webdav, kosm_helpers);
                drop(overlay);
            });
            thread::spawn(move || ready.wait_until_ready(&ready_id, run, &socket));
        })
    }

    /// Waits for QEMU, our own child, and tells how it ended.
    fn watch_child(
        &self,
        id: &str,
        run: u64,
        mut child: std::process::Child,
        run_dir: &Path,
        webdav: Option<webdav::Server>,
        kosm_helpers: kosm_helpers::KosmHelperGuard,
    ) {
        let status = child.wait();
        let ending = ending::of_child(run_dir, status);
        self.run_ended(id, run, run_dir, ending, || {
            drop(kosm_helpers);
            drop(webdav);
        });
    }

    /// Calls the machine running once QEMU answers on its control socket.
    fn wait_until_ready(&self, id: &str, run: u64, socket: &Path) {
        let deadline = Instant::now() + self.shared.config.start_timeout;
        let mut directory = crate::watch::Watch::parent(socket);
        while Instant::now() < deadline {
            if !self.is_starting(id, run) {
                return;
            }
            if crate::vmm::control_for_socket(socket).ping().is_ok() {
                self.apply(id, Some(run), Event::Ready);
                self.share_when_ready(id);
                return;
            }
            // Creation can precede listen(). Only a QMP handshake counts,
            // and the usual retry stays in place if nothing else is written.
            let left = POLL.min(deadline.saturating_duration_since(Instant::now()));
            if let Some((_, watch)) = &directory {
                if watch.wait(left).is_err() {
                    directory = None;
                }
            } else {
                thread::sleep(left);
            }
        }
        if matches!(self.apply(id, Some(run), Event::StartTimedOut), Status::Failed { .. }) {
            let pid = lock(&self.shared.slots).get(id).and_then(|slot| slot.pid.clone());
            if let Some(pid) = pid {
                process::terminate(&pid);
            }
        }
    }

    fn is_starting(&self, id: &str, run: u64) -> bool {
        lock(&self.shared.slots)
            .get(id)
            .is_some_and(|slot| slot.run == run && slot.status() == Status::Starting)
    }
}
