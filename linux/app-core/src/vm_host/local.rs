//! The VM and the daemon as processes on this PC.

mod native;

use super::android_stop::long_power_press;
use super::macos_stop::{KEYS_SHARE, shutdown_keys};
use super::private_files::{ensure_private_dir, remove_stale_path, write_private_file};
use super::stale::{STALE_FILES, STALE_NATIVE_NOTES, TPM_SOCKET, remove_native_files};
use super::{Stopped, VmHost};
use crate::capped_log;
use crate::context::Context;
use crate::daemon::{self, DaemonStart, detached, is_own_daemon};
use crate::failure::{Failure, Result};
use crate::gpu_maker::GpuMaker;
use crate::guest_memory::GuestMemory;
use crate::host::GIB;
use crate::host_drives::OpenDrives;
use crate::intel_desktop;
use crate::jailing;
use crate::kept_logs;
use crate::log::write_log;
use crate::machine::{Machine, sorted_names};
use crate::native_vmm::{
    KOSM_SWTPM_PID_FILE, NATIVE_FORWARDS_FILE, NativeForwardsNote, NativeHelperKind, NativeHelperSpec,
    NativeTpmSpec, NativeVmmLaunchPlan, TPM_SUBDIR, VMM_NOTE_FILE,
};
use crate::processes::{kosm_helper_pids, memory_taken, passt_pid, qemu_pid};
use crate::run_files::GUEST_SERIAL;
use crate::setup::swtpm_profile::{self, missing_rules};
use crate::start_checks::SECOND_INSTANCE_REFUSAL;
use crate::throwaway::ThrowawayRun;
use crate::vm_args::{OUTPUT_FILE, PASST_PID_FILE, SERIAL_FD, Sound, VmPlan};
use crate::vm_control::vm_in_slot;
use crate::vmm_backend::{NativeVmmBinaries, VmmBackend, find_native_vmm_binaries};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_daemon::handover::leave_open_at;
use guesthouse_jail::launch::start_time;
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use std::fs::{self, File};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

const LAST_WORDS_BYTES: usize = 300;

/// QEMU's words when its D-Bus display isn't installed, which is a package of its own.
const NO_DBUS_DISPLAY: &str = "Display 'dbus' is not available";

const NO_DBUS_DISPLAY_HELP: &str = "This QEMU can't show its screen in Guesthouse. Install its D-Bus \
                                    display, which Fedora calls qemu-ui-dbus, and start the machine again.";

const NO_QEMU_HELP: &str = "QEMU isn't installed. Install qemu-system-x86_64, and start the machine again.";
const STOP_POLL: Duration = Duration::from_millis(500);
const MONITOR_WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(200);
const AFTER_SIGTERM_SECONDS: u64 = 20;
const AFTER_SIGKILL_SECONDS: u64 = 10;
const LEFT_OVER_STOP_SECONDS: u64 = 100;
const AGENT_ATTEMPTS: u32 = 120;
const AGENT_ANSWER_SECONDS: u64 = 4;
const AGENT_RETRY: Duration = Duration::from_secs(3);
const DAEMON_STOP_ATTEMPTS: u32 = 100;
const DAEMON_STOP_POLL: Duration = Duration::from_millis(100);
const TPM_READY_WAIT: Duration = Duration::from_secs(5);
const SOUND_CHECK_SECONDS: &str = "3";

/// What versions before the memfds left in shared memory, which goes once nothing holds it.
const OLD_SHARED_FILES: [&str; 3] = ["iomem", "ram", "display"];

/// Environment variables explicitly forwarded to `sound-helper` after `env_clear()`.
const AUDIO_HELPER_ENV_ALLOWLIST: [&str; 3] = ["XDG_RUNTIME_DIR", "PIPEWIRE_RUNTIME_DIR", "PULSE_SERVER"];

/// Which machine a run folder's logs are from. Slots are shared, so the folder alone can't say, and
/// a file older than the note is from an earlier run, maybe another machine's.
pub const MACHINE_NOTE: &str = "run-machine";

/// The last run's logs are the only evidence of whatever made someone restart. The note goes along,
/// so the kept logs still say whose they are. It is the app's own, in its notes folder, as the run
/// folder is the jailed programs' to write in.
const LOGS_TO_KEEP: [&str; 3] = [daemon::OUTPUT_FILE, "serial.log", "qemu.log"];

