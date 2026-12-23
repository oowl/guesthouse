//! What a task does. One of these runs in the `guesthouse-task` process, in the slot of its VM, while
//! the app watches the small file it leaves.

mod amd_files;
mod amd_media_foundation;
mod amd_package;
mod amd_start;
pub mod android;
mod api_stage;
pub mod clean_state;
pub(crate) mod copy_identity;
mod desktop;
mod diagnose;
mod display;
mod driver_store;
mod force;
mod gpu_check;
mod guest_files;
mod guest_tools;
pub(crate) mod guest_upload;
mod hardware_desktop;
mod identity;
mod identity_restart;
mod identity_switch;
mod install;
mod intel_device;
mod intel_files;
mod late_watch;
mod lean;
#[cfg(feature = "live-ram-preview")]
mod live_ram;
mod macos;
mod macos_install;
mod native_after_install;
mod nv_store;
mod nvme_move;
mod on_drive;
mod own_linux;
mod pause;
mod plugin_firewall;
mod recipe;
mod remote_access;
pub mod running_tools;
mod scan_exclusions;
mod sign_in;
mod ubuntu;
mod virtio_disk;
mod virtio_net;
mod window_speed;

use crate::auto_snapshot::{self, AutoStart};
use crate::backend_switch;
use crate::context::Context;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::{NOT_LARGER, backing::check_before_use, disk_size_gib, lengthen};
use crate::failure::{Failure, Result};
use crate::gpu_identity::{PciIdentity, read_state};
use crate::gpu_maker::GpuMaker;
use crate::guest_memory::is_no_room;
use crate::host::{GIB, cpu_list, fits_now, ram_limit_for, smaller_start};
use crate::kept_logs;
use crate::library::MAX_DISK_GIB;
use crate::log::{clock_text, write_log};
use crate::machine::{Kind, Machine, load};
use crate::network_settings::other_machines;
use crate::pin_cores::preferred_cpus;
use crate::processes::qemu_pid;
use crate::screen_gpu::setup_card;
use crate::settings::max_vram_gib_for;
use crate::snapshots::{delete_snapshot, finish_cut_short, go_back, take_snapshot};
use crate::start_checks::{card_mates, start_problems, video_cap};
use crate::tasks::{TaskRecord, wait_for_launch, write_task};
use crate::text::shell_quote;
use crate::vm_args::{Boot, VmPlan};
use crate::vm_control::vm_in_slot;
use crate::vm_host::{Stopped, VmHost};
use crate::vmm_backend::VmmBackend;
use amd_files::{bring_amd_driver_up_to_date, complete_host_driver};
use amd_media_foundation::register_amd_media_transforms;
use amd_package::register_amd_package;
use desktop::{
    RESTART_SIGN_IN_NOTE, START_SIGN_IN_NOTE, note_boot, set_up_desktop, wait_for_windows,
    wait_for_windows_while_on,
};
pub use desktop::{apply_share, boots, rebooted, waits_for_sign_in};
pub use diagnose::{API_FILE, GATHERED_FOLDER, PROBE_FILE, REPORT_FILE};
use gpu_check::{Gpu, confirm_gpu};
use guest_files::{
    name_display, place_amd_runtime, place_driver_files, place_nvapi_wrapper, place_profile_store,
    place_system_files, register_media_transforms, write_device_key,
};
use identity::set_up_identity;
pub(crate) use identity::will_stage;
use identity_restart::restart_after_switch;
use identity_switch::{new_vm_needed, stop_for_new_identity};
pub use install::{
    INSTALL_STEPS, answer_disc_path, answer_file, install, install_step, make_answer_disc, wait_for_setup,
};
use intel_files::complete_intel_driver;
pub(crate) use nvme_move::{pending as nvme_pending, state_files as nvme_state_files};
use plugin_firewall::apply_plugin_firewall;
use remote_access::apply_remote_access;
use rustix::fs::{FlockOperation, flock};
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;
pub(crate) use virtio_disk::{
    allow_virtio, backend_changes, is_leaving as virtio_disk_is_leaving, leave_virtio,
    pending as virtio_disk_pending, scratch_disk as virtio_scratch_disk,
    state_files as virtio_disk_state_files, try_after_going_back as try_virtio_disk_after_going_back,
};
pub(crate) use virtio_net::state_files as virtio_net_state_files;
use window_speed::apply_window_speed;

const MEMORY_WAIT: Duration = Duration::from_secs(20);
const LOCK_FILE: &str = "guesthouse.lock";
const STOP_WAIT_SECONDS: u64 = 100;

/// A guest that failed to start gets less time than one being shut down by choice.
const FAILED_START_STOP_SECONDS: u64 = 30;

const SIGTERM_WAIT_SECONDS: u64 = 20;
const SIGKILL_WAIT_SECONDS: u64 = 10;
const FORCE_POLL: Duration = Duration::from_millis(200);
pub(crate) const KEY_POLL: Duration = Duration::from_millis(500);

