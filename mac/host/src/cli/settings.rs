// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Settings, port forwarding, virtual disk, and machine creation handlers for `guesthouse-vm`.

use crate::cli::Problem;
use crate::cli::args::{DiskAction, ForwardAction, NewOptions};
use crate::clipboard::{self, Switch, ToGuest};
use crate::launch::DiskFlush;
use crate::network::{self, NetworkMode, NetworkSettings, PortForward};
use crate::snapshots::refuse_unless_stopped;
use crate::store::{self, MACHINE_FILE, Machine};
use crate::{auto_snapshot, create, extra_disks, guest_manage, security, sound, startup, throwaway};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn fail(msg: impl Into<String>) -> Problem {
    Problem::Failed(msg.into())
}

fn parse_bool(value: &str, key: &str) -> Result<bool, Problem> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(Problem::Usage(format!("Setting `{key}` expects on or off, got `{value}`."))),
    }
}

pub(crate) fn host_cpu_and_memory_mb() -> (u32, u64) {
    let cores = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(8);
    let mut mem_bytes: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    // SAFETY: reads read-only hw.memsize sysctl into a stack u64.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut mem_bytes as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let mem_mb = if rc == 0 && mem_bytes > 0 { mem_bytes / (1024 * 1024) } else { 16 * 1024 };
    (cores, mem_mb)
}

/// Prints a machine's saved settings (`guesthouse-vm show MACHINE`).
pub fn show(machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    writeln!(out, "Name:            {}", machine.name)?;
    writeln!(out, "ID:              {}", machine.id)?;
    writeln!(out, "Kind:            {}", machine.kind)?;
    writeln!(out, "VMM:             {}", machine.vmm.name())?;
    writeln!(out, "Cores:           {}", machine.cores)?;
    writeln!(out, "RAM:             {} MiB", machine.memory_mb)?;
    writeln!(out, "Disk flush:      {}", machine.disk_flush.name())?;
    if machine.kind == crate::launch::LINUX {
        writeln!(out, "TSO:             {}", machine.tso_choice.map_or("auto (off)", on_off))?;
        writeln!(
            out,
            "System disk:     {}",
            if machine.system_disk_virtio { "virtio-blk-iothread" } else { "nvme" }
        )?;
    }
    writeln!(out, "Network mode:    {}", machine.network.mode.name())?;
    if let Some(mac) = &machine.network.mac {
        writeln!(out, "MAC:             {mac}")?;
    }
    if let Some(iface) = &machine.network.bridge_interface {
        writeln!(out, "Bridge iface:    {iface}")?;
    }
    for fwd in &machine.network.forwards {
        writeln!(out, "Forward:         {} 127.0.0.1:{} -> {}", fwd.protocol.name(), fwd.host, fwd.guest)?;
    }
    let policy = clipboard::policy(&Path::new(&machine.folder).join(MACHINE_FILE));
    writeln!(out, "clipboard-to-guest: {}", policy.clipboard_to_guest.name())?;
    for switch in Switch::ALL {
        writeln!(out, "{}: {}", switch.key().replace('_', "-"), on_off(switch.on(policy)))?;
    }
    writeln!(out, "Sound:           {}", on_off(machine.sound))?;
    writeln!(out, "Start with Mac:  {}", on_off(machine.start_with_pc))?;
    writeln!(out, "On close:        {}", machine.on_close.name())?;
    writeln!(out, "Pause on sleep:  {}", on_off(machine.pause_on_sleep))?;
    writeln!(out, "Allow MCP:       {}", on_off(machine.allow_mcp))?;
    writeln!(out, "Auto-snapshot:   {}", on_off(machine.auto_snapshot))?;
    writeln!(out, "Throwaway:       {}", on_off(machine.throwaway))?;
    writeln!(out, "vTPM 2.0:        {}", on_off(machine.tpm))?;
    writeln!(out, "Secure Boot:     {}", on_off(machine.secure_boot))?;
    writeln!(out, "Shared folder:   {}", machine.shared_folder.as_deref().unwrap_or("none"))?;
    writeln!(out, "Share read-only: {}", on_off(machine.shared_folder_read_only))?;
    if machine.kind == crate::launch::LINUX {
        writeln!(out, "Share VirtIO-FS: {}", on_off(machine.shared_folder_virtiofs))?;
        if machine.shared_folder_virtiofs {
            writeln!(out, "Share project files: {}", on_off(machine.shared_folder_project_files))?;
            writeln!(out, "Share cache lifetime: {} ms", machine.shared_folder_virtiofs_cache_ms)?;
        }
    }
    if let Some(rdp) = machine.remote_desktop {
        writeln!(out, "Remote Desktop:  {}", on_off(rdp))?;
    }
    if let Some(ssh) = machine.ssh {
        writeln!(out, "SSH:             {}", on_off(ssh))?;
    }
    if let Some(df) = &machine.disk_folder {
        writeln!(out, "Disk folder:     {df}")?;
    }
    writeln!(out, "Extra disks:     {}", machine.extra_disks.len())?;
    Ok(())
}