/// A new VM hasn't booted yet, whatever an earlier one noted.
const BOOTS_FILE: &str = "guesthouse-boots";

/// How long a Windows on a drive of this PC has to shut down before its power is cut, whatever the caller
/// would give it: it also starts the PC, and may be in the middle of an update.
const DRIVE_STOP_SECONDS: u64 = 600;

/// How much of that a shutdown the agent took has before the power button asks for it once more. A
/// Windows that took it can still be held up, and the button is a second way in.
const BUTTON_AFTER_SECONDS: u64 = 120;

/// A whole shutdown, and not the hibernation of Fast Startup. It says so, so that silence means the agent
/// didn't take it.
const WHOLE_SHUTDOWN: &str = "shutdown.exe /s /f /t 0; if ($LASTEXITCODE -eq 0) { 'shutting down' }";

const SHUTTING_DOWN: &str = "shutting down";
const NOT_FROM_DRIVE: &str = "The VM did not start, as it is set to start from a drive of this PC and this start was not made for one.";
const STOPPED_LATE: &str = "The VM would not stop. Try Force Off.";
const AGENT_UP_SCRIPT: &str = "\"up\"";

/// The VM and the daemon as processes on this PC.
pub struct LocalHost<'a> {
    pub context: &'a Context,
    /// A throwaway machine's run, kept for as long as this task, so a start that starts the VM
    /// again goes on from the same overlay.
    throwaway: Mutex<Option<ThrowawayRun>>,
    /// What the slot's last VM had said, and when, as this task came to its first start.
    said_before: OnceLock<Option<(SystemTime, u64)>>,
}

impl<'a> LocalHost<'a> {
    pub fn new(context: &'a Context) -> Self {
        Self { context, throwaway: Mutex::default(), said_before: OnceLock::new() }
    }
}

/// What the app opened for QEMU, to leave open in it.
struct Handed<'a> {
    drives: &'a OpenDrives,
    throwaway: Option<&'a ThrowawayRun>,
}

/// What `pkill -f` is given to find the swtpm that serves this socket, whether it was named by its
/// path or not: the socket's path with every character that means something in a pattern taken
/// literally.
pub(super) fn swtpm_pattern(socket: &Path) -> String {
    let path: String = socket
        .display()
        .to_string()
        .chars()
        .flat_map(|c| if "\\.[]()*+?{}|^$".contains(c) { vec!['\\', c] } else { vec![c] })
        .collect();
    format!("^[^ ]*swtpm socket .*path={path}")
}