/// Runs a machine's recipe again, as its settings ask.
pub const RECIPE_TASK: &str = "recipe";

/// Makes a lean machine lean again, as its settings ask.
pub const LEAN_TASK: &str = "lean";

/// Has Defender scan the folders a machine left out, as its settings ask.
pub const SCAN_ALL_TASK: &str = "scan_all";

/// Holds a running machine: see [`crate::pause`].
pub const PAUSE_TASK: &str = "pause";

/// Lets a paused machine go on.
pub const CONTINUE_TASK: &str = "continue";

/// Said with [`CONTINUE_TASK`] when it is not the user who continues the machine, or not to use it as a
/// whole: what the machine was started for stays noted (`app_windows::rest`).
pub const KEEP_WORD: &str = "keep";

/// What a task can still do to a machine paused on purpose: pause and continue it, and shut it down,
/// which continues it first, restart it the same way, or cut its power.
const WHILE_PAUSED: [&str; 6] = [PAUSE_TASK, CONTINUE_TASK, "stop", "restart", "force", "clean_up"];

/// The running side of a task: reports steps, and holds what the actions need.
pub struct Task<'a> {
    pub context: &'a Context,
    pub host: &'a dyn VmHost,
    pub action: String,
    pub machine: Machine,
    pub error: String,
    /// A size chosen just for this start, either automatically or because less RAM is free.
    pub ram_this_run: Option<u32>,
    /// The desktop on the card is still to be watched once the start is reported done.
    watch_after_start: bool,
    /// Windows is up with nobody signed in, so its desktop is set up once someone signs in.
    desktop_owed: bool,
    /// What a start's snapshot before it has to finish, and tell.
    pub(crate) auto: AutoStart,
    /// Set when guest tools could not be updated to match this host build.
    tools_behind: bool,
    /// The version of the guest's tools, where they are later than this app's and were left as they are.
    tools_newer: Option<String>,
    /// Every step said, in order, as the log has them.
    #[cfg(test)]
    pub(crate) said: std::sync::Mutex<Vec<String>>,
}

impl<'a> Task<'a> {
    pub fn new(context: &'a Context, host: &'a dyn VmHost, action: &str, machine: Machine) -> Self {
        Self {
            context,
            host,
            action: action.to_owned(),
            machine,
            error: String::new(),
            ram_this_run: None,
            watch_after_start: false,
            desktop_owed: false,
            auto: AutoStart::default(),
            tools_behind: false,
            tools_newer: None,
            #[cfg(test)]
            said: std::sync::Mutex::default(),
        }
    }

    /// The machine as it starts this time.
    fn machine_this_run(&self) -> Machine {
        let mut machine = self.machine.clone();
        machine.ram_gib = self.ram_this_run.unwrap_or(machine.ram_gib);
        machine
    }

    fn record(&self, pid: u32, step: &str) -> TaskRecord {
        TaskRecord {
            action: self.action.clone(),
            machine: self.machine.id.clone(),
            pid,
            step: step.to_owned(),
            error: self.error.clone(),
        }
    }

    pub fn step(&self, text: &str) {
        println!("{} {} {text}", clock_text(), self.action);
        #[cfg(test)]
        self.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(text.to_owned());
        // A step that can't be written costs the user a line of progress, and the task goes on.
        let _ = write_task(self.context, None, &self.record(std::process::id(), text));
    }

    fn finish(&self) {
        let _ = write_task(self.context, None, &self.record(0, ""));
    }

    fn pid(&self) -> Option<u32> {
        qemu_pid(self.context, None)
    }

    fn run_file(&self, name: &str) -> PathBuf {
        self.context.run_folder(None).join(name)
    }

    fn ask_guest(&self, script: &str, seconds: u64) -> String {
        self.context.ask_guest(&self.machine, script, seconds, None)
    }

    fn sleep(&self, time: Duration) {
        self.context.clock.sleep(time);
    }

    fn now(&self) -> Duration {
        self.context.clock.now()
    }
}

pub use android::card_of as android_card_of;
use force::{clean_up, force, force_restart};
pub use macos::start_refusal as macos_start_refusal;

/// The plan for this machine, in this task's slot, as things stand on the PC now.
pub fn plan_for(context: &Context, machine: &Machine, boot: Boot) -> VmPlan {
    let mates = card_mates(machine, &other_machines(context), &setup_card(context));
    let cap = video_cap(machine, &mates, max_vram_gib_for(context, machine));
    let mut plan = VmPlan::new(context, machine, boot, context.slot, cap);
    if machine.fixed_pin() {
        pin(context, machine, &mut plan);
    }
    plan
}