fn on_off(v: bool) -> &'static str {
    if v { "on" } else { "off" }
}

/// Applies one setting change (`guesthouse-vm set MACHINE SETTING VALUE`).
pub fn set(
    machines: &Path,
    machine: &Machine,
    key: &str,
    value: &str,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let (host_cores, host_mem_mb) = host_cpu_and_memory_mb();
    let id = &machine.id;
    match key {
        "clipboard-to-guest" => {
            let mode = serde_json::from_value::<ToGuest>(value.into()).map_err(|_| {
                Problem::Usage("clipboard-to-guest expects off, command or automatic.".into())
            })?;
            clipboard::set_to_guest(machines, id, mode).map_err(fail)?;
        }
        key if key == "clipboard" || key.starts_with("clipboard-") => {
            let switch = Switch::ALL
                .into_iter()
                .find(|s| s.key().replace('_', "-") == key)
                .ok_or_else(|| Problem::Usage(format!("Unknown setting `{key}`.")))?;
            clipboard::set_switch(machines, id, switch, parse_bool(value, key)?).map_err(fail)?;
        }
        "disk-flush" => {
            let mode = serde_json::from_value::<DiskFlush>(value.into())
                .map_err(|_| Problem::Usage("disk-flush expects full, fsync, or none.".into()))?;
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            store::update_settings_json(machines, id, |settings| {
                settings["disk_flush"] = mode.name().into();
                Ok(())
            })
            .map_err(fail)?;
            if mode == DiskFlush::None {
                writeln!(out, "Warning: guest flushes are ignored. A crash can corrupt the disk.")?;
            }
        }
        "cores" => {
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            let cores: u32 =
                value.parse().map_err(|_| Problem::Usage(format!("Invalid cores `{value}`.")))?;
            create::set_hardware(machines, id, cores, machine.memory_mb, host_cores, host_mem_mb)
                .map_err(|errs| fail(errs.join("\n")))?;
        }
        "ram" => {
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            let gib: u64 =
                value.parse().map_err(|_| Problem::Usage(format!("Invalid RAM GiB `{value}`.")))?;
            let mem_mb = gib.saturating_mul(1024);
            create::set_hardware(machines, id, machine.cores, mem_mb, host_cores, host_mem_mb)
                .map_err(|errs| fail(errs.join("\n")))?;
        }
        "network" => {
            let mut next = machine.network.clone();
            next.mode = match value {
                "nat" => NetworkMode::Nat,
                "none" => NetworkMode::None,
                "bridged" => NetworkMode::Bridged,
                _ => return Err(Problem::Usage("network expects nat, none, or bridged.".into())),
            };
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "bridge" => {
            let mut next = machine.network.clone();
            next.bridge_interface =
                if value == "auto" || value == "none" { None } else { Some(value.to_owned()) };
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "mac" => {
            let mut next = machine.network.clone();
            next.mac = if value == "auto" || value == "none" { None } else { Some(value.to_owned()) };
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "sound" => sound::set_enabled(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "start-with-pc" => startup::set_start_with_pc(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "on-close" => {
            let action = store::OnClose::ALL
                .into_iter()
                .find(|action| action.name() == value)
                .ok_or_else(|| Problem::Usage("on-close expects default, keep, pause or shutdown.".into()))?;
            store::set_on_close(machines, id, action).map_err(fail)?;
        }
        "pause-on-sleep" => store::set_pause_on_sleep(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "allow-mcp" => store::set_allow_mcp(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "auto-snapshot" => auto_snapshot::set_enabled(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "throwaway" => throwaway::set_enabled(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "share" => {
            let folder = if value == "none" { None } else { Some(value) };
            store::set_shared_folder(machines, id, folder, machine.shared_folder_read_only).map_err(fail)?;
        }
        "share-virtiofs" => {
            store::set_share_virtiofs(machines, id, parse_bool(value, key)?).map_err(fail)?;
        }
        "share-project-files" => {
            store::set_share_project_files(machines, machine, parse_bool(value, key)?).map_err(fail)?;
        }
        "share-cache-ms" => {
            let ms = value.parse::<u32>().map_err(|_| {
                Problem::Usage(format!(
                    "Setting `{key}` expects a whole number from 0 to {}.",
                    store::MAX_VIRTIOFS_CACHE_MS
                ))
            })?;
            store::set_share_cache_ms(machines, machine, ms).map_err(fail)?;
        }
        "vmm" => {
            let pref = crate::vmm::VmmPreference::parse(value)
                .ok_or_else(|| Problem::Usage("vmm expects auto, qemu, or guesthouse-vmm.".into()))?;
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            store::set_vmm(machines, id, pref).map_err(fail)?;
        }
        "tso" => {
            let choice = if value.eq_ignore_ascii_case("auto") {
                None
            } else {
                let on = parse_bool(value, key);
                Some(on.map_err(|_| Problem::Usage("tso expects on, off, or auto.".into()))?)
            };
            store::set_tso(machines, id, choice).map_err(fail)?;
        }
        "system-disk-virtio" => {
            store::set_system_disk_virtio(machines, id, parse_bool(value, key)?).map_err(fail)?;
        }
        "share-read-only" => {
            let ro = parse_bool(value, key)?;
            store::set_share_read_only(machines, machine, ro).map_err(fail)?;
        }
        "tpm" => {
            security::set_security(machines, id, parse_bool(value, key)?, machine.secure_boot)
                .map_err(fail)?;
        }
        "secure-boot" => {
            security::set_security(machines, id, machine.tpm, parse_bool(value, key)?).map_err(fail)?;
        }
        "remote-desktop" => {
            let msg = guest_manage::set_remote_access(machines, id, Some(parse_bool(value, key)?), None)
                .map_err(fail)?;
            writeln!(out, "{msg}")?;
            return Ok(());
        }
        "ssh" => {
            let msg = guest_manage::set_remote_access(machines, id, None, Some(parse_bool(value, key)?))
                .map_err(fail)?;
            writeln!(out, "{msg}")?;
            return Ok(());
        }
        other => return Err(Problem::Usage(format!("Unknown setting `{other}`."))),
    }
    writeln!(out, "Updated `{key}` for {}.", machine.name)?;
    Ok(())
}

/// Adds or removes a loopback port forward rule.
pub fn forward(
    machines: &Path,
    machine: &Machine,
    action: &ForwardAction,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let mut next: NetworkSettings = machine.network.clone();
    match action {
        ForwardAction::Add { protocol, host, guest } => {
            let rule = PortForward { protocol: *protocol, host: *host, guest: *guest };
            if next.forwards.contains(&rule) {
                return Err(fail("That port forward rule already exists."));
            }
            next.forwards.push(rule);
            network::set_network(machines, &machine.id, next).map_err(|errs| fail(errs.join("\n")))?;
            writeln!(out, "Added {} port forward {host} -> {guest}.", protocol.name())?;
        }
        ForwardAction::Remove { protocol, host, guest } => {
            let before = next.forwards.len();
            next.forwards.retain(|r| !(r.protocol == *protocol && r.host == *host && r.guest == *guest));
            if next.forwards.len() == before {
                return Err(fail("No matching port forward rule was found."));
            }
            network::set_network(machines, &machine.id, next).map_err(|errs| fail(errs.join("\n")))?;
            writeln!(out, "Removed {} port forward {host} -> {guest}.", protocol.name())?;
        }
    }
    Ok(())
}

/// Manages main disk growth and extra disks (`guesthouse-vm disk MACHINE ...`).
pub fn disk(
    machines: &Path,
    machine: &Machine,
    action: &DiskAction,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let id = &machine.id;
    match action {
        DiskAction::List => {
            writeln!(out, "Main disk: {}", machine.disk)?;
            if machine.extra_disks.is_empty() {
                writeln!(out, "No extra disks attached.")?;
            } else {
                for (idx, extra) in machine.extra_disks.iter().enumerate() {
                    let ro = if extra.read_only { " (read-only)" } else { "" };
                    let lbl = extra.label.as_deref().map(|l| format!(" [{l}]")).unwrap_or_default();
                    writeln!(out, "  {}. {}{ro}{lbl} ({})", idx + 1, extra.path, extra.controller.name())?;
                }
            }
        }
        DiskAction::Controller { index, controller } => {
            extra_disks::set_controller(machines, machine, *index, *controller).map_err(fail)?;
            writeln!(out, "Extra disk #{} will use {} on next start.", index + 1, controller.name())?;
        }
        DiskAction::Add { size_gb, folder, label } => {
            let created = extra_disks::create_disk(
                machines,
                id,
                *size_gb,
                folder.as_deref().map(Path::new),
                label.as_deref(),
            )
            .map_err(fail)?;
            writeln!(out, "Created and attached extra disk: {}", created.path)?;
        }
        DiskAction::Attach { path, read_only, label } => {
            let attached =
                extra_disks::attach_disk(machines, id, Path::new(path), *read_only, label.as_deref())
                    .map_err(fail)?;
            writeln!(out, "Attached extra disk: {}", attached.path)?;
        }
        DiskAction::Grow { size_gb } => {
            let bytes = create::grow_disk(machines, id, *size_gb).map_err(fail)?;
            writeln!(out, "Grew main disk to {} GiB ({bytes} bytes).", size_gb)?;
        }
        DiskAction::Remove { index, delete_file } => {
            extra_disks::detach_disk(machines, id, *index, *delete_file).map_err(fail)?;
            writeln!(out, "Removed extra disk #{}.", index + 1)?;
        }
    }
    Ok(())
}

/// Creates a machine from existing disk and UEFI firmware images (`guesthouse-vm new`).
pub fn new_machine(
    machines: &Path,
    name: &str,
    opts: &NewOptions,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    if opts.disk_path.is_none() && opts.iso.is_some() {
        return Err(fail(
            "Creating a fresh OS install from --iso requires the Guesthouse app; pass --disk-image, --code, and --vars to register an existing image from the CLI.",
        ));
    }
    let disk = opts
        .disk_path
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| Problem::Usage("Missing --disk-image PATH.".into()))?;
    let code = opts
        .code
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| Problem::Usage("Missing --code PATH (edk2-aarch64-code.fd).".into()))?;
    let vars = opts
        .vars
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| Problem::Usage("Missing --vars PATH (edk2-arm-vars.fd).".into()))?;

    let (host_cores, host_memory_mb) = host_cpu_and_memory_mb();
    let req = create::NewMachine {
        name: name.to_owned(),
        cores: opts.cores.unwrap_or_else(|| host_cores.clamp(1, 4)),
        memory_mb: opts.memory_mb.unwrap_or(4096),
        disk,
        firmware_code: code,
        firmware_vars: vars,
        disk_folder: opts.disk_folder.as_deref().map(PathBuf::from),
        host_memory_mb,
        host_cores,
    };
    let id = create::create(machines, &req).map_err(|errs| fail(errs.join("\n")))?;
    if let Some(kind) = &opts.kind
        && (kind == "windows" || kind == "linux")
    {
        let _ = store::update_settings_json(machines, &id, |json| {
            json["kind"] = serde_json::Value::String(kind.clone());
            Ok(())
        });
    }
    if opts.remote_desktop.is_some() || opts.ssh.is_some() {
        let _ = guest_manage::set_remote_access(machines, &id, opts.remote_desktop, opts.ssh);
    }
    if opts.lean == Some(true) {
        let folder = machines.join(&id);
        let _ = crate::lean::write_lean(&folder, true);
    }
    let _ = fs::metadata(machines.join(&id).join(MACHINE_FILE));
    writeln!(out, "Created machine `{name}` (id: {id}).")?;
    writeln!(out, "Start it with: guesthouse-vm start {name}")?;
    Ok(())
}