impl LocalHost<'_> {
    /// Notes the machine of the run that starts now, after setting aside the one before.
    fn note_machine(&self, machine: &Machine) -> Result<()> {
        let folder = self.context.notes_folder(None);
        crate::context::make_private_folder(&folder)?;
        // A pause of an earlier run in this slot, which Force Off or QEMU's end left behind.
        let _ = fs::remove_file(folder.join(crate::pause::NOTE_FILE));
        let note = folder.join(MACHINE_NOTE);
        if note.is_file() {
            fs::rename(&note, folder.join(format!("{MACHINE_NOTE}.1")))?;
        }
        Ok(fs::write(note, &machine.id)?)
    }

    fn run_file(&self, name: &str) -> std::path::PathBuf {
        self.context.run_folder(None).join(name)
    }

    fn wait_gone(&self, seconds: u64) -> bool {
        let clock = &self.context.clock;
        let end = clock.now() + Duration::from_secs(seconds);
        while qemu_pid(self.context, None).is_some() && clock.now() < end {
            clock.sleep(STOP_POLL);
        }
        qemu_pid(self.context, None).is_none()
    }

    /// Asks a Windows that runs from a drive of this PC to shut down whole, through its agent or else with
    /// the power button, and gives it [`DRIVE_STOP_SECONDS`]. A Windows still there well after its agent
    /// took it gets the power button too, and what is left of the same time.
    fn shut_down_from_drive(&self, machine: &Machine) -> bool {
        let said = self.context.ask_guest(machine, WHOLE_SHUTDOWN, crate::agent::QUICK_SECONDS, None);
        let alone = if said.contains(SHUTTING_DOWN) { BUTTON_AFTER_SECONDS } else { 0 };
        if self.wait_gone(alone) {
            return true;
        }
        let _ = vm_in_slot(self.context, None).powerdown();
        self.wait_gone(DRIVE_STOP_SECONDS - alone)
    }

    /// passt quits once QEMU has gone, as QEMU was its one client. This is for one that hasn't yet,
    /// or one an earlier run left.
    fn end_passt(&self) {
        let Some(pid) = passt_pid(self.context, None) else { return };
        terminate(Some(pid));
        let clock = &self.context.clock;
        let end = clock.now() + Duration::from_secs(AFTER_SIGKILL_SECONDS);
        while passt_pid(self.context, None).is_some() && clock.now() < end {
            clock.sleep(POLL);
        }
    }

    /// The end of QEMU's output, which says why it failed to start.
    fn last_words(&self) -> String {
        last_words(self.context)
    }

    fn spawn_tpm(&self, plan: &VmPlan) -> Result<()> {
        let (Some(command), Some(state)) = (plan.swtpm_command(), plan.tpm.as_ref()) else {
            return Ok(());
        };
        // A TPM ends when QEMU lets go of it, unless a QEMU never came.
        let socket = self.run_file(TPM_SOCKET);
        let pattern = swtpm_pattern(&socket);
        let _ = Command::new("pkill").args(["-f", &pattern]).status();
        let _ = fs::remove_file(&socket);
        crate::snapshots::finish_tpm_swap(state);
        fs::create_dir_all(state)?;
        let (program, arguments) = command.split_first().ok_or_else(|| Failure::new("Nothing to run."))?;
        let done = Command::new(program).args(arguments).stdin(Stdio::null()).status()?;
        if !done.success() {
            let rules = missing_rules(self.context);
            if rules.is_empty() {
                return Err(Failure::new("The virtual TPM did not start."));
            }
            let fix = swtpm_profile::fix(self.context, &rules);
            return Err(Failure::new(format!(
                "The virtual TPM did not start, as AppArmor keeps swtpm from writing its files. {fix}"
            )));
        }
        Ok(())
    }

    fn spawn_qemu(&self, plan: &VmPlan, memory: Option<&GuestMemory>, handed: &Handed) -> Result<Child> {
        super::qemu_probe::check(plan)?;
        self.spawn_tpm(plan)?;
        // QEMU's output and the guest's serial port go through pipes into files held to a size.
        let output =
            capped_log::start(self.context, &self.run_file(OUTPUT_FILE), capped_log::OUTPUT_MOST_BYTES)?;
        let serial = match plan.serial_log() {
            Some(file) => Some(capped_log::start(self.context, &file, capped_log::SERIAL_MOST_BYTES)?),
            None => None,
        };
        let command = plan.qemu_command();
        let (program, arguments) = command.split_first().ok_or_else(|| Failure::new("Nothing to run."))?;
        let mut qemu = Command::new(program);
        if plan.clears_environment() {
            qemu.env_clear();
        }
        if let Some(memory) = memory {
            memory.hand_to(&mut qemu);
        }
        handed.drives.hand_to(&mut qemu);
        if let Some(serial) = &serial {
            leave_open_at(&mut qemu, &[(serial, SERIAL_FD)]);
        }
        if let Some(run) = handed.throwaway {
            run.hand_to(&mut qemu);
        }
        let spawned = detached(qemu.args(arguments))
            .envs(plan.qemu_environment())
            .stdin(Stdio::null())
            .stdout(Stdio::from(output.try_clone()?))
            .stderr(Stdio::from(output))
            .spawn()
            .map_err(|error| not_run(program, &error))?;
        Ok(spawned)
    }

    /// QEMU with no daemon and no shared memory. Returns once its monitor answers. Its jail is chosen
    /// here, unless the start that made the plan chose already, as a start with sound does.
    fn start_plain(&self, plan: &VmPlan, machine: &Machine, handed: &Handed) -> Result<()> {
        let chosen = plan.jail.is_some() || !plan.jail_note.is_empty();
        let plan = &if chosen {
            plan.clone()
        } else {
            let choice = jailing::choose(self.context, machine, plan, &(self.context.jail_offer)(plan))?;
            let jail = choice.qemu.map(|jail| plan.with_backing_files(jail)).transpose()?;
            VmPlan { jail, jail_note: choice.note, ..plan.clone() }
        };
        let _ = fs::remove_file(self.run_file(BOOTS_FILE));
        self.keep_last_run();
        self.note_machine(machine)?;
        // Whatever an earlier machine in this slot had to say about its jail isn't this one's, and
        // its passt, if one is somehow still there, goes before this one's is noted.
        jailing::write_note(&plan.run_folder, &plan.jail_note)?;
        plan.note_remote_view_forward()?;
        self.end_passt();
        self.end_kosm_helpers();
        self.clear_native_notes();
        let _ = fs::remove_file(self.run_file(PASST_PID_FILE));
        let _ = fs::remove_file(self.run_file(VMM_CONTROL_SOCKET));
        let _ = fs::remove_file(self.run_file(NATIVE_FORWARDS_FILE));
        if !plan.qemu.exists() {
            return Err(Failure::new(NO_QEMU_HELP));
        }
        let mut qemu = self.spawn_qemu(plan, None, handed)?;
        let answered = self.wait_for_monitor(&mut qemu);
        if answered.is_err() {
            self.end_qemu(&mut qemu);
        } else {
            crate::vcpu_pin::pin(self.context, plan);
        }
        answered
    }

    fn wait_for_monitor(&self, qemu: &mut Child) -> Result<()> {
        let clock = &self.context.clock;
        let end = clock.now() + MONITOR_WAIT;
        while clock.now() < end {
            if qemu.try_wait()?.is_some() {
                return Err(Failure(start_failure(&self.last_words())));
            }
            if self.context.run_state(None).is_some() {
                return Ok(());
            }
            clock.sleep(POLL);
        }
        Err(Failure::new("QEMU started, but its monitor never answered."))
    }

    /// Ends a QEMU this task started and has given up on. It leads a process group of its own, so
    /// whatever launched it goes too.
    fn end_qemu(&self, qemu: &mut Child) {
        let Some(group) = Pid::from_raw(qemu.id() as i32) else { return };
        let clock = &self.context.clock;
        for (signal, seconds) in
            [(Signal::TERM, AFTER_SIGTERM_SECONDS), (Signal::KILL, AFTER_SIGKILL_SECONDS)]
        {
            if !matches!(qemu.try_wait(), Ok(None)) {
                return;
            }
            let _ = kill_process_group(group, signal);
            let end = clock.now() + Duration::from_secs(seconds);
            while matches!(qemu.try_wait(), Ok(None)) && clock.now() < end {
                clock.sleep(POLL);
            }
        }
    }

    /// The run that was in this slot, kept before its logs are rotated or written over, in case it
    /// ended with nobody there to keep it.
    fn keep_last_run(&self) {
        if let Err(error) = kept_logs::keep_run(self.context, &self.context.run_folder(None)) {
            let _ =
                write_log(self.context, &format!("start: the last run's logs could not be kept: {error}"));
        }
    }

    fn clear_run_folder(&self, machine: &Machine) -> Result<()> {
        self.keep_last_run();
        for name in STALE_FILES {
            let _ = fs::remove_file(self.run_file(name));
        }
        for name in LOGS_TO_KEEP {
            let log = self.run_file(name);
            if log.is_file() {
                fs::rename(&log, self.run_file(&format!("{name}.1")))?;
            }
        }
        // The note goes first, as a report takes a file as this run's only if it changed after it.
        self.note_machine(machine)?;
        File::create(self.run_file("serial.log"))?;
        Ok(())
    }

    fn remove_old_shared_files(&self) {
        for name in OLD_SHARED_FILES {
            let _ = fs::remove_file(self.context.paths.shared_file(name, self.context.slot));
        }
    }

    fn wait_for_daemon(&self, daemon: &mut Child) -> Result<()> {
        let ready = || daemon::SOCKETS.iter().all(|name| self.run_file(name).exists());
        while !ready() {
            if daemon.try_wait()?.is_some() {
                return Err(Failure(format!("The VM did not start: {}", self.daemons_last_words())));
            }
            self.context.clock.sleep(POLL);
        }
        Ok(())
    }

    fn daemons_last_words(&self) -> String {
        let said = fs::read_to_string(self.run_file(daemon::OUTPUT_FILE)).unwrap_or_default();
        let last = said.lines().last().unwrap_or("it gave no reason");
        format!("the daemon stopped: {last}")
    }

    /// Asks the processes themselves, and not `/proc`. Just after a spawn returns, `/proc` can show a
    /// new QEMU with no words at all, and on a busy PC that lasts long enough to look like it's gone.
    fn wait_for_agent(&self, machine: &Machine, qemu: &mut Child, daemon: &mut Child) -> Result<()> {
        for _ in 0..AGENT_ATTEMPTS {
            if self.context.ask_guest(machine, AGENT_UP_SCRIPT, AGENT_ANSWER_SECONDS, None).contains("up") {
                return Ok(());
            }
            if qemu.try_wait()?.is_some() {
                let words = self.last_words();
                let what = crate::stopped::failed_end(&words).unwrap_or("The VM stopped unexpectedly.");
                return Err(Failure(format!("{what} {words}").trim().to_owned()));
            }
            if daemon.try_wait()?.is_some() {
                return Err(Failure(format!("The VM did not start: {}", self.daemons_last_words())));
            }
            self.context.clock.sleep(AGENT_RETRY);
        }
        Err(Failure::new("The VM did not start: the agent never answered."))
    }

    fn daemons(&self) -> Vec<u32> {
        let context = self.context;
        let pids = sorted_names(&context.processes);
        let own = pids.iter().filter(|pid| is_own_daemon(context, pid, context.slot));
        own.filter_map(|pid| pid.parse().ok()).collect()
    }

    /// The VM with its GPU: the daemon must be up before QEMU, and anything left of an earlier run
    /// goes first.
    fn start_gpu(&self, plan: &VmPlan, machine: &Machine, handed: &Handed) -> Result<()> {
        let sound = if machine.sound { sound_on_this_host() } else { None };
        let plan = VmPlan { sound, ..plan.clone() };
        let choice = jailing::choose(self.context, machine, &plan, &(self.context.jail_offer)(&plan))?;
        let jail = choice.qemu.clone().map(|jail| plan.with_backing_files(jail)).transpose()?;
        let plan = VmPlan { jail, jail_note: choice.note.clone(), ..plan };
        self.stop(machine, LEFT_OVER_STOP_SECONDS)?;
        if qemu_pid(self.context, None).is_some()
            || !self.daemons().is_empty()
            || memory_taken(self.context, None)
        {
            return Err(Failure::new("The VM did not start: something is still running."));
        }
        self.clear_run_folder(machine)?;
        self.clear_native_notes();
        let _ = fs::remove_file(self.run_file(NATIVE_FORWARDS_FILE));
        self.remove_old_shared_files();
        // The app's own copies close when this returns, and the memory goes back once both have gone.
        let ram_bytes = u64::from(machine.ram_gib) * GIB;
        let reserve = || (self.context.reserve_memory)(self.context, plan.slot, ram_bytes);
        #[cfg(feature = "live-ram-preview")]
        let memory = match plan.live_ram {
            Some(layout) => GuestMemory::claim_in(self.context, plan.slot, ram_bytes, layout.file_bytes())?,
            None => reserve()?,
        };
        #[cfg(not(feature = "live-ram-preview"))]
        let memory = reserve()?;
        jailing::write_note(&plan.run_folder, &plan.jail_note)?;
        plan.note_remote_view_forward()?;
        let mut start = DaemonStart::new(self.context, plan.slot, &plan.ram, plan.vram.as_deref());
        if !choice.daemon_jailed {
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
        self.wait_for_daemon(&mut daemon)?;
        let mut qemu = self.spawn_qemu(&plan, Some(&memory), handed)?;
        // Before Windows is up, so it boots where it will run. A monitor that doesn't answer is
        // the agent's wait to say.
        if !plan.vcpu_pins.is_empty() && self.wait_for_monitor(&mut qemu).is_ok() {
            crate::vcpu_pin::pin(self.context, &plan);
        }
        let answered = self.wait_for_agent(machine, &mut qemu, &mut daemon);
        if answered.is_err() {
            if machine.starts_from_drive() {
                self.shut_down_from_drive(machine);
            }
            self.end_qemu(&mut qemu);
        }
        answered
    }

    fn end_children(&self, children: &mut [Child]) {
        for child in children.iter_mut().rev() {
            self.end_qemu(child);
        }
    }

    pub(crate) fn start_with_resolution(
        &self,
        plan: &VmPlan,
        machine: &Machine,
        env_override: Option<VmmBackend>,
        native_binaries: Option<NativeVmmBinaries>,
    ) -> Result<()> {
        if let Some(why) = crate::cpu_placement::problem(self.context, machine) {
            return Err(Failure(why));
        }
        // A task starts a VM again by itself, but not after one that could not save everything, however that
        // one came to its end. The user's next start is another task.
        let said = fs::metadata(self.run_file(OUTPUT_FILE)).ok();
        let said = said.and_then(|found| Some((found.modified().ok()?, found.len())));
        if *self.said_before.get_or_init(|| said) != said {
            crate::stopped::saved(self.context, machine)?;
        }
        let backend = VmmBackend::resolve(machine.vmm_backend, env_override, native_binaries.is_some())?;
        // QEMU opens whatever a disk's header names, jailed or not, and it may have written the header.
        plan.checked_backing_files()?;
        self.context.make_run_folder(Some(plan.slot))?;
        // What the plugins' program hands out while this VM runs. Without it, it hands out none.
        let _ = crate::plugins::keep_started_ports(
            &self.context.notes_folder(Some(plan.slot)),
            &plan.plugin_ports,
        );
        if backend == VmmBackend::Native {
            crate::native_limits::check_start_disk(machine)?;
            let binaries = native_binaries.ok_or_else(|| {
                Failure::new(
                    "The native guesthouse-vmm backend was requested, but the guesthouse-vmm binary was not found.",
                )
            })?;
            let _ram_guard = crate::startup_ram::check_launch(self.context, machine)?;
            let started = self.start_native(plan, machine, &binaries);
            if started.is_ok() {
                crate::cpu_placement::start(self.context, machine);
                if machine.throwaway && !machine.installing {
                    crate::throwaway::note_started(self.context, machine);
                }
                crate::cpu_scheduling::start(self.context, machine);
            }
            return started;
        }
        // Before anything is started, so a drive that can't be had leaves nothing running.
        let drives = match &plan.system_drive {
            Some(system) => OpenDrives::with_system(self.context, machine, &system.start, &plan.drives)?,
            // The image must not start in place of the drive, whatever made the plan.
            None if machine.starts_from_drive() => return Err(Failure::new(NOT_FROM_DRIVE)),
            None => OpenDrives::open(self.context, &plan.drives)?,
        };
        let mut kept = self.throwaway.lock().unwrap_or_else(PoisonError::into_inner);
        let run = ThrowawayRun::kept_or_new(&mut kept, self.context, machine, VmmBackend::Qemu)?;
        let plan = run.map_or_else(|| Ok(plan.clone()), |run| run.applied_to(plan))?;
        // A kept run's own disks are checked too, jailed or not.
        if run.is_some() {
            plan.checked_backing_files()?;
        }
        let handed = Handed { drives: &drives, throwaway: run };
        let _ram_guard = crate::startup_ram::check_launch(self.context, machine)?;
        let started = if !plan.is_gpu() {
            self.start_plain(&plan, machine, &handed)
        } else if self.context.second_instance() {
            Err(Failure::new(SECOND_INSTANCE_REFUSAL))
        } else {
            self.start_gpu(&plan, machine, &handed)
        };
        if started.is_ok() {
            crate::cpu_placement::start(self.context, machine);
        }
        if started.is_ok() && run.is_some() {
            crate::throwaway::note_started(self.context, machine);
        }
        if started.is_ok() {
            crate::cpu_scheduling::start(self.context, machine);
        }
        started
    }
}