/// Keeps a pinned machine's plan to its cores: a CPU for each vCPU and the rest for QEMU's own
/// threads where that can be had, and the whole set otherwise. Only the plain and the Windows
/// machine's guest is told of threads: the others' own arguments say one thread to a core.
fn pin(context: &Context, machine: &Machine, plan: &mut VmPlan) {
    let set = preferred_cpus(&context.cpus);
    plan.pin = Some(cpu_list(&set));
    let pairs = machine.kind != Kind::Linux && !machine.macos() && !machine.android();
    let taken = crate::pin_layout::taken_cpus(context);
    if let Some(layout) = crate::pin_layout::layout(&context.cpus, &set, machine.cores, &taken, pairs) {
        plan.pin = Some(cpu_list(&layout.rest));
        plan.thread_pairs = layout.pairs;
        plan.topoext = layout.pairs && crate::pin_layout::has_topoext(&context.processes);
        plan.vcpu_pins = layout.vcpus;
    }
}

/// A VM's memory comes back a few seconds after it stops, once the daemon has really gone. If it's
/// still short after that, the start says so.
fn wait_for_memory(task: &Task) {
    let end = task.now() + MEMORY_WAIT;
    let ram = u64::from(task.machine_this_run().ram_gib) * GIB;
    while fits_now(task.context, ram).is_some() && task.now() < end {
        task.sleep(KEY_POLL);
    }
}

pub fn start(task: &mut Task) -> Result<()> {
    if task.machine.kind == Kind::Linux {
        return ubuntu::start(task);
    }
    if task.machine.own_linux_gpu() {
        return own_linux::start(task);
    }
    if task.machine.macos() {
        return macos::start(task);
    }
    if task.machine.android() {
        return android::start(task);
    }
    if task.machine.throwaway {
        clean_state::put_back_cut_short(task)?;
    }
    if task.machine.has_gpu() {
        if task.machine.uses_startup_ram() {
            task.ram_this_run = Some(crate::startup_ram::for_start(task.context, &task.machine)?);
        }
        wait_for_memory(task);
    }
    let machine = task.machine_this_run();
    if let Some(problem) = start_problems(task.context, &machine)?.into_iter().next() {
        return Err(Failure(problem));
    }
    if machine.has_gpu()
        && let Some(short) = fits_now(task.context, u64::from(machine.ram_gib) * GIB)
    {
        // Less than it wants is better than not starting at all.
        task.ram_this_run = Some(smaller_start(task.context, machine.ram_gib).ok_or(Failure(short))?);
    }
    if !machine.has_gpu() {
        task.step("Starting the VM");
        let plan = plan_for(task.context, &machine, Boot::Plain { iso: machine.iso.clone() });
        return task.host.start(&plan, &machine);
    }
    auto_snapshot::before_start(task);
    boot(task).map_err(|failure| auto_snapshot::failed_with_no_way_back(task, failure))?;
    auto_snapshot::start_succeeded(task);
    crate::started_on::note(task);
    if !task.auto.note.is_empty() {
        task.error = [task.auto.note.as_str(), &task.error].join(" ").trim().to_owned();
    }
    if !machine.uses_startup_ram()
        && let Some(gib) = task.ram_this_run
    {
        let note = smaller_start_note(gib, machine.ram_gib);
        task.error = [note.as_str(), &task.error].join(" ").trim().to_owned();
    }
    Ok(())
}

/// What a machine that started with less RAM than its own is told.
pub fn smaller_start_note(gib: u32, own: u32) -> String {
    format!(
        "Only room for {gib} GiB of RAM, so Windows has {gib} GiB this time, not {own}. Close some programs \
         before the next start to give it all {own}."
    )
}

/// Starts a GPU machine. One that fails leaves nothing running, and says why.
fn boot(task: &mut Task) -> Result<()> {
    task.step("Starting the VM");
    let shown = start_gpu_vm(task)?;
    // Nothing goes in Windows before this, not even a new token.
    let ready = on_drive::may_go_on(task).and_then(|()| {
        let agent = crate::guest_end::GuestEnd::agent(task.context, &task.machine, None);
        crate::token_change::finish_token_change(task.context, &task.machine, &agent);
        keep_guest_current(task).and_then(|()| get_ready(task, shown))
    });
    if ready.is_err() {
        turn_off_after_failed_start(task);
    }
    if ready.is_ok() {
        tell_what_is_left(task);
    }
    ready
}

/// What a start that worked still has to tell the user, ahead of whatever its steps had to say.
fn tell_what_is_left(task: &mut Task) {
    let newer = task.tools_newer.as_deref().map(guest_tools::newer_tools_note).unwrap_or_default();
    let behind = if task.tools_behind { guest_tools::NOT_UPDATED } else { "" };
    // Windows is up and only waits for a password or PIN, so the VM stays on for someone to sign in.
    let sign_in = if task.desktop_owed { START_SIGN_IN_NOTE } else { "" };
    let mut notes = vec![newer.as_str(), behind, sign_in, task.error.trim()];
    notes.retain(|note| !note.is_empty());
    task.error = notes.join(" ");
}

