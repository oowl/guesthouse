// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Starting and ending the native VMM and what runs beside it.

use super::*;

impl LocalHost<'_> {
    /// Terminates any managed `guesthouse-kosm-helper` (and noted native `swtpm`) processes still
    /// running for this slot, escalating from `SIGTERM` to `SIGKILL` if any verified helper stays
    /// alive past the graceful wait window.
    pub(super) fn end_kosm_helpers(&self) {
        let pids = kosm_helper_pids(self.context, None);
        if pids.is_empty() {
            return;
        }
        for pid in pids {
            terminate(Some(pid));
        }
        let clock = &self.context.clock;
        let graceful_end = clock.now() + Duration::from_secs(AFTER_SIGTERM_SECONDS);
        while !kosm_helper_pids(self.context, None).is_empty() && clock.now() < graceful_end {
            clock.sleep(POLL);
        }
        let stubborn = kosm_helper_pids(self.context, None);
        if !stubborn.is_empty() {
            for pid in stubborn {
                force_kill(Some(pid));
            }
            let kill_end = clock.now() + Duration::from_secs(AFTER_SIGKILL_SECONDS);
            while !kosm_helper_pids(self.context, None).is_empty() && clock.now() < kill_end {
                clock.sleep(POLL);
            }
        }
        if kosm_helper_pids(self.context, None).is_empty() {
            self.clear_native_notes();
        }
    }

    pub(super) fn clear_native_notes(&self) {
        let notes = self.context.notes_folder(None);
        for name in STALE_NATIVE_NOTES {
            let _ = fs::remove_file(notes.join(name));
        }
    }

    fn note_native_pid(&self, file_name: &str, pid: u32) -> Result<Option<u64>> {
        let started = read_child_start_time(self.context, pid);
        if let Some(started) = started {
            let notes = self.context.notes_folder(None);
            crate::context::make_private_folder(&notes)?;
            write_private_file(&notes.join(file_name), format!("{pid} {started}\n").as_bytes())?;
        }
        Ok(started)
    }

    /// Spawns a single companion helper or GPU worker process with a cleared environment,
    /// allow-listed per-worker env vars, optional private `0o700` cache dir, capped symlink-safe
    /// log, and waits until its socket exists.
    fn spawn_native_helper(
        &self,
        spec: &NativeHelperSpec,
        require_sandbox: bool,
    ) -> Result<(Child, Option<u64>)> {
        let _ = fs::remove_file(&spec.socket);
        if let Some(ref cache_dir) = spec.cache_dir {
            ensure_private_dir(cache_dir)?;
        }
        let log = capped_log::start(self.context, &spec.log_file, capped_log::OUTPUT_MOST_BYTES)?;
        let mut command = Command::new(&spec.program);
        command.env_clear();
        command.args(&spec.args);
        if spec.kind == NativeHelperKind::Audio {
            for var in AUDIO_HELPER_ENV_ALLOWLIST {
                if let Some(value) = std::env::var_os(var).filter(|v| !v.is_empty()) {
                    command.env(var, value);
                }
            }
        }
        command.envs(spec.env.iter().map(|(key, value)| (key, value)));
        if !require_sandbox {
            command.env("GUESTHOUSE_JAIL", "off");
        }
        let mut child = detached(&mut command)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|error| not_run(&spec.program.display().to_string(), &error))?;
        let clock = &self.context.clock;
        let end = clock.now() + spec.ready_within();
        while !spec.socket.exists() {
            if let Some(status) = child.try_wait()? {
                return Err(Failure(format!(
                    "The VM did not start: {} exited early ({status}).",
                    spec.kind.display_name()
                )));
            }
            if clock.now() >= end {
                self.end_qemu(&mut child);
                return Err(Failure(format!(
                    "The VM did not start: {} did not create {}.",
                    spec.kind.display_name(),
                    spec.socket.display()
                )));
            }
            clock.sleep(POLL);
        }
        let started = match self.note_native_pid(spec.kind.pid_file_name(), child.id()) {
            Ok(started) => started,
            Err(err) => {
                self.end_qemu(&mut child);
                return Err(err);
            }
        };
        Ok((child, started))
    }

    /// Spawns the native run's virtual TPM (`swtpm`), confined via `swtpm-jail` or
    /// `guesthouse-jail --tpm` when sandboxing is required, returning a tracked `Child` so early
    /// helper or VMM failures cleanly terminate it.
    fn spawn_native_tpm(&self, spec: &NativeTpmSpec, require_sandbox: bool) -> Result<Child> {
        let pattern = swtpm_pattern(&spec.socket);
        let _ = Command::new("pkill").args(["-f", &pattern]).status();
        if let Some(sock_dir) = spec.socket.parent() {
            ensure_private_dir(sock_dir)?;
        }
        if let Some(log_dir) = spec.swtpm_log.parent()
            && Some(log_dir) != spec.socket.parent()
        {
            ensure_private_dir(log_dir)?;
        }
        let _ = fs::remove_file(&spec.socket);
        let _ = fs::remove_file(&spec.swtpm_log);
        crate::snapshots::finish_tpm_swap(&spec.state_dir);
        fs::create_dir_all(&spec.state_dir)?;
        let log = capped_log::start(self.context, &spec.log_file, capped_log::OUTPUT_MOST_BYTES)?;
        let mut command = Command::new(&spec.program);
        command.env_clear();
        command.args(&spec.args);
        if !require_sandbox {
            command.env("GUESTHOUSE_JAIL", "off");
        }
        let mut child = detached(&mut command)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|error| not_run(&spec.program.display().to_string(), &error))?;
        let clock = &self.context.clock;
        let end = clock.now() + TPM_READY_WAIT;
        while !spec.socket.exists() {
            if child.try_wait()?.is_some() {
                let rules = missing_rules(self.context);
                if rules.is_empty() {
                    return Err(Failure::new("The virtual TPM did not start."));
                }
                let fix = swtpm_profile::fix(self.context, &rules);
                return Err(Failure::new(format!(
                    "The virtual TPM did not start, as AppArmor keeps swtpm from writing its files. {fix}"
                )));
            }
            if clock.now() >= end {
                self.end_qemu(&mut child);
                return Err(Failure::new("The virtual TPM did not create its control socket."));
            }
            clock.sleep(POLL);
        }
        let _ = self.note_native_pid(KOSM_SWTPM_PID_FILE, child.id())?;
        Ok(child)
    }

    /// Starts a VM on the native `guesthouse-vmm` backend, launching companion helpers, optional
    /// jailed `swtpm`, and (for Windows GPU-PV) `guesthouse-daemon` with sealed `Part::Ram` &
    /// `Part::Window` memfd handover across `exec`.
    pub(super) fn start_native(
        &self,
        plan: &VmPlan,
        machine: &Machine,
        binaries: &NativeVmmBinaries,
    ) -> Result<()> {
        if plan.is_gpu() && self.context.second_instance() {
            return Err(Failure::new(SECOND_INSTANCE_REFUSAL));
        }
        // Validate raw disks, raw OVMF firmware, helper availability, and TPM jail up front
        // before stopping anything or touching the run folder.
        let initial_plan = NativeVmmLaunchPlan::build(plan, machine, binaries)?;
        // Before anything is started, so a drive that can't be had leaves nothing running.
        let drives = OpenDrives::open(self.context, &plan.drives)?;
        let mut kept = self.throwaway.lock().unwrap_or_else(PoisonError::into_inner);
        let run = ThrowawayRun::kept_or_new(&mut kept, self.context, machine, VmmBackend::Native)?;

        if plan.is_gpu() {
            self.stop(machine, LEFT_OVER_STOP_SECONDS)?;
            if qemu_pid(self.context, None).is_some()
                || !self.daemons().is_empty()
                || memory_taken(self.context, None)
            {
                return Err(Failure::new("The VM did not start: something is still running."));
            }
            self.clear_run_folder(machine)?;
            self.remove_old_shared_files();
        } else {
            let _ = fs::remove_file(self.run_file(BOOTS_FILE));
            self.keep_last_run();
            self.note_machine(machine)?;
            self.end_passt();
            self.end_kosm_helpers();
            let _ = fs::remove_file(self.run_file(PASST_PID_FILE));
            // Its last machine's guest said how its own GPU went there, which would be taken for this one's.
            let _ = fs::remove_file(self.run_file(GUEST_SERIAL));
        }

        remove_native_files(plan);
        remove_stale_path(&self.run_file(TPM_SUBDIR));
        self.clear_native_notes();

        let native_plan = match run {
            Some(run) => NativeVmmLaunchPlan::build(&run.applied_to(plan)?, machine, binaries)?,
            None => initial_plan,
        };
        jailing::write_note(&plan.run_folder, &native_plan.jail_note)?;

        let (memory, mut daemon) = if plan.is_gpu() {
            let ram_bytes = u64::from(machine.ram_gib) * GIB;
            let reserve = || (self.context.reserve_memory)(self.context, plan.slot, ram_bytes);
            #[cfg(feature = "live-ram-preview")]
            let memory = match plan.live_ram {
                Some(layout) => {
                    GuestMemory::claim_in(self.context, plan.slot, ram_bytes, layout.file_bytes())?
                }
                None => reserve()?,
            };
            #[cfg(not(feature = "live-ram-preview"))]
            let memory = reserve()?;
            let mut start = DaemonStart::new(self.context, plan.slot, &plan.ram, plan.vram.as_deref());
            if machine.start_without_jail {
                start = start.without_jail();
            }
            if crate::plugins::wants_mirror(self.context, machine) {
                start = start.with_mirror();
            }
            if let Some(maker) = machine.windows_maker() {
                start = start.on_card(maker, &machine.amd_gpu)?;
                if maker == GpuMaker::Amd {
                    start = start.with_render_identity(plan.render_identity);
                }
                if maker == GpuMaker::Intel {
                    start = start.with_intel_desktop(intel_desktop::for_start(self.context, machine));
                }
            }
            let mut daemon = start.spawn(&plan.run_folder, &memory)?;
            if let Err(err) = self.wait_for_daemon(&mut daemon) {
                self.end_qemu(&mut daemon);
                return Err(err);
            }
            (Some(memory), Some(daemon))
        } else {
            (None, None)
        };

        let mut helpers =
            Vec::with_capacity(native_plan.helpers.len() + usize::from(native_plan.tpm.is_some()));
        if let Some(ref tpm_spec) = native_plan.tpm {
            match self.spawn_native_tpm(tpm_spec, native_plan.require_sandbox) {
                Ok(child) => helpers.push(child),
                Err(err) => {
                    if let Some(mut daemon) = daemon {
                        self.end_qemu(&mut daemon);
                    }
                    self.clear_native_notes();
                    return Err(err);
                }
            }
        }

        let mut net_helper_pid: Option<u32> = None;
        let mut net_helper_start_time: Option<u64> = None;
        for spec in &native_plan.helpers {
            match self.spawn_native_helper(spec, native_plan.require_sandbox) {
                Ok((child, started)) => {
                    if spec.kind == NativeHelperKind::Net {
                        net_helper_pid = Some(child.id());
                        net_helper_start_time = started;
                    }
                    helpers.push(child);
                }
                Err(err) => {
                    self.end_children(&mut helpers);
                    if let Some(mut daemon) = daemon {
                        self.end_qemu(&mut daemon);
                    }
                    self.clear_native_notes();
                    return Err(err);
                }
            }
        }

        if !native_plan.forwards.is_empty() || net_helper_pid.is_some() {
            let forwards_note = NativeForwardsNote {
                net_helper_pid,
                net_helper_start_time,
                forwards: native_plan.forwards.clone(),
            };
            let encoded = serde_json::to_vec(&forwards_note)
                .map_err(|err| Failure(format!("Could not encode {NATIVE_FORWARDS_FILE}: {err}")))?;
            if let Err(err) = write_private_file(&self.run_file(NATIVE_FORWARDS_FILE), &encoded) {
                self.end_children(&mut helpers);
                if let Some(mut daemon) = daemon {
                    self.end_qemu(&mut daemon);
                }
                self.clear_native_notes();
                return Err(err.into());
            }
        }

        let output =
            match capped_log::start(self.context, &self.run_file(OUTPUT_FILE), capped_log::OUTPUT_MOST_BYTES)
            {
                Ok(output) => output,
                Err(err) => {
                    self.end_children(&mut helpers);
                    if let Some(mut daemon) = daemon {
                        self.end_qemu(&mut daemon);
                    }
                    let _ = fs::remove_file(self.run_file(NATIVE_FORWARDS_FILE));
                    self.clear_native_notes();
                    return Err(err);
                }
            };
        let stdout_log = match output.try_clone() {
            Ok(file) => file,
            Err(err) => {
                self.end_children(&mut helpers);
                if let Some(mut daemon) = daemon {
                    self.end_qemu(&mut daemon);
                }
                let _ = fs::remove_file(self.run_file(NATIVE_FORWARDS_FILE));
                self.clear_native_notes();
                return Err(err.into());
            }
        };
        let mut vmm_cmd = Command::new(&native_plan.program);
        vmm_cmd
            .env_clear()
            .args(&native_plan.args)
            .envs(native_plan.env.iter().map(|(key, value)| (key, value)));
        if let Some(ref memory) = memory {
            memory.hand_to(&mut vmm_cmd);
        }
        drives.hand_to(&mut vmm_cmd);
        if let Some(run) = run {
            run.hand_to(&mut vmm_cmd);
        }
        let mut vmm = match detached(&mut vmm_cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_log))
            .stderr(Stdio::from(output))
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                self.end_children(&mut helpers);
                if let Some(mut daemon) = daemon {
                    self.end_qemu(&mut daemon);
                }
                let _ = fs::remove_file(self.run_file(NATIVE_FORWARDS_FILE));
                self.clear_native_notes();
                return Err(not_run(&native_plan.program.display().to_string(), &error));
            }
        };
        let _ = self.note_native_pid(VMM_NOTE_FILE, vmm.id());

        let answered = if let Some(ref mut daemon) = daemon {
            self.wait_for_agent(machine, &mut vmm, daemon)
        } else {
            self.wait_for_monitor(&mut vmm)
        };
        if answered.is_err() {
            self.end_qemu(&mut vmm);
            self.end_children(&mut helpers);
            if let Some(mut daemon) = daemon {
                self.end_qemu(&mut daemon);
            }
            let _ = fs::remove_file(self.run_file(NATIVE_FORWARDS_FILE));
            self.clear_native_notes();
        }
        answered
    }
}