impl VmHost for LocalHost<'_> {
    fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
        let env_override = VmmBackend::from_env();
        let native_binaries = find_native_vmm_binaries(&self.context.paths);
        self.start_with_resolution(plan, machine, env_override, native_binaries)
    }

    /// With no daemon there's no agent to rely on, so the power button goes first.
    fn stop(&self, machine: &Machine, seconds: u64) -> Result<Stopped> {
        if machine.has_gpu() && self.context.second_instance() {
            return Err(Failure::new(SECOND_INSTANCE_REFUSAL));
        }
        let mut how = Ok(Stopped::Cleanly);
        if qemu_pid(self.context, None).is_some() {
            let mut left = seconds;
            if machine.starts_from_drive() {
                self.shut_down_from_drive(machine);
                left = 0;
            } else if machine.has_gpu() {
                self.context.ask_guest(machine, "Stop-Computer -Force", crate::agent::QUICK_SECONDS, None);
            } else if machine.android() {
                self.context.ask_monitor(None, &long_power_press());
            } else if machine.macos() {
                self.context.ask_monitor(None, &shutdown_keys());
                left -= seconds / KEYS_SHARE;
                if !self.wait_gone(seconds / KEYS_SHARE) {
                    let _ = vm_in_slot(self.context, None).powerdown();
                }
            } else {
                let _ = vm_in_slot(self.context, None).powerdown();
            }
            if !self.wait_gone(left) {
                terminate(qemu_pid(self.context, None));
                if !self.wait_gone(AFTER_SIGTERM_SECONDS) {
                    return Err(Failure::new(STOPPED_LATE));
                }
                how = Ok(Stopped::TurnedOff);
            }
            how = crate::stopped::saved(self.context, machine).and(how);
        }
        self.end_passt();
        self.end_kosm_helpers();
        crate::remote_view::end(self.context, None);
        crate::remote_view::sweep_clocks(self.context, machine);
        crate::plugins::end(self.context, None);
        if machine.has_gpu() {
            self.release()?;
        }
        how
    }

    fn release(&self) -> Result<()> {
        if self.context.second_instance() {
            return Err(Failure::new(SECOND_INSTANCE_REFUSAL));
        }
        if qemu_pid(self.context, None).is_none() {
            self.end_passt();
            self.end_kosm_helpers();
            crate::remote_view::end(self.context, None);
            crate::plugins::end(self.context, None);
        }
        for pid in self.daemons() {
            terminate(Some(pid));
        }
        for _ in 0..DAEMON_STOP_ATTEMPTS {
            if self.daemons().is_empty() {
                break;
            }
            self.context.clock.sleep(DAEMON_STOP_POLL);
        }
        if !memory_taken(self.context, None) {
            self.remove_old_shared_files();
        }
        Ok(())
    }
}