/// Brings what Guesthouse keeps in Windows to this app's version and this PC's driver: the rights on its
/// folder first, as the rest goes into it, and the driver last, as that may restart Windows, which is
/// only free to happen while nothing here uses the GPU.
fn keep_guest_current(task: &mut Task) -> Result<()> {
    install::keep_guest_folder(task);
    // A machine starts with older tools too. The task has a note of it, for the start to tell.
    let _ = guest_tools::keep_guest_tools(task);
    nv_store::refresh_driver_store(task)
}

/// Starts QEMU and the daemon, and says which identity the render device has in this VM. A machine
/// whose first start on NVMe fails goes back to SATA and starts again there: see [`nvme_move`]. One
/// whose first start on a virtio disk fails goes back to NVMe the same way: see [`virtio_disk`].
fn start_gpu_vm(task: &mut Task) -> Result<PciIdentity> {
    // A trial is of the disk image, and waits for it.
    if task.machine.starts_from_drive() {
        return start_gpu_vm_once(task);
    }
    let started = start_gpu_vm_once(task);
    let Err(failure) = &started else {
        // The agent answered, so Windows booted from the disk it was given.
        nvme_move::passed(task);
        virtio_disk::passed(task);
        return started;
    };
    if crate::stopped::was_not_saved(task.context) {
        return started;
    }
    let back = if virtio_disk::on_trial(task.context, &task.machine) {
        virtio_disk::give_up(task, &failure.0)?;
        virtio_disk::BACK_ON_NVME
    } else if nvme_move::on_trial(task.context, &task.machine) {
        nvme_move::give_up(task, &failure.0)?
    } else {
        return started;
    };
    wait_for_memory(task);
    let shown = start_gpu_vm_once(task)?;
    task.error = [back, &task.error].join(" ").trim().to_owned();
    Ok(shown)
}

fn start_gpu_vm_once(task: &mut Task) -> Result<PciIdentity> {
    // What the last VM's wait found is about a Windows that's gone. So is the count of boots its
    // desktop was set up on: the new VM's serial log counts from none, and the start notes the boot
    // it sets up. Left there, a restart this start makes before anyone signs in would count as one
    // nobody set up, and the wait for sign-in would end at once.
    task.desktop_owed = false;
    let _ = std::fs::remove_file(task.run_file(desktop::BOOTS_FILE));
    let machine = task.machine_this_run();
    let mut plan = plan_for(task.context, &machine, Boot::Gpu);
    #[cfg(feature = "live-ram-preview")]
    if machine.uses_startup_ram() && machine.offers_live_ram() && task.action == "start" {
        let budget = crate::startup_ram::budget(task.context, &machine)?;
        plan.live_ram = crate::live_ram::Layout::new(machine.ram_gib, budget.ceiling_gib);
    }
    plan.driver_disc = nv_store::driver_disc_for_start(task);
    let started = task.host.start(&plan, &machine);
    if started.is_err() && task.pid().is_none() {
        // The daemon and shared memory are still there.
        task.host.release()?;
    }
    started.map(|()| plan.render_identity)
}

/// The guest has answered, so this takes it from there to a desktop someone can use.
fn get_ready(task: &mut Task, shown: PciIdentity) -> Result<()> {
    if task.machine.starts_from_drive() {
        return on_drive::get_ready(task);
    }
    intel_device::switch_back_on(task, shown)?;
    let picture_first = hardware_desktop::picture_first(task);
    // A guest left running without its GPU stays as it came up, for the reports it's kept for.
    let gpu = get_gpu_ready_on_this_desktop(task, picture_first)?;
    if !kept_going(task, gpu) {
        return Ok(());
    }
    let new_identity = new_vm_needed(shown, &read_state(task.context, &task.machine), &task.machine);
    let to_nvme = nvme_move::ready_windows(task)?;
    let to_virtio = virtio_net::ready_windows(task)?;
    let to_virtio_disk = virtio_disk::ready_windows(task)?;
    if new_identity || to_nvme || to_virtio || to_virtio_disk {
        let moving = if to_nvme {
            nvme_move::MOVING
        } else if to_virtio_disk {
            virtio_disk::MOVING
        } else {
            virtio_net::MOVING
        };
        start_again_in_new_vm(task, new_identity, moving)?;
        let gpu = get_gpu_ready_on_this_desktop(task, picture_first)?;
        if !kept_going(task, gpu) {
            return Ok(());
        }
    }
    // The disk's move to virtio takes a second new VM: the first had the scratch disk the driver goes on.
    if to_virtio_disk && virtio_disk::ready_windows(task)? {
        start_again_in_new_vm(task, false, virtio_disk::MOVING)?;
        let gpu = get_gpu_ready_on_this_desktop(task, picture_first)?;
        if !kept_going(task, gpu) {
            return Ok(());
        }
    }
    // The first start on the virtio card: a card Windows got no address on goes back to the e1000e.
    if virtio_net::went_back(task)? {
        start_again_in_new_vm(task, false, virtio_net::MOVING)?;
        let gpu = get_gpu_ready_on_this_desktop(task, picture_first)?;
        if !kept_going(task, gpu) {
            return Ok(());
        }
        task.error = [virtio_net::BACK_ON_E1000E, &task.error].join(" ").trim().to_owned();
    }
    intel_device::switch_off_for_software_desktop(task, shown)?;
    // Its display is set in the user's session, so with nobody signed in it waits for someone to. The
    // picture is judged once the display is set up, so not on a boot that waits.
    if !task.desktop_owed {
        set_up_desktop(task)?;
        if let Some(why) = hardware_desktop::no_picture(task) {
            return start_again_on_software_desktop(task, &why).map(|_| ());
        }
    }
    finish_on_desktop(task)?;
    // The picture is up, so the start is done, and the watch goes on behind it.
    task.watch_after_start = picture_first && hardware_desktop::watched(task);
    Ok(())
}

