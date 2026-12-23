//! What the Devices area's Overview and Advanced rows say that only files and this PC can tell: how
//! many cores and how much memory a machine may have, the V-Cache cores, the video memory cap's top,
//! the recipe, lean Windows and virus scanning as the machine's folder records them, and whether its
//! files are the app's to delete. Read on a job's thread for the machine shown, while a tab with those
//! rows shows, and again every few seconds (the GTK app read them as each refresh came).

use guesthouse_app_core::context::Context;
use guesthouse_app_core::host::{one_l3_mib, physical_cores};
use guesthouse_app_core::library::{folders_text, will_stay_text};
use guesthouse_app_core::limits::{cores_range, ram_field};
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::pause::{self, PauseSettings};
use guesthouse_app_core::pin_cores::preferred;
use guesthouse_app_core::recipe::{origin_and_outcome, read_chosen, what_it_will_run};
use guesthouse_app_core::settings::max_vram_gib_for;
use guesthouse_app_core::{lean, profile, scan_exclusions};

/// What was read for one machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicesFacts {
    pub machine: String,
    pub host_cores: u32,
    pub cpu_placement: guesthouse_app_core::cpu_placement::Facts,
    pub least_cores: u32,
    pub most_cores: u32,
    pub least_ram: u32,
    pub most_ram: u32,
    pub cpu_scheduling: guesthouse_app_core::cpu_scheduling::Facts,
    /// What the performance profiles are worked out from.
    pub pc: profile::Pc,
    /// What the RAM row says: the figure, then the reasons behind it.
    pub ram_said: String,
    pub ram_this_run: Option<String>,
    /// Where a pinned machine runs, as the row says it ("On the V-Cache cores, CPUs 0-7,16-23");
    /// empty on a CPU with no set of cores better than the rest.
    pub vcache: String,
    /// The L3 every core has, in MiB, when they all have the same one.
    pub one_l3_mib: Option<u64>,
    pub most_vram: u32,
    pub recipe: Option<RecipeFacts>,
    /// What lean Windows did in this machine, or that it was made lean; `None` if it wasn't.
    pub lean: Option<Option<String>>,
    /// The folders Defender leaves out, as the security fact it is.
    pub scanning: Option<String>,
    /// Its disk and firmware file are the app's to delete.
    pub owns_files: bool,
    /// The folders a delete empties.
    pub folders: String,
    /// Which of its other disks stay then, or when only its entry goes. Empty if none do.
    pub will_stay: String,
    /// Per-machine pause automation settings (`pause.json`).
    pub pause: PauseSettings,
    /// Why this machine can't be paused, if its card is not supported yet.
    pub pause_refusal: Option<String>,
}

/// The recipe a machine was made for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipeFacts {
    pub name: String,
    /// Where it came from and how its steps went.
    pub said: String,
    /// What it runs, to show.
    pub runs: String,
}

impl DevicesFacts {
    /// What is known before anything was read: what the preview and the tests make up start from.
    #[cfg(any(test, feature = "preview"))]
    pub fn unknown(machine: &str) -> Self {
        Self {
            machine: machine.to_owned(),
            cpu_scheduling: Default::default(),
            host_cores: 16,
            cpu_placement: Default::default(),
            least_cores: 2,
            most_cores: 16,
            least_ram: 4,
            most_ram: 64,
            pc: profile::Pc {
                cores: 16,
                pin_cores: 0,
                ram_gib: 64,
                least_cores: 2,
                least_ram: 4,
                most_ram: 64,
            },
            ram_said: "Up to 64 GiB".to_owned(),
            ram_this_run: None,
            vcache: String::new(),
            one_l3_mib: None,
            most_vram: 24,
            recipe: None,
            lean: None,
            scanning: None,
            owns_files: true,
            folders: String::new(),
            will_stay: String::new(),
            pause: PauseSettings::default(),
            pause_refusal: None,
        }
    }
}

/// Reads them: a few small files and what the kernel says of the CPU and memory, so a job's.
pub fn read(context: &Context, machine: &Machine) -> DevicesFacts {
    let (least_cores, most_cores) = cores_range(context, machine);
    let ram = ram_field(context, machine);
    let wanted = u64::from(machine.ram_gib);
    DevicesFacts {
        machine: machine.id.clone(),
        host_cores: physical_cores(&context.cpus),
        cpu_placement: guesthouse_app_core::cpu_placement::facts(context, machine),
        least_cores,
        most_cores,
        least_ram: u32::try_from(ram.lower).unwrap_or(u32::MAX),
        cpu_scheduling: guesthouse_app_core::cpu_scheduling::facts(context, machine),
        // What it has stays, so a setting that no longer fits isn't changed behind the user's back.
        most_ram: u32::try_from(ram.upper.max(wanted)).unwrap_or(u32::MAX),
        ram_said: ram.subtitle,
        ram_this_run: if machine.uses_startup_ram() {
            guesthouse_app_core::processes::running_machine(context, machine).and_then(|(slot, qemu)| {
                if let Some(mib) = qemu.ram_grant_mib(context, slot) {
                    return Some(format!("{:.2} GiB now", mib as f64 / 1024.0));
                }
                qemu.boot_ram_gib().map(|gib| format!("{gib} GiB at startup"))
            })
        } else {
            None
        },
        pc: profile::pc(context, machine),
        vcache: preferred(&context.cpus).map(|found| found.said()).unwrap_or_default(),
        one_l3_mib: one_l3_mib(&context.cpus),
        most_vram: max_vram_gib_for(context, machine),
        recipe: read_chosen(context, machine).map(|chosen| RecipeFacts {
            name: chosen.recipe.name.clone(),
            said: origin_and_outcome(context, machine).unwrap_or_default(),
            runs: what_it_will_run(&chosen.recipe, chosen.source, &chosen.file),
        }),
        lean: lean::is_lean(context, machine).then(|| lean::state_text(context, machine)),
        scanning: scan_exclusions::state_text(context, machine),
        owns_files: machine.owns_files(context),
        folders: folders_text(context, machine),
        will_stay: will_stay_text(context, machine, machine.owns_files(context)),
        pause: pause::read_settings(context, machine),
        pause_refusal: pause::refusal(context, machine),
    }
}
