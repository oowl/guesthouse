//! A machine's settings, changed by the calls the settings pages make. A page greys out what a running
//! machine can't have changed, and here the same is refused in words.

use super::args::Forwarding;
use super::{backend, drive, run_task};
use crate::context::Context;
use crate::disk_image::backing::chain_to_record;
use crate::display::{Driver, DriverPackage, forget_note, read_state};
use crate::failure::{Failure, Result};
use crate::gpu_identity::{Shown, maker_name, read_state as read_identity, write_state as write_identity};
use crate::gpu_maker::GpuMaker;
use crate::limits::{cores_range, ram_field};
use crate::machine::{Kind, Machine, SCREENS, macos_rates, read_refresh};
use crate::made_for_native::is_made_for_native;
use crate::network::{Forward, Mode, Protocol, read_port};
use crate::network_settings::{
    add_forward, read_forward, remove_forward, set_bridge, set_dns, set_network, set_only_through,
};
use crate::profile::{self, Profile};
use crate::remote_access::{APPLY_TASK, Reaches, Service, choose, read_access, when_it_reaches};
use crate::settings::max_vram_gib_for;
use crate::start_checks::share_problem;
use crate::tasks::{State, status};
use crate::vm_args::passt_installed;
use std::fmt::Display;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const MUST_BE_OFF: &str = "The VM must be off to change this.";
const FOLLOWS_THIS_PC: &str = "Use the entire CPU is on, so the cores follow this PC. Turn it off first, in the \
                               app's Hardware settings under Processor and Memory.";
const SETTINGS: [&str; 38] = [
    "cores",
    "ram",
    PROFILE,
    "vram",
    "screen",
    "refresh",
    "network",
    "passt",
    VIRTIO_NET,
    VIRTIO_DISK,
    "bridge",
    "only-through",
    "dns",
    "sound",
    "microphone",
    "share",
    "share-read-only",
    "iso",
    "window-speed",
    "dlss",
    "start-unjailed",
    "remote-desktop",
    "ssh",
    "app-windows",
    crate::remote_view::SETTING,
    STREAM_CLOCKS,
    "auto-snapshot",
    START_SNAPSHOTS,
    "throwaway",
    "vendor-id",
    "backing-files",
    drive::SETTING,
    "allow-mcp",
    "on-close",
    "pause-on-sleep",
    "idle-action",
    "idle-minutes",
    backend::SETTING,
];
use guesthouse_remote_view_core::stream_clocks::SETTING as STREAM_CLOCKS;
const VIRTIO_NET: &str = "virtio-net";
pub(super) const VIRTIO_DISK: &str = "virtio-disk";
pub(super) const START_SNAPSHOTS: &str = "start-snapshots";
const PROFILE: &str = "profile";
const VIRTIO_NET_IS_PLAIN: &str =
    "virtio-net is for a plain machine, whose guest has the driver. Windows has none built in.";
const FIXED_NETWORK: &str = "An Ubuntu machine's network is fixed, with its SSH port forwarded.";

fn whole_number(key: &str, text: &str) -> Result<u32> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    text.parse().ok().filter(|_| digits).ok_or_else(|| Failure(format!("{key} must be a whole number.")))
}

pub(super) fn on_or_off(key: &str, text: &str) -> Result<bool> {
    match text.to_lowercase().as_str() {
        "on" | "yes" | "true" => Ok(true),
        "off" | "no" | "false" => Ok(false),
        _ => Err(Failure(format!("{key} is on or off."))),
    }
}

/// How many snapshots taken before every start are kept: `off`, or a count.
fn start_snapshots(text: &str) -> Result<u32> {
    let most = crate::auto_snapshot::MOST_KEPT;
    match text.to_lowercase().as_str() {
        "off" | "no" | "0" => Ok(0),
        count => count.parse().ok().filter(|kept| (1..=most).contains(kept)).ok_or_else(|| {
            Failure(format!("{START_SNAPSHOTS} is off, or how many to keep, from 1 to {most}."))
        }),
    }
}