/// Whether the start goes on after the GPU's part. A guest kept running without its GPU doesn't, and
/// nor is its desktop set up once someone signs in. One started again has had its whole start.
fn kept_going(task: &mut Task, gpu: Gpu) -> bool {
    if gpu == Gpu::Missing {
        task.desktop_owed = false;
    }
    gpu == Gpu::Working
}

/// The settings and the card maker's files, which are all asked of the guest. A VM that has gone by
/// now, as one shut down from Windows' own menu while an Intel desktop was watched has, leaves no
/// guest to ask: the start says how it went instead of what the guest didn't answer.
fn finish_on_desktop(task: &mut Task) -> Result<()> {
    if task.pid().is_none() {
        let slot = task.context.slot.number();
        task.error =
            crate::stopped::said_for_a_stop(task.context, &task.machine, slot).unwrap_or_default().to_owned();
        return Ok(());
    }
    apply_window_speed(task)?;
    apply_remote_access(task)?;
    apply_remote_view(task);
    apply_plugin_firewall(task);
    keep_plugin_payloads(task);
    apply_plugins(task);
    place_files_for_maker(task)
}

/// A machine with its remote view on gets remoteman's host when it needs it, and its helper. What goes
/// wrong is said, and the machine runs on without it.
fn apply_remote_view(task: &mut Task) {
    if !crate::remote_view::allowed(task.context, &task.machine) {
        return;
    }
    task.step("Opening the screen to other devices");
    let ask = |script: &str, seconds: u64| task.ask_guest(script, seconds);
    let slot = task.context.slot;
    if let Err(failure) = crate::remote_view::bring_up(task.context, &task.machine, slot, &ask) {
        let _ = crate::log::write_log(task.context, &format!("remote view: {}", failure.0));
        let note = format!("The screen is not shared with other devices: {}", failure.0);
        task.error = if task.error.is_empty() { note } else { format!("{} {note}", task.error) };
    }
}

/// The plugins' payloads in Windows, as the machine's plugins want them, before their program starts.
/// What goes wrong is said, and the machine runs on.
fn keep_plugin_payloads(task: &mut Task) {
    let told = {
        let ask = |script: &str, seconds: u64| task.ask_guest(script, seconds);
        crate::plugins::keep_payloads(task.context, &task.machine, &task.context.notes_folder(None), &ask)
    };
    for note in told {
        task.error = if task.error.is_empty() { note } else { format!("{} {note}", task.error) };
    }
}

/// A machine with a plugin to run gets the plugins' program, once its final desktop is up, so the
/// start's launches of QEMU before it don't make it come and go. A start that ends some other way, as
/// every kind of machine but a Windows one with GPU-PV does, gets it at the start's end, where this
/// does nothing for a machine that has it already. What goes wrong is said, and the machine runs on.
fn apply_plugins(task: &mut Task) {
    if task.pid().is_none() {
        return;
    }
    if let Err(failure) = crate::plugins::apply(task.context, &task.machine, task.context.slot) {
        let _ = crate::log::write_log(task.context, &format!("plugins: {}", failure.0));
        let note = format!("The machine's plugins did not start: {}", failure.0);
        task.error = if task.error.is_empty() { note } else { format!("{} {note}", task.error) };
    }
}

/// What the guest is given for its card, by the card's maker. Each maker's files and settings are for
/// its own driver only.
fn place_files_for_maker(task: &mut Task) -> Result<()> {
    match task.machine.windows_maker() {
        Some(GpuMaker::Nvidia) => {
            place_driver_files(task)?;
            place_nvapi_wrapper(task)?;
            place_profile_store(task)?;
            register_media_transforms(task)?;
            name_display(task)
        }
        Some(GpuMaker::Amd) => {
            bring_amd_driver_up_to_date(task)?;
            place_amd_runtime(task)?;
            register_amd_media_transforms(task)?;
            register_amd_package(task)
        }
        // Intel's support is new, so there is no earlier layout of its driver to bring up to date. The
        // guest has the loaders from install, and this puts back any it lacks. Another maker's files
        // would put a driver in the guest that isn't its card's.
        Some(GpuMaker::Intel) => {
            write_device_key(task)?;
            place_system_files(task)
        }
        None => Ok(()),
    }
}