fn terminate(pid: Option<u32>) {
    if let Some(pid) = pid.and_then(|pid| Pid::from_raw(pid as i32)) {
        let _ = kill_process(pid, Signal::TERM);
    }
}

fn force_kill(pid: Option<u32>) {
    if let Some(pid) = pid.and_then(|pid| Pid::from_raw(pid as i32)) {
        let _ = kill_process(pid, Signal::KILL);
    }
}

/// Reads the kernel start time (field 22 of `/proc/<pid>/stat`) for a freshly spawned child process.
fn read_child_start_time(context: &Context, pid: u32) -> Option<u64> {
    let real_stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
    let stat = real_stat
        .or_else(|| fs::read_to_string(context.processes.join(pid.to_string()).join("stat")).ok())?;
    start_time(&stat)
}

/// QEMU won't start if it can't reach PipeWire, as from a session with no sound server. Only GPU
/// machines get sound, as they always have, and a macOS guest counts as one.
pub fn sound_on_this_host() -> Option<Sound> {
    let reachable = Command::new("timeout")
        .args([SOUND_CHECK_SECONDS, "pw-cli", "info", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    reachable
        .is_ok_and(|status| status.success())
        .then(|| Sound { sink: std::env::var("SOUND_SINK").ok().filter(|sink| !sink.is_empty()) })
}

/// What to tell the user when QEMU stops at once. Most of what QEMU says is clear as it is.
pub(super) fn start_failure(said: &str) -> String {
    if said.contains(NO_DBUS_DISPLAY) {
        return NO_DBUS_DISPLAY_HELP.to_owned();
    }
    let what = crate::stopped::failed_end(said).unwrap_or("The VM did not start.");
    format!("{what} {said}").trim().to_owned()
}

/// What to tell the user when QEMU's first word can't be run, which the system's error leaves out.
pub(super) fn not_run(program: &str, error: &std::io::Error) -> Failure {
    if error.kind() == std::io::ErrorKind::NotFound {
        return Failure(format!("The VM did not start: {program} wasn't found."));
    }
    Failure(format!("The VM did not start: {program} couldn't be run. {error}"))
}

pub fn last_words(context: &Context) -> String {
    let path = context.run_folder(None).join(OUTPUT_FILE);
    capped_log::settled(&path);
    let text = fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let text = text.trim();
    let cut = text.char_indices().rev().nth(LAST_WORDS_BYTES - 1).map_or(0, |found| found.0);
    text[whole_lines_from(text, cut)..].to_owned()
}

/// Where the last words start so that no line is cut in two: the first whole line after `cut`, or
/// where the last line begins when `cut` falls inside it ("qemu-system-x86_64: …" keeps its "qemu").
fn whole_lines_from(text: &str, cut: usize) -> usize {
    if cut == 0 || text[..cut].ends_with('\n') {
        return cut;
    }
    match text[cut..].find('\n') {
        Some(end) => cut + end + 1,
        None => text[..cut].rfind('\n').map_or(0, |end| end + 1),
    }
}