fn check_display(context: &Context, machine: &Machine, key: &str) -> Result<()> {
    if machine.macos() {
        must_be_off(context, machine)?;
        if !crate::macos_part::supports_display_modes(&context.paths) {
            return Err(Failure::new("Changing the display needs a newer macOS part."));
        }
    } else if machine.kind != Kind::Windows {
        return Err(Failure(format!("{key} is only for a Windows machine with GPU-PV or a macOS machine.")));
    }
    Ok(())
}

/// Refuses a setting that would pause a machine that can't be paused, as it would do nothing when its
/// time came. One being installed can be paused later, so its settings can be made now.
fn must_be_pausable(context: &Context, machine: &Machine, pauses: bool) -> Result<()> {
    if !pauses || machine.installing {
        return Ok(());
    }
    crate::pause::refusal(context, machine).map_or(Ok(()), |why| Err(Failure(why)))
}

fn only_for_windows(machine: &Machine, key: &str) -> Result<()> {
    match machine.kind {
        Kind::Windows => Ok(()),
        _ => Err(Failure(format!("{key} is only for a Windows machine with GPU-PV."))),
    }
}

fn only_for_nvidia(machine: &Machine, key: &str) -> Result<()> {
    match machine.windows_maker() {
        Some(GpuMaker::Nvidia) => Ok(()),
        _ => Err(Failure(format!("{key} is only for a Windows machine on an NVIDIA card."))),
    }
}

fn not_for_ubuntu(machine: &Machine) -> Result<()> {
    match machine.kind {
        Kind::Linux => Err(Failure::new(FIXED_NETWORK)),
        _ => Ok(()),
    }
}

/// The cores the app greys out while the machine has the whole CPU.
fn cores_are_its_own(machine: &Machine) -> Result<()> {
    if machine.entire_cpu() { Err(Failure::new(FOLLOWS_THIS_PC)) } else { Ok(()) }
}

fn must_be_off(context: &Context, machine: &Machine) -> Result<()> {
    let found = status(context, machine);
    if found.state == State::Off && !found.busy { Ok(()) } else { Err(Failure::new(MUST_BE_OFF)) }
}

fn in_range(what: &str, wanted: u32, least: u64, most: u64) -> Result<()> {
    if (least..=most).contains(&u64::from(wanted)) {
        Ok(())
    } else {
        Err(Failure(format!("{what} must be from {least} to {most} on this PC.")))
    }
}

/// A screen or rate that changed reaches Windows at once if it can take it, as the display page does.
fn apply_display(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    forget_note(context, machine)?;
    let found = status(context, machine);
    let on_driver = read_state(context, machine).running.is_some_and(|screen| screen.on_driver);
    if found.state == State::Running && !found.busy && on_driver {
        run_task(context, machine, "apply_display", true, out)?;
    }
    Ok(())
}

/// `vendor-id retry`: a machine kept on Microsoft's number gets its maker's tried again at its next
/// start. The number itself is not the user's to pick, as only those two can work.
fn try_vendor_again(context: &Context, machine: &Machine, value: &str, out: &mut dyn Write) -> Result<()> {
    if !value.eq_ignore_ascii_case("retry") {
        return Err(Failure("vendor-id takes retry.".to_owned()));
    }
    let maker = maker_name(machine);
    let mut identity = read_identity(context, machine);
    if identity.shown == Shown::Maker {
        return Ok(writeln!(out, "Windows is already shown {maker}'s vendor ID.")?);
    }
    identity.try_again();
    write_identity(context, machine, &identity)?;
    Ok(writeln!(out, "The next start tries {maker}'s vendor ID again.")?)
}

fn said(out: &mut dyn Write, key: &str, value: &str) -> Result<()> {
    Ok(writeln!(out, "{key} is now {value}.")?)
}