/// Up to the point where it's known which identity the VM should show, before any work on a desktop
/// that might be about to go.
fn get_gpu_ready(task: &mut Task) -> Result<Gpu> {
    task.step("Waiting for the desktop");
    wait_for_windows(task, "Windows started, but its desktop never came up.")?;
    // Before the check, as a guest missing a file of Intel's driver has no GPU until it has the file.
    complete_intel_driver(task)?;
    if confirm_gpu(task)? == Gpu::Missing || restart_after_switch(task)? == Gpu::Missing {
        return Ok(Gpu::Missing);
    }
    set_up_identity(task);
    Ok(Gpu::Working)
}

/// [`get_gpu_ready`], and for a desktop on an Intel card, a watch until it has stayed up, unless
/// this start shows its picture first and is watched after. One that
/// failed is started again on the software desktop, and what that start found is then the answer.
fn get_gpu_ready_on_this_desktop(task: &mut Task, picture_first: bool) -> Result<Gpu> {
    let gpu = get_gpu_ready(task)?;
    let Some(why) = hardware_desktop::failed(task, gpu == Gpu::Missing, picture_first) else {
        return Ok(gpu);
    };
    start_again_on_software_desktop(task, &why)
}

/// A desktop on an Intel card that failed, for `why`: the machine goes to the software desktop and
/// is started again on it, and what that start found is then the answer.
fn start_again_on_software_desktop(task: &mut Task, why: &str) -> Result<Gpu> {
    let told = hardware_desktop::fall_back_and_stop(task, why)?;
    wait_for_memory(task);
    task.error.clear();
    let shown = start_gpu_vm(task)?;
    get_ready(task, shown)?;
    task.error = if task.error.is_empty() { told } else { format!("{told} {}", task.error) };
    Ok(Gpu::StartedAgain)
}

/// The same start goes on in a new VM, which shows the card maker's number if `new_identity`, and has
/// the disk and the network card where the machine now has them, which `moving` says to the user. What
/// the first one said is about a VM that's gone.
fn start_again_in_new_vm(task: &mut Task, new_identity: bool, moving: &str) -> Result<()> {
    if new_identity {
        stop_for_new_identity(task)?;
    } else {
        task.step(moving);
        task.host.stop(&task.machine, STOP_WAIT_SECONDS)?;
    }
    wait_for_memory(task);
    task.error.clear();
    start_gpu_vm(task).map(|_| ())
}

/// Asks Windows to go, then makes sure it does. The start has already failed, and this can only add to
/// that, so what goes wrong here is logged and the first reason stays.
fn turn_off_after_failed_start(task: &mut Task) {
    task.step("Turning off the VM");
    if task.host.stop(&task.machine, FAILED_START_STOP_SECONDS).is_ok() {
        return;
    }
    if let Err(failure) = force(task, None) {
        let _ = write_log(task.context, &format!("after a failed start: {}", failure.0));
    }
}

/// Starts what has just been installed, if it fits. An install that worked is good news, and a full
/// PC doesn't change that: the machine stays Off with Start ready.
pub(super) fn start_if_there_is_room(task: &mut Task, what: &str) -> Result<()> {
    let too_large = !task.machine.uses_startup_ram()
        && u64::from(task.machine.ram_gib) > ram_limit_for(task.context, &task.machine)?;
    let started = if too_large { Err(Failure::new("")) } else { start(task) };
    match started {
        Err(failure) if too_large || is_no_room(&failure) => {
            task.error = format!("{what} is installed. There isn't room to start it right now.");
            Ok(())
        }
        other => other,
    }
}

fn after_reboot(task: &mut Task) -> Result<()> {
    // Before the wait, so this doesn't start again while it runs.
    note_boot(task)?;
    task.step("Waiting for the desktop");
    if !wait_for_windows_while_on(task, "Windows restarted, but its desktop never came back.")? {
        // Turned off at its recovery screen, or shut down before its desktop came: it's only off.
        return Ok(());
    }
    if task.desktop_owed {
        task.error = RESTART_SIGN_IN_NOTE.to_owned();
        return Ok(());
    }
    set_up_desktop(task)
}

/// macOS takes no request to shut down at its login screen, by key or by power button, and holds one
/// up while it asks about a document that isn't saved.
const MACOS_TURNED_OFF: &str = "macOS did not shut down, so the VM was turned off. It only shuts down \
                                when asked once someone is logged in, and waits if a document isn't saved.";

fn stop(task: &mut Task) -> Result<()> {
    pause::before_shutdown(task)?;
    let gpu = task.machine.has_gpu();
    task.step(if gpu { "Shutting down Windows" } else { "Shutting down" });
    if task.host.stop(&task.machine, STOP_WAIT_SECONDS)? == Stopped::TurnedOff {
        let who = if gpu { "Windows" } else { "The guest" };
        task.error = if task.machine.macos() {
            MACOS_TURNED_OFF.to_owned()
        } else {
            format!("{who} did not shut down in time, so the VM was turned off.")
        };
    }
    Ok(())
}

/// Graceful restart: shuts the guest down via ACPI/guest agent, then starts it again (#1003).
fn restart(task: &mut Task) -> Result<()> {
    stop(task)?;
    // The VM can have been off before.
    finish_all_cut_short(task)?;
    start(task).map(|()| recipe::after_start(task))
}

/// For a guest left paused.
fn resume(task: &mut Task) -> Result<()> {
    task.step("Resuming the VM");
    let vm = vm_in_slot(task.context, None);
    let _ = vm.cont();
    task.error = if matches!(vm.is_running(), Ok(Some(true))) {
        "The VM had been left paused. It is running again."
    } else {
        "The VM is paused and would not resume."
    }
    .to_owned();
    Ok(())
}

pub fn grow(task: &mut Task, gib: u32) -> Result<()> {
    if task.machine.android() {
        return Err(Failure::new(
            "Android sizes its data when it formats it, so an Android machine's disk can't grow.",
        ));
    }
    crate::native_limits::check_growing(&task.machine, &task.machine.disk)?;
    if task.pid().is_some() {
        return Err(Failure::new("The disk can only grow while the VM is off."));
    }
    if DiskFormat::of_main(&task.machine) == DiskFormat::Qcow2 {
        check_before_use(&task.machine.disk, &task.machine.backing_files, NOT_LARGER)?;
    }
    let size = disk_size_gib(&task.machine.disk, DiskFormat::of_main(&task.machine))?;
    if f64::from(gib) <= size {
        return Err(Failure(format!("The disk is already {size} GiB, and it can only grow.")));
    }
    if gib > MAX_DISK_GIB {
        return Err(Failure(format!("The largest disk here is {MAX_DISK_GIB} GiB.")));
    }
    task.step(&format!("Growing the disk to {gib} GiB"));
    lengthen(&task.machine, &task.machine.disk, gib)
        .map_err(|failure| Failure(format!("The disk did not grow: {}", failure.0)))
}

/// What earlier tasks were cut short at, before this one does anything to the machine.
fn finish_all_cut_short(task: &mut Task) -> Result<()> {
    finish_cut_short(task)?;
    if let Some(note) = crate::old_disk::finish_cut_short(task.context, &mut task.machine)? {
        task.error = note;
    }
    crate::own_files::remove_unfinished(task.context, &task.machine)
}

fn run_action(task: &mut Task, arguments: &[String]) -> Result<()> {
    let first = arguments.first().map(String::as_str);
    let text = first.unwrap_or_default();
    if task.machine.starts_from_drive() {
        on_drive::refuse_task(&task.machine, &task.action)?;
    }
    if !WHILE_PAUSED.contains(&task.action.as_str())
        && crate::pause::on_purpose(task.context, &task.machine, None)
    {
        // A paused guest answers nothing and draws nothing, so what needs it says so rather than wait.
        if task.pid().is_some() {
            return Err(Failure::new(crate::pause::PAUSED));
        }
        // Its QEMU has gone since, by a power cut or by itself, and the pause with it. Left there, the
        // note would refuse every start.
        crate::pause::remove_note(task.context)?;
    }
    if !WHILE_PAUSED.contains(&task.action.as_str()) {
        finish_all_cut_short(task)?;
    }
    match task.action.as_str() {
        PAUSE_TASK => pause::pause(task),
        CONTINUE_TASK => {
            // Continued by the user, it is theirs to pause again.
            if first != Some(KEEP_WORD) {
                crate::app_windows::rest::forget(task.context, None);
            }
            pause::go_on(task)
        }
        "start" => {
            crate::app_windows::rest::forget(task.context, None);
            // Each start is a look at the library, as the app's is.
            crate::throwaway::delete_finished(task.context);
            start(task).map(|()| {
                apply_plugins(task);
                recipe::after_start(task);
                crate::idle::ensure_watcher(task.context, &task.machine, task.context.slot);
            })
        }
        "stop" => stop(task),
        "restart" => restart(task),
        "force_restart" => force_restart(task),
        "force" => force(task, first),
        "grow" => grow(task, text.parse().map_err(|_| Failure::new("That is not a size."))?),
        "resume" => resume(task),
        "dxdiag" | "api-check" => diagnose::dxdiag(task),
        "clean_up" => clean_up(task),
        "after_reboot" => after_reboot(task),
        "apply_display" => {
            display::apply_display(task);
            Ok(())
        }
        "install_display" => {
            display::install_display(task);
            Ok(())
        }
        crate::remote_access::APPLY_TASK => remote_access::apply_change(task),
        RECIPE_TASK => recipe::run_again(task),
        LEAN_TASK => lean::run_again(task),
        SCAN_ALL_TASK => scan_exclusions::scan_all(task),
        "install" if task.machine.macos() => macos_install::install(task),
        "install" if task.machine.kind == Kind::Linux => ubuntu::install(task),
        "install" => install(task),
        "take_snapshot" => take_snapshot(task, text),
        clean_state::REFRESH_CLEAN_TASK => clean_state::refresh_clean_state(task),
        "go_back" => go_back(task, text),
        "delete_snapshot" => delete_snapshot(task, text),
        crate::export::EXPORT_TASK => crate::export::export(task, text),
        backend_switch::SWITCH_TASK => {
            let to = VmmBackend::parse(text).ok_or_else(|| Failure::new("That is no backend."))?;
            backend_switch::switch(task, to)
        }
        backend_switch::PUT_BACK_TASK => backend_switch::put_back(task, text),
        backend_switch::FORGET_TASK => backend_switch::forget_old(task, arguments),
        crate::duplicate::DUPLICATE_TASK => {
            let said = |word: &str| arguments.iter().skip(1).any(|given| given == word);
            let throwaway = said(crate::duplicate::THROWAWAY_WORD);
            crate::duplicate::duplicate(task, text, throwaway, said(crate::duplicate::DELETE_WORD))
        }
        other => Err(Failure(format!("There is no action called {}.", shell_quote(other)))),
    }
}