/// A change to Remote Desktop or SSH reaches Windows at once if it's running, as the settings page
/// does, and otherwise at the next start or the install.
fn take_to_windows(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    let reaches = when_it_reaches(context, machine);
    if reaches != Reaches::Now {
        return Ok(writeln!(out, "{}", reaches.text())?);
    }
    let found = run_task(context, machine, APPLY_TASK, true, out)?.unwrap_or_default();
    if found.error.is_empty() {
        Ok(writeln!(out, "Windows has it now.")?)
    } else {
        Ok(writeln!(out, "Note: {}", found.error)?)
    }
}

pub(super) fn set(
    context: &Context,
    mut machine: Machine,
    key: &str,
    value: &str,
    out: &mut dyn Write,
) -> Result<()> {
    drive::refuse_setting(&machine, key)?;
    match key {
        "cores" => {
            cores_are_its_own(&machine)?;
            must_be_off(context, &machine)?;
            let (least, most) = cores_range(context, &machine);
            let cores = whole_number(key, value)?;
            in_range("Cores", cores, least.into(), most.into())?;
            machine.cores = cores;
        }
        "ram" if value == "auto" => {
            must_be_off(context, &machine)?;
            if !machine.offers_startup_ram() {
                return Err(Failure::new("Automatic RAM is available for installed Windows VMs."));
            }
            machine.automatic_ram = true;
        }
        "ram" => {
            must_be_off(context, &machine)?;
            let field = ram_field(context, &machine);
            let ram = whole_number(key, value)?;
            in_range("RAM in GiB", ram, field.lower, field.upper.max(machine.ram_gib.into()))?;
            machine.automatic_ram = false;
            machine.ram_gib = ram;
        }
        PROFILE => {
            cores_are_its_own(&machine)?;
            must_be_off(context, &machine)?;
            let Some(which) = Profile::named(value) else {
                let names = profile::ALL.map(|each| each.name().to_lowercase()).join(", ");
                return Err(Failure(format!("{key} is one of {names}.")));
            };
            let sizes = profile::sizes(which, &profile::pc(context, &machine));
            profile::apply(&mut machine, sizes);
            machine.save(context)?;
            return said(out, key, &format!("{}: {}", which.name().to_lowercase(), sizes.said()));
        }
        "vram" => {
            only_for_windows(&machine, key)?;
            must_be_off(context, &machine)?;
            let cap = whole_number(key, value)?;
            in_range("The video memory cap in GiB", cap, 0, max_vram_gib_for(context, &machine).into())?;
            machine.vram_gib = cap;
        }
        "sound" => {
            only_for_windows(&machine, key)?;
            must_be_off(context, &machine)?;
            machine.sound = on_or_off(key, value)?;
        }
        "microphone" => {
            only_for_windows(&machine, key)?;
            must_be_off(context, &machine)?;
            machine.microphone = on_or_off(key, value)?;
        }
        "window-speed" => {
            only_for_windows(&machine, key)?;
            machine.window_speed_off = !on_or_off(key, value)?;
        }
        "dlss" => {
            only_for_nvidia(&machine, key)?;
            machine.nvapi_wrapper_off = !on_or_off(key, value)?;
        }
        STREAM_CLOCKS => {
            only_for_nvidia(&machine, key)?;
            machine.stream_clocks_off = !on_or_off(key, value)?;
            machine.save(context)?;
            // As the switch in the app: a running machine's remote view holds or lets go at once.
            crate::remote_view::stream_clocks_changed(context, &machine);
            return said(out, key, switch(machine.stream_clocks()));
        }
        "auto-snapshot" => {
            only_for_windows(&machine, key)?;
            machine.auto_snapshot = Some(on_or_off(key, value)?);
        }
        START_SNAPSHOTS => {
            if machine.kind == Kind::Linux {
                return Err(Failure(format!("{key} is for Windows and plain machines.")));
            }
            machine.start_snapshots = start_snapshots(value)?;
        }
        "start-unjailed" => {
            must_be_off(context, &machine)?;
            machine.start_without_jail = on_or_off(key, value)?;
        }
        "allow-mcp" => {
            machine.allow_mcp = on_or_off(key, value)?;
        }
        "on-close" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.on_close = crate::pause::OnClose::parse(value)?;
            must_be_pausable(context, &machine, settings.on_close == crate::pause::OnClose::Pause)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            return Ok(writeln!(out, "{}: on-close set to {}.", machine.name, settings.on_close.name())?);
        }
        "pause-on-sleep" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.pause_on_sleep = on_or_off(key, value)?;
            must_be_pausable(context, &machine, settings.pause_on_sleep)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            return Ok(writeln!(
                out,
                "{}: pause-on-sleep set to {}.",
                machine.name,
                switch(settings.pause_on_sleep)
            )?);
        }
        "idle-action" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.idle_action = crate::pause::IdleAction::parse(value)?;
            if settings.idle_action != crate::pause::IdleAction::Off && machine.kind != Kind::Windows {
                return Err(Failure(format!(
                    "{key} is only for a Windows machine, as no other guest says when it was last used."
                )));
            }
            must_be_pausable(context, &machine, settings.idle_action == crate::pause::IdleAction::Pause)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            if let Some(slot) = status(context, &machine).slot {
                crate::idle::ensure_watcher(context, &machine, crate::slots::number(slot));
            }
            return Ok(writeln!(
                out,
                "{}: idle-action set to {}.",
                machine.name,
                settings.idle_action.name()
            )?);
        }
        "idle-minutes" => {
            let minutes = whole_number(key, value)?;
            if !(crate::pause::MIN_IDLE_MINUTES..=crate::pause::MAX_IDLE_MINUTES).contains(&minutes) {
                return Err(Failure(format!(
                    "{key} must be between {} and {}.",
                    crate::pause::MIN_IDLE_MINUTES,
                    crate::pause::MAX_IDLE_MINUTES
                )));
            }
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.idle_minutes = minutes;
            crate::pause::write_settings(context, &machine, &settings)?;
            return Ok(writeln!(out, "{}: idle-minutes set to {minutes}.", machine.name)?);
        }
        "remote-desktop" | "ssh" => {
            let service = if key == "ssh" { Service::Ssh } else { Service::RemoteDesktop };
            let on = on_or_off(key, value)?;
            choose(context, &machine, service, on)?;
            said(out, key, switch(on))?;
            return take_to_windows(context, &machine, out);
        }
        crate::app_windows::SETTING => {
            only_for_windows(&machine, key)?;
            let on = on_or_off(key, value)?;
            crate::app_windows::set_on(context, &machine, on)?;
            said(out, key, switch(on))?;
            if status(context, &machine).state == State::Running {
                writeln!(out, "A running machine gets the way in that it needs at its next start.")?;
            }
            return Ok(());
        }
        crate::remote_view::SETTING => {
            only_for_windows(&machine, key)?;
            let on = on_or_off(key, value)?;
            // As the switch in the app: a running machine is shared or stops being shared at once.
            let shown = crate::remote_view::share(context, &machine, on, false, None)?;
            said(out, key, switch(on))?;
            if let (true, Some(port)) = (on, shown.port) {
                writeln!(out, "Its port on this PC's network is {port}.")?;
            }
            return Ok(());
        }
        "screen" => {
            check_display(context, &machine, key)?;
            if !SCREENS.contains(&value) {
                return Err(Failure(format!("The screen size must be one of {}.", SCREENS.join(", "))));
            }
            if machine.macos() {
                machine.set_macos_screen_size(value);
            } else {
                value.clone_into(&mut machine.screen);
            }
        }
        "refresh" => {
            check_display(context, &machine, key)?;
            let hz = read_refresh(value)?;
            if machine.macos() {
                if !macos_rates(&machine.screen).contains(&hz) {
                    let rates = macos_rates(&machine.screen)
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(Failure(format!("Available rates for {} are {rates} Hz.", machine.screen)));
                }
                machine.macos_refresh_hz = Some(hz);
            } else {
                machine.refresh_hz = hz;
            }
        }
        "network" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            let mode = Mode::ALL.iter().find(|mode| mode.name().eq_ignore_ascii_case(value));
            let mode = mode.ok_or_else(|| Failure::new("The network is nat, none or bridged."))?;
            set_network(context, &mut machine, *mode)?;
            return said(out, key, mode.name());
        }
        "passt" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            if machine.network_mode != Mode::Nat {
                return Err(Failure::new("passt is for the NAT network."));
            }
            let wanted = on_or_off(key, value)?;
            if wanted && !passt_installed() {
                return Err(Failure::new("passt is not installed."));
            }
            machine.passt = wanted;
        }
        VIRTIO_NET => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            if machine.kind != Kind::Plain {
                return Err(Failure::new(VIRTIO_NET_IS_PLAIN));
            }
            machine.virtio_net = on_or_off(key, value)?;
        }
        VIRTIO_DISK => {
            only_for_windows(&machine, key)?;
            must_be_off(context, &machine)?;
            if machine.installing || machine.throwaway {
                return Err(Failure::new(
                    "The disk of a throwaway, or of one still to install, stays where it is.",
                ));
            }
            let says = if on_or_off(key, value)? {
                crate::actions::allow_virtio(context, &machine)?;
                "A start moves its disk to virtio once Windows is ready for it."
            } else {
                crate::actions::leave_virtio(context, &machine)?;
                if machine.virtio_disk {
                    "Its next start moves its disk to NVMe, and no start moves it to virtio again."
                } else {
                    "Its disk is not on virtio, and no start moves it there."
                }
            };
            return Ok(writeln!(out, "{says}")?);
        }
        "bridge" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            set_bridge(context, &mut machine, value)?;
            return said(out, key, value);
        }
        "only-through" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            if machine.network_mode != Mode::Nat {
                return Err(Failure::new("only-through is for the NAT network."));
            }
            let name = if value.eq_ignore_ascii_case("off") { "" } else { value };
            set_only_through(context, &mut machine, name)?;
            return said(out, key, value);
        }
        "dns" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            let address = if value.eq_ignore_ascii_case("auto") { "" } else { value };
            set_dns(context, &mut machine, address)?;
            return said(out, key, value);
        }
        backend::SETTING => {
            must_be_off(context, &machine)?;
            return backend::set(context, &machine, value, out);
        }
        "vendor-id" => {
            only_for_windows(&machine, key)?;
            return try_vendor_again(context, &machine, value, out);
        }
        "throwaway" => {
            crate::throwaway::set_throwaway(context, &mut machine, on_or_off(key, value)?)?;
            return said(out, key, value);
        }
        "share" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            let folder = if value.eq_ignore_ascii_case("none") { "" } else { value };
            if let Some(problem) = share_problem(context, folder) {
                return Err(Failure(problem));
            }
            folder.clone_into(&mut machine.share);
        }
        "share-read-only" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            machine.share_read_only = on_or_off(key, value)?;
        }
        drive::SETTING => {
            only_for_windows(&machine, key)?;
            return drive::set(context, &mut machine, value, out);
        }
        "backing-files" => {
            must_be_off(context, &machine)?;
            let files: Vec<PathBuf> = match value {
                "none" => Vec::new(),
                named => std::env::split_paths(named).map(std::path::absolute).collect::<io::Result<_>>()?,
            };
            machine.backing_files = chain_to_record(Path::new(&machine.disk), &files)?;
        }
        "iso" => {
            if value.eq_ignore_ascii_case("none") {
                crate::library::eject(context, &mut machine)?;
            } else {
                crate::extra_disks::mount_iso(context, &mut machine, value)?;
            }
            return said(out, key, value);
        }
        other => {
            let known = SETTINGS.join(", ");
            return Err(Failure(format!("There is no setting called {other}. They are {known}.")));
        }
    }
    machine.save(context)?;
    if machine.kind == Kind::Windows && matches!(key, "screen" | "refresh") {
        apply_display(context, &machine, out)?;
    }
    said(out, key, value)?;
    if matches!(key, "auto-snapshot" | START_SNAPSHOTS) && machine.throwaway {
        writeln!(out, "It has no effect while Throwaway is on, as a throwaway starts clean each time.")?;
    }
    Ok(())
}