fn take_lock(context: &Context) -> Result<File> {
    // A task can be the first thing to run on a new install, with no run folder yet.
    context.make_run_folder(None)?;
    let lock = File::create(context.run_folder(None).join(LOCK_FILE))?;
    let take = || flock(&lock, FlockOperation::NonBlockingLockExclusive);
    // The tests of one process start programs from many threads. Until a new one runs its program, it has
    // the lock of whichever test is at work just then.
    #[cfg(test)]
    let take = || {
        let again = || std::thread::sleep(Duration::from_millis(5));
        (0..50).find_map(|_| take().map_err(|_| again()).ok()).map_or_else(take, Ok)
    };
    take().map_err(|_| Failure::new("Something else is still in progress."))?;
    Ok(lock)
}

/// The task program's whole life: runs the action, and leaves what happened for the app to read.
/// The error comes back too, so the program can exit with a failure when the action didn't happen.
pub fn run_task(
    context: &Context,
    host: &dyn VmHost,
    action: &str,
    machine_id: &str,
    arguments: &[String],
) -> Result<()> {
    wait_for_launch(context);
    let machine =
        match crate::machine::id_from_argument(context, machine_id).and_then(|id| load(context, &id)) {
            Ok(machine) => machine,
            Err(error) => {
                let record = TaskRecord {
                    action: action.to_owned(),
                    machine: machine_id.to_owned(),
                    pid: 0,
                    step: String::new(),
                    error: error.0.clone(),
                };
                let _ = write_task(context, None, &record);
                return Err(error);
            }
        };
    let mut task = Task::new(context, host, action, machine);
    let lock = if action == "force" { Ok(None) } else { take_lock(context).map(Some) };
    let result = lock.and_then(|_lock| run_action(&mut task, arguments));
    if let Err(error) = &result {
        task.error = error.0.clone();
    }
    #[cfg(feature = "live-ram-preview")]
    let watched = if result.is_ok() && action == "start" && task.machine.uses_startup_ram() {
        live_ram::started(&task)
    } else {
        None
    };
    task.finish();
    keep_ended_run(context, action);
    let _ = writeln!(std::io::stdout(), "{} {action} finished", clock_text());
    if result.is_ok() && task.watch_after_start {
        late_watch::watch_after_start(&mut task);
    }
    // Also once the start is reported done, and never part of it.
    if result.is_ok() && action == "start" {
        scan_exclusions::after_start(&mut task);
    }
    // For as long as nobody signs in, which can be the whole run, so after what's quick.
    if result.is_ok() && task.desktop_owed {
        sign_in::set_up_desktop_after_sign_in(&mut task);
    }
    if result.is_ok() && action == "start" {
        // A lean install has a second check fifteen minutes later. Memory
        // pressure cannot wait on that check. Both observers end with this boot.
        #[cfg(feature = "live-ram-preview")]
        if let Some(boot) = watched {
            let observer = Task::new(context, host, action, task.machine.clone());
            std::thread::scope(|scope| {
                scope.spawn(|| live_ram::watch(&observer, boot));
                lean::after_start(&mut task);
            });
            return result;
        }
        lean::after_start(&mut task);
    }
    result
}

/// Once a VM has ended, its logs are copied where a reboot leaves them. A run that ended unseen is
/// kept at the next start in its slot instead.
fn keep_ended_run(context: &Context, action: &str) {
    let ending = matches!(action, "stop" | "force" | "clean_up");
    if ending
        && qemu_pid(context, None).is_none()
        && let Err(error) = kept_logs::keep_run(context, &context.run_folder(None))
    {
        let _ = write_log(context, &format!("{action}: the run's logs could not be kept: {error}"));
    }
}

#[cfg(test)]
mod automatic_ram_tests;
#[cfg(test)]
mod control_pins;
#[cfg(test)]
mod not_saved_tests;
#[cfg(test)]
mod nvapi_wrapper_tests;
#[cfg(test)]
pub(crate) mod tests;