fn protocol_of(word: &str) -> Result<Protocol> {
    let found = Protocol::ALL.iter().find(|protocol| protocol.word().eq_ignore_ascii_case(word));
    found.copied().ok_or_else(|| Failure::new("The protocol is tcp or udp."))
}

pub(super) fn forward(
    context: &Context,
    mut machine: Machine,
    change: &Forwarding,
    out: &mut dyn Write,
) -> Result<()> {
    not_for_ubuntu(&machine)?;
    must_be_off(context, &machine)?;
    match change {
        Forwarding::Add { protocol, host, guest } => {
            let item = read_forward(context, &machine, protocol_of(protocol)?, host, guest)?;
            add_forward(context, &mut machine, item)?;
            Ok(writeln!(out, "Forwarded {}.", item.text())?)
        }
        Forwarding::Remove { protocol, host, guest } => {
            let (Some(host), Some(guest)) = (read_port(host), read_port(guest)) else {
                return Err(Failure::new("Ports must be whole numbers from 1 to 65535."));
            };
            let item = Forward::new(protocol_of(protocol)?, host, guest);
            if !machine.forwards.contains(&item) {
                return Err(Failure(format!("{} is not forwarded.", item.text())));
            }
            remove_forward(context, &mut machine, &item)?;
            Ok(writeln!(out, "Removed the forward {}.", item.text())?)
        }
    }
}

pub(super) fn line(out: &mut dyn Write, key: &str, value: &dyn Display) -> Result<()> {
    Ok(writeln!(out, "{key:<9} {value}")?)
}

fn switch(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The display driver as the settings page says it, in a few words. Going back to a snapshot puts
/// back what its disk had, so this is how to check one from a terminal.
fn driver_text(context: &Context, machine: &Machine) -> String {
    let state = read_state(context, machine);
    match state.driver {
        Driver::Installed if state.restart_owed => "in Windows, from its next restart".to_owned(),
        Driver::Installed => "in Windows".to_owned(),
        Driver::Failed if state.reason.is_empty() => "taken out, as it failed".to_owned(),
        Driver::Failed => format!("taken out, as it failed: {}", state.reason),
        Driver::Absent if machine.starts_from_drive() => "none seen in the drive's Windows yet".to_owned(),
        Driver::Absent if DriverPackage::find(context).is_some() => "goes in at the next start".to_owned(),
        Driver::Absent => "none in this build".to_owned(),
    }
}

/// The vendor and device number the next start shows Windows, and whose they are.
fn vendor_text(context: &Context, machine: &Machine) -> String {
    let identity = read_identity(context, machine);
    let shown = identity.shown.identity(machine);
    let whose = match identity.shown {
        Shown::Microsoft => "Microsoft's".to_owned(),
        Shown::Maker => format!("{}'s", maker_name(machine)),
    };
    let restart = if identity.restarts_windows() { ", and Windows restarts once on it" } else { "" };
    format!("{:04x}:{:04x}, {whose}{restart}", shown.vendor, shown.device)
}

pub(super) fn show(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    line(out, "name", &machine.name)?;
    line(out, "id", &machine.id)?;
    line(out, "folder", &machine.folder(context).display())?;
    if machine.entire_cpu() {
        let cores = format!("follow this PC (Use the entire CPU is on; {} when it is off)", machine.cores);
        line(out, "cores", &cores)?;
    } else {
        line(out, "cores", &machine.cores)?;
    }
    line(out, "ram", &machine.ram_label())?;
    if machine.uses_startup_ram() {
        line(out, "ram-manual", &format!("{} GiB", machine.ram_gib))?;
        if let Some((slot, qemu)) = crate::processes::running_machine(context, machine) {
            if let Some(gib) = qemu.boot_ram_gib() {
                line(out, "ram-this-run", &format!("{gib} GiB"))?;
            }
            if let Some(mib) = qemu.ram_grant_mib(context, slot) {
                line(out, "ram-current", &format!("{mib} MiB"))?;
            }
        } else if must_be_off(context, machine).is_ok()
            && let Ok(plan) = crate::startup_ram::budget(context, machine)
        {
            line(out, "ram-start-now", &format!("{} GiB", plan.initial_gib))?;
            line(out, "ram-start-limit", &format!("{} GiB", plan.capacity_gib))?;
            line(out, "ram-ceiling", &format!("{} GiB", plan.ceiling_gib))?;
        }
    }
    let then = if is_made_for_native(context, machine) { ", and native once it is installed" } else { "" };
    line(out, backend::SETTING, &format!("{}{then}", machine.vmm_backend.as_str()))?;
    if let Some(old) = crate::old_disk::old_disk(context, machine) {
        line(out, "old-disk", &old.kept.disk)?;
    }
    let has = profile::matching(machine, &profile::pc(context, machine));
    line(out, PROFILE, &has.map_or("custom".to_owned(), |which| which.name().to_lowercase()))?;
    if machine.kind != Kind::Linux {
        let kept = match machine.start_snapshots {
            _ if machine.throwaway => "none, as it's a throwaway".to_owned(),
            _ if machine.starts_from_drive() => drive::NOT_USED.to_owned(),
            0 => "off".to_owned(),
            1 => "before every start, keeping the last one".to_owned(),
            kept => format!("before every start, keeping the last {kept}"),
        };
        line(out, START_SNAPSHOTS, &kept)?;
    }
    if machine.macos() && crate::macos_part::supports_display_modes(&context.paths) {
        line(out, "screen", &machine.screen)?;
        line(out, "refresh", &format!("{} Hz", machine.screen_refresh_hz()))?;
    }
    drive::show(context, machine, out)?;
    if machine.kind == Kind::Windows {
        // What a start does to an image's Windows, and never to one on a drive of this PC.
        let done_to_windows = |value: &str| {
            if machine.starts_from_drive() { drive::NOT_USED.to_owned() } else { value.to_owned() }
        };
        let cap =
            if machine.vram_gib == 0 { "no cap".to_owned() } else { format!("{} GiB", machine.vram_gib) };
        line(out, "vram", &cap)?;
        line(out, "screen", &machine.screen)?;
        line(out, "refresh", &format!("{} Hz", machine.refresh_hz))?;
        line(out, "sound", &switch(machine.sound))?;
        line(out, "microphone", &switch(machine.sound && machine.microphone))?;
        line(out, "window-speed", &done_to_windows(switch(machine.window_speed())))?;
        let auto =
            if machine.throwaway { "none, as it's a throwaway" } else { switch(machine.auto_snapshot_on()) };
        line(out, "auto-snapshot", &done_to_windows(auto))?;
        let disk = match (machine.virtio_disk, crate::actions::virtio_disk_is_leaving(context, machine)) {
            (true, true) => "on, and off from its next start",
            (on, _) => switch(on),
        };
        line(out, VIRTIO_DISK, &done_to_windows(disk))?;
        if machine.windows_maker() == Some(GpuMaker::Nvidia) {
            line(out, "dlss", &done_to_windows(switch(machine.nvapi_wrapper())))?;
            line(out, STREAM_CLOCKS, &switch(machine.stream_clocks()))?;
        }
        if machine.has_gpu() {
            line(out, "display-driver", &driver_text(context, machine))?;
            line(out, "vendor-id", &done_to_windows(&vendor_text(context, machine)))?;
        }
        let access = read_access(context, machine);
        for service in Service::ALL {
            line(out, service.key(), &done_to_windows(access.get(service).map_or("not set", switch)))?;
        }
        let app_windows = switch(crate::app_windows::is_on(context, machine));
        line(out, crate::app_windows::SETTING, &done_to_windows(app_windows))?;
        let remote_view = switch(crate::remote_view::allowed(context, machine));
        line(out, crate::remote_view::SETTING, &done_to_windows(remote_view))?;
        let lean = match crate::lean::state_text(context, machine) {
            _ if !crate::lean::is_lean(context, machine) => "off".to_owned(),
            Some(done) => format!("on. {done}"),
            None => "on".to_owned(),
        };
        line(out, "lean", &done_to_windows(&lean))?;
        line(out, "defender", &done_to_windows(&crate::scan_exclusions::show_text(context, machine)))?;
    }
    line(out, "start-unjailed", &switch(machine.start_without_jail))?;
    line(out, "allow-mcp", &switch(machine.allow_mcp))?;
    let pause_settings = crate::pause::read_settings(context, machine);
    line(out, "on-close", &pause_settings.on_close.name())?;
    line(out, "pause-on-sleep", &switch(pause_settings.pause_on_sleep))?;
    line(out, "idle-action", &pause_settings.idle_action.name())?;
    line(out, "idle-minutes", &pause_settings.idle_minutes)?;
    line(out, "throwaway", &switch(machine.throwaway))?;
    if machine.kind == Kind::Plain {
        line(out, VIRTIO_NET, &switch(machine.virtio_net))?;
    }
    if machine.kind != Kind::Linux {
        line(out, "network", &machine.network_mode.name())?;
        if machine.network_mode == Mode::Nat {
            line(out, "passt", &switch(machine.passt))?;
            let through = if machine.only_through.is_empty() { "off" } else { &machine.only_through };
            line(out, "only-through", &through)?;
            let dns = if machine.dns.is_empty() { "auto" } else { &machine.dns };
            line(out, "dns", &dns)?;
        }
        if machine.network_mode == Mode::Bridged {
            line(out, "bridge", &machine.bridge)?;
        }
        let share = if machine.share.is_empty() { "none" } else { &machine.share };
        line(out, "share", &share)?;
        if !machine.share.is_empty() {
            line(out, "share-read-only", &switch(machine.share_read_only))?;
            if machine.kind != Kind::Windows {
                let key = crate::agent::share_key(context, machine)?;
                line(out, "share-address", &crate::agent::share_address(&key))?;
            }
        }
        let forwards: Vec<String> = machine.forwards.iter().map(Forward::text).collect();
        line(out, "forwards", &if forwards.is_empty() { "none".to_owned() } else { forwards.join(", ") })?;
    }
    if !machine.iso.is_empty() {
        line(out, "iso", &machine.iso)?;
    }
    if !machine.extra_disks.is_empty() {
        let paths: Vec<&str> = machine.extra_disks.iter().map(|disk| disk.path.as_str()).collect();
        line(out, "extra-disks", &paths.join(":"))?;
    }
    if !machine.backing_files.is_empty() {
        let files: Vec<&str> = machine.backing_files.iter().map(|file| file.path.as_str()).collect();
        line(out, "backing-files", &files.join(":"))?;
    }
    if let Some(recipe) = crate::recipe::summary(context, machine) {
        line(out, "recipe", &recipe)?;
    }
    if machine.installing {
        writeln!(out, "Its install has not finished.")?;
    }
    if let Some(note) = crate::token_change::refused_note(context, machine) {
        writeln!(out, "{note}")?;
    }
    Ok(())
}
