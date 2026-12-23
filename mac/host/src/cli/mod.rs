// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm`: headless CLI for managing Guesthouse machines on macOS.

pub mod args;
mod mcp_screen;
mod ops;
mod settings;

use crate::launch;
use crate::store::{self, Machine};
use crate::{telemetry, updates};
use args::{Command, parse};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const DEFAULT_LOG_LINES: usize = 40;

pub const USAGE: &str = "usage: guesthouse-vm COMMAND [ARGS]

  list [--json]              list machines and current run states
  status MACHINE             detailed state of one machine
  start MACHINE [--no-wait]  start a machine via the agent or detached
  stop MACHINE               ask guest to shut down and wait
  off MACHINE                power off (QMP quit + SIGTERM fallback)
  log MACHINE [--lines N]    print QEMU log tail
  command MACHINE            print the QEMU command line
  new NAME --disk-image IMG --code CODE --vars VARS [--cores N] [--ram GIB]
                             [--disk-folder PATH] [--kind windows|linux]
  remove MACHINE --yes       delete a stopped machine folder
  duplicate MACHINE [--name NAME] [--throwaway [--delete-when-stopped]]
  export MACHINE FILE        export a stopped machine to .guesthouse archive
  import FILE [--name NAME]  import a .guesthouse archive

  snapshots MACHINE          list snapshots
  take-snapshot MACHINE NAME take a new snapshot
  go-back MACHINE [SNAP] --yes
                             restore a snapshot (default: latest auto-snapshot)
  delete-snapshot MACHINE SNAP --yes

  show MACHINE               show saved settings
  allow-mcp                  (via set MACHINE allow-mcp on|off)
  mcp-screen MACHINE         local stdio screenshot & input handler for ruxn-mcp
  set MACHINE KEY VALUE      cores, ram, network, bridge, mac, sound, start-with-pc,
                             auto-snapshot, throwaway, share, share-read-only,
                             share-virtiofs, share-project-files, share-cache-ms,
                             system-disk-virtio, vmm, tpm, secure-boot,
                             remote-desktop, ssh, allow-mcp, disk-flush, pause-on-sleep
  set MACHINE tso on|off|auto
                             a Linux VM's processors in x86's memory ordering, for
                             FEX, from its next start (auto is off)
  set MACHINE pause-on-sleep on|off
                             pause on Mac sleep and resume on wake (default off)
  set MACHINE on-close default|keep|pause|shutdown
  set MACHINE clipboard-to-guest off|command|automatic (default while sharing is on)
  set MACHINE KEY on|off     clipboard, clipboard-to-mac, clipboard-plain-text,
                             clipboard-files-to-guest, clipboard-files-to-mac,
                             clipboard-drag-to-guest, clipboard-drag-to-mac
  set MACHINE disk-flush full|fsync|none
                             default fsync. none ignores flushes and risks data loss
  forward MACHINE add|remove tcp|udp HOST GUEST
  disk MACHINE list|add GIB [--folder PATH]|attach PATH|grow GIB|remove N [--delete]
  disk MACHINE controller N nvme|virtio-blk|virtio-blk-iothread
                             stopped Linux guest, extra disk number from disk list

  idle MACHINE               check guest CPU and session activity
  lean MACHINE               apply Lean Windows debloat to a running guest
  scan-all MACHINE           clear Defender folder exclusions
  usb list [MACHINE]         list host USB devices and attachment state
  usb attach|detach MACHINE ID
  telemetry                  show host memory and the guest RAM each running VM holds
  check-update [--nightly]   check for newer Guesthouse releases

For Linux VirtIO-FS, shut down, choose a share, set share-read-only on, then
share-virtiofs on. Only set share-read-only off to allow changes and deletions
in that folder. While shut down, set share-project-files on|off independently.
Turning it on exposes all dotfiles, including .env and .git, to the guest.
With write access the guest can change Git configuration, hooks, owner
permissions and timestamps. Choosing a folder or switching back to 9p
restores Read Only and turns off Project Files.

MACHINE may be a machine ID or name (case-insensitive).";

/// CLI error distinguishing argument syntax problems from operational failures.
#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Usage(String),
    Failed(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Usage(msg) => writeln!(f, "{msg}\n\n{USAGE}"),
            Problem::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Problem::Failed(error.to_string())
    }
}

/// Executes a `guesthouse-vm` invocation against `machines`, writing output to `out`.
pub fn run(machines: &Path, argv: &[String], out: &mut dyn Write) -> Result<(), Problem> {
    match parse(argv)? {
        Command::Help => writeln!(out, "{USAGE}")?,
        Command::List { json } => list_machines(machines, json, out)?,
        Command::McpScreen(name) => mcp_screen::run(machines, &find_machine(machines, &name)?)?,
        Command::Status(name) => show_status(machines, &find_machine(machines, &name)?, out)?,
        Command::Start { machine, wait } => {
            ops::start(machines, &find_machine(machines, &machine)?, wait, out)?
        }
        Command::Stop(name) => ops::stop(machines, &find_machine(machines, &name)?, false, out)?,
        Command::Off(name) => ops::stop(machines, &find_machine(machines, &name)?, true, out)?,
        Command::Log { machine, lines } => {
            show_log(machines, &find_machine(machines, &machine)?, lines, out)?
        }
        Command::ShowCommand(name) => show_command(&find_machine(machines, &name)?, out)?,
        Command::New { name, options } => settings::new_machine(machines, &name, &options, out)?,
        Command::Remove { machine, yes } => {
            ops::remove(machines, &find_machine(machines, &machine)?, yes, out)?
        }
        Command::Duplicate { machine, name, throwaway, delete_when_stopped } => {
            let m = find_machine(machines, &machine)?;
            ops::duplicate_machine(machines, &m, name.as_deref(), throwaway, delete_when_stopped, out)?;
        }
        Command::Export { machine, file } => {
            ops::export_machine(machines, &find_machine(machines, &machine)?, &file, out)?;
        }
        Command::Import { file, name } => ops::import_machine(machines, &file, name.as_deref(), out)?,
        Command::Snapshots(name) => ops::list_snapshots(machines, &find_machine(machines, &name)?, out)?,
        Command::TakeSnapshot { machine, name } => {
            ops::take_snapshot(machines, &find_machine(machines, &machine)?, &name, out)?;
        }
        Command::GoBack { machine, snapshot, yes } => {
            ops::go_back(machines, &find_machine(machines, &machine)?, snapshot.as_deref(), yes, out)?;
        }
        Command::DeleteSnapshot { machine, snapshot, yes } => {
            ops::delete_snapshot(machines, &find_machine(machines, &machine)?, &snapshot, yes, out)?;
        }
        Command::Show(name) => settings::show(&find_machine(machines, &name)?, out)?,
        Command::Set { machine, key, value } => {
            settings::set(machines, &find_machine(machines, &machine)?, &key, &value, out)?;
        }
        Command::Forward { machine, action } => {
            settings::forward(machines, &find_machine(machines, &machine)?, &action, out)?;
        }
        Command::Disk { machine, action } => {
            settings::disk(machines, &find_machine(machines, &machine)?, &action, out)?;
        }
        Command::Idle { machine, minutes } => {
            ops::idle_check(machines, &find_machine(machines, &machine)?, minutes, out)?;
        }
        Command::Lean(name) => ops::lean_apply(machines, &find_machine(machines, &name)?, out)?,
        Command::ScanAll(name) => ops::scan_all(machines, &find_machine(machines, &name)?, out)?,
        Command::Usb(action) => ops::usb_cmd(machines, &action, out)?,
        Command::Telemetry => telemetry_cmd(machines, out)?,
        Command::CheckUpdate { nightly } => check_update(nightly, out)?,
    }
    Ok(())
}

/// Finds a machine by exact ID or case-insensitive name.
pub(crate) fn find_machine(machines: &Path, name_or_id: &str) -> Result<Machine, Problem> {
    let listing = store::list(machines).map_err(|e| Problem::Failed(e.to_string()))?;
    if let Some(pos) = listing.machines.iter().position(|m| m.id == name_or_id) {
        return Ok(listing.machines.into_iter().nth(pos).expect("position valid"));
    }
    let matches: Vec<usize> = listing
        .machines
        .iter()
        .enumerate()
        .filter_map(|(i, m)| m.name.eq_ignore_ascii_case(name_or_id).then_some(i))
        .collect();
    match matches.len() {
        1 => Ok(listing.machines.into_iter().nth(matches[0]).expect("index valid")),
        0 => Err(Problem::Failed(format!("No machine named `{name_or_id}`."))),
        _ => Err(Problem::Failed(format!("Multiple machines match `{name_or_id}`; pass the machine ID."))),
    }
}

fn list_machines(machines: &Path, json: bool, out: &mut dyn Write) -> Result<(), Problem> {
    let listing = store::list(machines).map_err(|e| Problem::Failed(e.to_string()))?;
    if json {
        let items: Vec<serde_json::Value> = listing
            .machines
            .iter()
            .map(|m| {
                let state = ops::status_state_label(machines, m);
                let remote = m.remote_view.then(|| serde_json::json!({ "port": m.remote_port }));
                serde_json::json!({
                    "id": m.id,
                    "name": m.name,
                    "os": m.kind,
                    "running": state.state.eq_ignore_ascii_case("running"),
                    "state": state.state,
                    "allow_mcp": m.allow_mcp,
                    "remote_view": remote,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string(&items).map_err(|e| Problem::Failed(e.to_string()))?)?;
        return Ok(());
    }
    if listing.machines.is_empty() {
        writeln!(out, "No machines yet.")?;
        return Ok(());
    }
    for m in &listing.machines {
        let state = ops::status_state_label(machines, m);
        writeln!(out, "{:<24} {:<16} {:<10} {}", m.name, m.id, m.kind, state.state)?;
    }
    for skipped in &listing.skipped {
        writeln!(out, "Skipped {}: {}", skipped.folder, skipped.reason)?;
    }
    Ok(())
}

fn show_status(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let st = ops::status_state_label(machines, machine);
    writeln!(out, "Name:     {}", machine.name)?;
    writeln!(out, "ID:       {}", machine.id)?;
    writeln!(out, "Kind:     {}", machine.kind)?;
    writeln!(out, "State:    {}", st.state)?;
    writeln!(out, "Folder:   {}", machine.folder)?;
    writeln!(out, "Disk:     {}", machine.disk)?;
    writeln!(out, "Cores:    {}", machine.cores)?;
    writeln!(out, "RAM:      {} MiB", machine.memory_mb)?;
    Ok(())
}

fn show_log(machines: &Path, machine: &Machine, lines: usize, out: &mut dyn Write) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    let log_path = crate::vmm::backend_for_run_dir(&run_dir).log_file_path(&run_dir);
    writeln!(out, "Log: {}", log_path.display())?;
    let Ok(contents) = fs::read_to_string(&log_path) else {
        writeln!(out, "(no log written yet)")?;
        return Ok(());
    };
    let collected: Vec<&str> = contents.lines().collect();
    let keep = if lines == 0 { DEFAULT_LOG_LINES } else { lines };
    let start = collected.len().saturating_sub(keep);
    for line in &collected[start..] {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "/._-=:,@+".contains(c)) {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

fn find_share_program() -> Option<std::path::PathBuf> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    if crate::environment::isolated() {
        let local = exe_dir?.join(guesthouse_share_core::SHARE_PROGRAM);
        return local.is_file().then_some(local);
    }
    for candidate in [
        exe_dir.map(|d| d.join(guesthouse_share_core::SHARE_PROGRAM)),
        Some(
            std::path::PathBuf::from("/Applications/Guesthouse.app/Contents/MacOS")
                .join(guesthouse_share_core::SHARE_PROGRAM),
        ),
        Some(
            std::path::PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers")
                .join(guesthouse_share_core::SHARE_PROGRAM),
        ),
    ]
    .into_iter()
    .flatten()
    {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let bundled = std::path::PathBuf::from("/Applications/Guesthouse.app/Contents/MacOS")
        .join(guesthouse_share_core::SHARE_PROGRAM);
    let places = crate::tools::Places::on_this_mac(crate::tools::Tool::Share, None, Some(bundled), false);
    crate::tools::locate(crate::tools::Tool::Share, &places).ok().map(|f| f.path)
}

fn populate_share_for_command(machine: &Machine, launch: &mut launch::Launch) -> Result<(), Problem> {
    if launch.shared_folder.is_some() {
        return Ok(());
    }
    let Some(folder) = machine.shared_folder.as_deref().filter(|p| !p.is_empty()) else {
        return Ok(());
    };
    let way = match launch.kind.as_str() {
        launch::LINUX if machine.shared_folder_virtiofs => launch::ShareWay::VirtioFs {
            project_files: machine.shared_folder_project_files,
            cache_ms: machine.shared_folder_virtiofs_cache_ms,
            iothread: true,
        },
        _ if machine.shared_folder_virtiofs => {
            return Err(Problem::Failed("VirtIO-FS requires a Linux guest.".into()));
        }
        launch::LINUX => launch::ShareWay::Virtio9p { mount_tag: launch::SHARE_MOUNT_TAG.to_owned() },
        launch::WINDOWS => {
            let Some(program) = find_share_program() else { return Ok(()) };
            let Ok(key) = crate::share::share_key(Path::new(&machine.folder)) else { return Ok(()) };
            // A standalone QEMU command has no agent to run a socket server.
            launch::ShareWay::WebDav { program, key, socket: false, folders: vec![] }
        }
        _ => return Ok(()),
    };
    launch.shared_folder = Some(launch::SharedFolder {
        path: if matches!(way, launch::ShareWay::VirtioFs { .. }) {
            machine.virtiofs_path(folder).map_err(Problem::Failed)?
        } else {
            folder.into()
        },
        read_only: machine.shared_folder_read_only,
        quarantine: machine.share_quarantine,
        way,
    });
    Ok(())
}

fn show_command(machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let mut launch = machine
        .launch
        .clone()
        .ok_or_else(|| Problem::Failed(format!("{} has no launch configuration.", machine.name)))?;
    populate_share_for_command(machine, &mut launch)?;
    let args = crate::vmm::native::command_args(
        &launch,
        &launch.run_dir,
        launch.kosm_fs_bin.as_deref(),
        launch.kosm_bus_services,
    );
    let quoted: Vec<String> = args.into_iter().map(|a| shell_quote(&a)).collect();
    writeln!(out, "{} \\", crate::vmm::NATIVE_VMM_BINARY)?;
    for (idx, arg) in quoted.iter().enumerate() {
        let suffix = if idx + 1 == quoted.len() { "" } else { " \\" };
        writeln!(out, "  {arg}{suffix}")?;
    }
    Ok(())
}

fn telemetry_cmd(machines: &Path, out: &mut dyn Write) -> Result<(), Problem> {
    let snap = telemetry::collect(machines).map_err(Problem::Failed)?;
    write_telemetry(&snap, out)?;
    Ok(())
}

fn write_telemetry(snap: &telemetry::TelemetrySnapshot, out: &mut dyn Write) -> io::Result<()> {
    let gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
    writeln!(
        out,
        "Host: {} CPUs, {:.1} / {:.1} GiB available",
        snap.host_cpu_count,
        gib(snap.host_available_memory_bytes),
        gib(snap.host_total_memory_bytes)
    )?;
    let running: Vec<_> = snap.machines.iter().filter(|m| m.running).collect();
    let read: Vec<u64> = running.iter().filter_map(|m| m.guest_ram_resident_bytes).collect();
    write!(out, "VMs:  {} MiB allocated", snap.total_guest_allocated_mb)?;
    if !read.is_empty() || running.is_empty() {
        write!(out, ", {:.2} GiB guest RAM resident", gib(read.iter().sum()))?;
    }
    match running.len() - read.len() {
        0 => writeln!(out)?,
        unread => writeln!(out, ", guest RAM of {unread} not read")?,
    }
    let mut has_process_line = false;
    for m in &snap.machines {
        let state = if m.running { "running" } else { "off" };
        write!(out, "  {:<24} {:<8} {} MiB", m.name, state, m.allocated_memory_mb)?;
        match m.guest_ram_resident_bytes {
            Some(bytes) => write!(out, "  {:.2} GiB guest RAM resident", gib(bytes))?,
            None if m.running => write!(out, "  guest RAM not read")?,
            None => {}
        }
        writeln!(out)?;
        let process: Vec<String> =
            [(m.resident_memory_bytes, "VMM RSS"), (m.phys_footprint_bytes, "VMM footprint")]
                .into_iter()
                .filter_map(|(bytes, label)| Some(format!("{:.2} GiB {label}*", gib(bytes?))))
                .collect();
        if !process.is_empty() {
            writeln!(out, "  {:<24} process: {}", "", process.join(", "))?;
            has_process_line = true;
        }
    }
    if has_process_line {
        writeln!(
            out,
            "* macOS can count guest RAM twice here, so more than a VM is set to have is not by itself a leak."
        )?;
    }
    Ok(())
}

/// The version of the app this program is in (`Contents/Helpers/guesthouse-vm` in `Guesthouse.app`),
/// from its `Info.plist`; this crate's own version when it runs outside an app.
fn running_version() -> String {
    let plist = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent()?.parent().map(|contents| contents.join("Info.plist")))
        .filter(|plist| plist.is_file());
    plist
        .and_then(|plist| {
            let out = crate::environment::Child::Tool
                .command("/usr/libexec/PlistBuddy")
                .args(["-c", "Print :CFBundleShortVersionString"])
                .arg(plist)
                .output()
                .ok()?;
            let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            (out.status.success() && !version.is_empty()).then_some(version)
        })
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

fn check_update(nightly: bool, out: &mut dyn Write) -> Result<(), Problem> {
    let version = running_version();
    // A nightly looks for nightlies whether or not --nightly was given, as the app does.
    let nightly = nightly || updates::is_nightly_version(&version);
    let json = updates::check(&version, nightly);
    let parsed: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| Problem::Failed(e.to_string()))?;
    match parsed["state"].as_str() {
        Some("newer") => writeln!(
            out,
            "Update available: {} ({})",
            parsed["version"].as_str().unwrap_or(""),
            parsed["where"].as_str().unwrap_or(updates::WEBSITE)
        )?,
        Some("latest") => writeln!(out, "Guesthouse {version} is up to date.")?,
        _ => writeln!(out, "Could not determine whether a newer version is available.")?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gh-cli-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn run_str(machines: &Path, words: &[&str]) -> Result<String, Problem> {
        let mut buf = Vec::new();
        run(machines, &argv(words), &mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    #[test]
    fn disk_controller_round_trip_and_rejection() {
        use crate::extra_disks::DiskController;
        let dir = scratch();
        let machines = dir.0.join("Machines");
        let folder = machines.join("test");
        fs::create_dir_all(&folder).unwrap();
        for file in ["disk.img", "code.fd", "vars.fd", "data.img"] {
            fs::write(folder.join(file), b"payload").unwrap();
        }
        let config = folder.join(store::MACHINE_FILE);
        let mut settings = serde_json::json!({
            "name":"Test", "kind":"windows", "cores":2, "memory_mb":2048,
            "disk":"disk.img", "firmware_code":"code.fd", "firmware_vars":"vars.fd",
            "extra_disks":[{"path":"data.img","read_only":true,"label":"Data","future":1}]
        });
        fs::write(&config, settings.to_string()).unwrap();
        let change = |n: &str, name: &str| run_str(&machines, &["disk", "test", "controller", n, name]);
        assert!(change("1", "virtio-blk").is_err());
        settings["kind"] = "linux".into();
        fs::write(&config, settings.to_string()).unwrap();
        assert!(change("0", "virtio-blk").is_err());
        assert!(change("2", "virtio-blk").is_err());
        assert!(change("1", "unknown").is_err());
        assert!(run_str(&machines, &["disk", "test", "list"]).unwrap().contains("(nvme)"));
        // A second settings change waits for one that holds the folder, then goes through.
        let held = fs::File::open(&folder).unwrap();
        held.lock().unwrap();
        let waiting = std::thread::spawn({
            let machines = machines.clone();
            move || run_str(&machines, &["disk", "test", "controller", "1", "virtio-blk"]).is_ok()
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!fs::read_to_string(&config).unwrap().contains("virtio-blk"));
        drop(held);
        assert!(waiting.join().unwrap());
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(written["extra_disks"][0]["controller"], "virtio-blk");
        change("1", "virtio-blk-iothread").unwrap();
        let copy = crate::duplicate::duplicate(&machines, "test", "Copy", false).unwrap();
        let archive = dir.0.join("test.guesthouse");
        crate::carry::export(&machines, "test", &archive).unwrap();
        let imported = crate::carry::import(&machines, &archive, None, None).unwrap();
        for id in ["test", &copy, &imported] {
            let m = store::find(&machines, id).unwrap();
            let extra = &m.extra_disks[0];
            assert_eq!(extra.controller, DiskController::VirtioBlkIoThread);
            assert!(extra.read_only);
            assert_eq!(extra.label.as_deref(), Some("Data"));
            assert_eq!(fs::read(&extra.path).unwrap(), b"payload");
            let launch = m.launch.unwrap();
            assert_eq!(launch.extra_disks[0].controller, extra.controller);
        }
        // A copy keeps every key of the entry, a newer version's too.
        let copied: serde_json::Value =
            serde_json::from_slice(&fs::read(machines.join(&copy).join(store::MACHINE_FILE)).unwrap())
                .unwrap();
        assert_eq!(copied["extra_disks"][0]["future"], 1);
        assert_eq!(copied["extra_disks"][0]["path"], "extra-1.img");
        change("1", "nvme").unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(config).unwrap()).unwrap(),
            settings
        );
    }

    #[test]
    fn virtiofs_writes_are_explicit_and_limited_to_the_selected_folder() {
        let dir = scratch();
        let machines = dir.0.join("Support/Machines");
        let vm = machines.join("lin");
        let first = dir.0.join("First");
        let second = dir.0.join("Second");
        for folder in [&vm, &first, &second] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(
            vm.join(store::MACHINE_FILE),
            serde_json::json!({
                "name": "lin", "kind": "linux", "cores": 2, "memory_mb": 2048,
                "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
            })
            .to_string(),
        )
        .unwrap();
        let set = |key, value| run_str(&machines, &["set", "lin", key, value]);
        let command = || run_str(&machines, &["command", "lin"]).unwrap();
        let show = || run_str(&machines, &["show", "lin"]).unwrap();
        set("share", first.to_str().unwrap()).unwrap();
        assert!(command().contains("--fs-tag guesthouse-fs") || show().contains("Shared folder:"));
        assert!(set("share-cache-ms", "1000").is_err());
        assert!(set("share-project-files", "on").is_err());
        assert!(set("share-virtiofs", "on").is_err());
        set("share-read-only", "on").unwrap();
        set("share-virtiofs", "on").unwrap();
        assert!(command().contains("guesthouse-vmm") && show().contains("Share VirtIO-FS: on"));
        assert!(show().contains("Share read-only: on"));
        assert!(show().contains("Share cache lifetime: 1000 ms") || set("share-cache-ms", "1000").is_ok());
        assert!(show().contains("Share cache lifetime: 1000 ms"));
        for invalid in ["5001", "-1", "1.5", "abc", "4294967296"] {
            assert!(set("share-cache-ms", invalid).is_err());
        }
        set("share-cache-ms", "5000").unwrap();
        assert!(show().contains("Share cache lifetime: 5000 ms"));
        set("share-cache-ms", "0").unwrap();
        assert!(show().contains("Share cache lifetime: 0 ms"));
        set("share-cache-ms", "1000").unwrap();
        assert!(show().contains("Share cache lifetime: 1000 ms"));
        assert!(show().contains("Share project files: off"));
        assert!(set("share-project-files", "maybe").is_err());
        set("share-project-files", "on").unwrap();
        assert!(show().contains("Share project files: on"));
        assert!(show().contains("Share read-only: on"));
        let run = store::run_folder(&machines, "lin");
        fs::create_dir_all(&run).unwrap();
        let pid = run.join(crate::agent::PID_FILE);
        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&pid, &me).unwrap();
        assert!(set("share-read-only", "off").is_err());
        assert!(set("share-project-files", "off").is_err());
        assert!(set("share-cache-ms", "0").is_err());
        assert!(set("share", second.to_str().unwrap()).is_err());
        assert!(set("share-virtiofs", "off").is_err());
        fs::remove_file(pid).unwrap();

        set("share-read-only", "off").unwrap();
        assert!(show().contains("Share read-only: off"));
        set("share-project-files", "off").unwrap();
        assert!(show().contains("Share project files: off"));
        set("share-project-files", "on").unwrap();
        let previous = store::find(&machines, "lin").unwrap();
        set("share-cache-ms", "0").unwrap();
        set("share", second.to_str().unwrap()).unwrap();
        assert!(store::set_share_read_only(&machines, &previous, false).is_err());
        assert!(store::set_share_project_files(&machines, &previous, true).is_err());
        assert!(show().contains("Share read-only: on"));
        assert!(show().contains("Share project files: off"));
        assert!(show().contains("Share cache lifetime: 1000 ms"));
        assert!(show().contains(&format!("Shared folder:   {}", second.display())));
        set("share-read-only", "off").unwrap();
        assert!(show().contains("Share read-only: off"));
        set("share-read-only", "on").unwrap();
        assert!(show().contains("Share read-only: on"));
        set("share-read-only", "off").unwrap();
        set("share-project-files", "on").unwrap();
        set("share-virtiofs", "off").unwrap();
        assert!(show().contains("Share VirtIO-FS: off"));
        set("share-virtiofs", "on").unwrap();
        assert!(show().contains("Share VirtIO-FS: on"));
    }

    #[test]
    fn cli_end_to_end_new_settings_forward_disk_snapshots_duplicate_remove() {
        let dir = scratch();
        let machines = dir.0.join("Machines");
        let assets = dir.0.join("Assets");
        fs::create_dir_all(&assets).unwrap();
        let disk = assets.join("disk.img");
        let code = assets.join("code.fd");
        let vars = assets.join("vars.fd");
        fs::write(&disk, vec![0u8; 64 * 1024]).unwrap();
        fs::write(&code, b"code").unwrap();
        fs::write(&vars, b"vars").unwrap();

        assert!(run_str(&machines, &["list"]).unwrap().contains("No machines yet."));
        assert!(run_str(&machines, &["help"]).unwrap().contains("usage: guesthouse-vm"));

        let created = run_str(
            &machines,
            &[
                "new",
                "TestBox",
                "--disk-image",
                disk.to_str().unwrap(),
                "--code",
                code.to_str().unwrap(),
                "--vars",
                vars.to_str().unwrap(),
                "--cores",
                "2",
                "--ram",
                "4",
                "--kind",
                "linux",
            ],
        )
        .unwrap();
        assert!(created.contains("Created machine `TestBox`"));

        let listed = run_str(&machines, &["list"]).unwrap();
        assert!(listed.contains("TestBox") && listed.contains("off"));

        run_str(&machines, &["set", "testbox", "tpm", "on"]).unwrap();
        run_str(&machines, &["forward", "testbox", "add", "tcp", "2222", "22"]).unwrap();
        run_str(&machines, &["disk", "testbox", "add", "1"]).unwrap();

        let shown = run_str(&machines, &["show", "testbox"]).unwrap();
        assert!(shown.contains("vTPM 2.0:        on"));
        assert!(shown.contains("tcp 127.0.0.1:2222 -> 22"));
        assert!(shown.contains("Extra disks:     1"));

        let cmd_out = run_str(&machines, &["command", "testbox"]).unwrap();
        assert!(cmd_out.contains("guesthouse-vmm") && cmd_out.contains("--tpm-socket"), "{cmd_out}");

        run_str(&machines, &["take-snapshot", "testbox", "clean"]).unwrap();
        let snaps = run_str(&machines, &["snapshots", "testbox"]).unwrap();
        assert!(snaps.contains("clean"));

        run_str(&machines, &["duplicate", "testbox", "--name", "TestCopy"]).unwrap();
        assert!(run_str(&machines, &["status", "TestCopy"]).unwrap().contains("TestCopy"));

        assert!(run_str(&machines, &["remove", "TestCopy"]).is_err());
        run_str(&machines, &["remove", "TestCopy", "--yes"]).unwrap();
        assert!(run_str(&machines, &["status", "TestCopy"]).is_err());

        run_str(&machines, &["forward", "testbox", "remove", "tcp", "2222", "22"]).unwrap();
        run_str(&machines, &["set", "testbox", "bridge", "en0"]).unwrap();
        run_str(&machines, &["set", "testbox", "network", "bridged"]).unwrap();
        let bridged_show = run_str(&machines, &["show", "testbox"]).unwrap();
        assert!(bridged_show.contains("Network mode:    bridged"));
        assert!(bridged_show.contains("Bridge iface:    en0"));

        let shared = scratch();
        run_str(&machines, &["set", "testbox", "network", "nat"]).unwrap();
        run_str(&machines, &["set", "testbox", "share", shared.0.to_str().unwrap()]).unwrap();
        let share_show = run_str(&machines, &["show", "testbox"]).unwrap();
        assert!(share_show.contains(&format!("Shared folder:   {}", shared.0.display())), "{share_show}");
        let share_cmd = run_str(&machines, &["command", "testbox"]).unwrap();
        assert!(share_cmd.contains("guesthouse-vmm"), "{share_cmd}");
    }

    #[test]
    fn on_close_follows_the_app_until_the_machine_has_its_own_choice() {
        let dir = scratch();
        let machines = dir.0.join("Machines");
        let folder = machines.join("vm");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(store::MACHINE_FILE);
        fs::write(&file, r#"{"name":"Work","kind":"linux","disk":"main.img","cores":2,"memory_mb":2048,"pause_on_sleep":true}"#).unwrap();
        let show = || run_str(&machines, &["show", "vm"]).unwrap();
        assert!(show().contains("On close:        default"));
        for value in ["keep", "pause", "shutdown", "default"] {
            run_str(&machines, &["set", "vm", "on-close", value]).unwrap();
            assert!(show().contains(&format!("On close:        {value}")));
            assert!(show().contains("Pause on sleep:  on"));
        }
        assert!(run_str(&machines, &["set", "vm", "on-close", "force"]).is_err());
    }

    #[test]
    fn pause_on_sleep_is_opt_in_and_keeps_other_settings() {
        let dir = scratch();
        let machines = dir.0.join("Machines");
        let folder = machines.join("vm");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(store::MACHINE_FILE);
        fs::write(
            &file,
            r#"{"name":"Work","kind":"windows","disk":"main.img","cores":2,"memory_mb":2048,"future":17}"#,
        )
        .unwrap();
        let set = |value| run_str(&machines, &["set", "vm", "pause-on-sleep", value]);
        let show = || run_str(&machines, &["show", "vm"]).unwrap();
        assert!(show().contains("Pause on sleep:  off"));
        set("on").unwrap();
        assert!(set("sometimes").is_err());
        assert!(show().contains("Pause on sleep:  on"));
        set("off").unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(saved["future"], 17);
        assert_eq!(saved["pause_on_sleep"], false);
    }

    #[test]
    fn disk_flush_is_saved_per_machine_and_only_applied_to_writable_disks() {
        let dir = scratch();
        let machines = dir.0.join("Machines");
        for kind in ["windows", "linux"] {
            let folder = machines.join(kind);
            fs::create_dir_all(&folder).unwrap();
            let settings = serde_json::json!({
                "name": kind, "kind": kind, "cores": 2, "memory_mb": 2048,
                "disk": "main,disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
                "stick": "stick.img",
                "extra_disks": [{"path":"data.img"}, {"path":"fixed.img", "read_only":true}]
            });
            fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
        }
        let command = |id| run_str(&machines, &["command", id]).unwrap();
        let original = command("linux");
        assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("Disk flush:      fsync"));
        let set = |mode| run_str(&machines, &["set", "linux", "disk-flush", mode]);
        for (mode, flush_arg) in [("full", "--disk-flush \\\n  full"), ("none", "--disk-flush \\\n  none")] {
            let message = set(mode).unwrap();
            assert_eq!(message.contains("Warning"), mode == "none");
            let args = command("linux");
            assert!(args.contains(&format!("--disk-flush \\\n  {mode}")), "{mode}: {args}");
            let _ = flush_arg;
            assert!(!command("windows").contains(&format!("--disk-flush \\\n  {mode}")));
            assert!(
                run_str(&machines, &["show", "linux"]).unwrap().contains(&format!("Disk flush:      {mode}"))
            );
            assert!(matches!(set("bad"), Err(Problem::Usage(_))));
            assert_eq!(command("linux"), args);
        }
        set("fsync").unwrap();
        assert_eq!(command("linux"), original);
    }

    #[test]
    fn telemetry_puts_guest_ram_first_and_marks_the_process_counters_that_count_it_twice() {
        let mut snapshot = telemetry::TelemetrySnapshot {
            host_total_memory_bytes: 32 << 30,
            host_available_memory_bytes: 12 << 30,
            host_cpu_count: 12,
            total_guest_allocated_mb: 16384,
            total_guest_resident_bytes: 14 << 30,
            machines: vec![telemetry::MachineTelemetry {
                id: "linux".into(),
                name: "Fedora".into(),
                kind: "linux".into(),
                running: true,
                allocated_memory_mb: 16384,
                guest_ram_resident_bytes: Some(7 << 30),
                resident_memory_bytes: Some(14 << 30),
                phys_footprint_bytes: Some(26 << 30),
                graphics_memory_bytes: Some(1 << 30),
                frames_published: None,
            }],
        };
        let render = |snap: &telemetry::TelemetrySnapshot| {
            let mut out = Vec::new();
            write_telemetry(snap, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        let reading = render(&snapshot);
        let lines: Vec<&str> = reading.lines().collect();
        assert_eq!(lines[1], "VMs:  16384 MiB allocated, 7.00 GiB guest RAM resident");
        assert!(lines[2].ends_with("running  16384 MiB  7.00 GiB guest RAM resident"), "{reading}");
        assert_eq!(lines[3].trim(), "process: 14.00 GiB VMM RSS*, 26.00 GiB VMM footprint*");
        assert!(lines[4].starts_with("* macOS can count guest RAM twice"));
        assert_eq!(lines.len(), 5);
        snapshot.machines[0].guest_ram_resident_bytes = None;
        let legacy = render(&snapshot);
        assert!(legacy.contains("VMs:  16384 MiB allocated, guest RAM of 1 not read\n"), "{legacy}");
        assert!(!legacy.contains("guest RAM resident"));
        assert!(legacy.contains("16384 MiB  guest RAM not read"));
        assert!(legacy.contains("process: 14.00 GiB VMM RSS*, 26.00 GiB VMM footprint*"));
        let off = &mut snapshot.machines[0];
        (off.running, off.resident_memory_bytes, off.phys_footprint_bytes) = (false, None, None);
        let off = render(&snapshot);
        assert!(!off.contains("not read") && !off.contains("process:") && !off.contains('*'), "{off}");
    }

    #[test]
    fn system_disk_virtio_round_trip_and_rejection() {
        let dir = scratch();
        let machines = dir.0.join("Machines");
        for kind in ["windows", "linux"] {
            let folder = machines.join(kind);
            fs::create_dir_all(&folder).unwrap();
            for file in ["disk.img", "code.fd", "vars.fd"] {
                fs::write(folder.join(file), b"payload").unwrap();
            }
            let settings = serde_json::json!({
                "name": kind, "kind": kind, "cores": 4, "memory_mb": 2048,
                "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
            });
            fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
        }
        assert!(run_str(&machines, &["set", "windows", "system-disk-virtio", "on"]).is_err());
        assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("System disk:     nvme"));
        let before = run_str(&machines, &["command", "linux"]).unwrap();
        assert!(before.contains("--disk-controller") && before.contains("nvme"), "{before}");

        run_str(&machines, &["set", "linux", "system-disk-virtio", "on"]).unwrap();
        assert!(
            run_str(&machines, &["show", "linux"]).unwrap().contains("System disk:     virtio-blk-iothread")
        );
        assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("VMM:             auto"));
        run_str(&machines, &["set", "linux", "vmm", "qemu"]).unwrap();
        assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("VMM:             auto"));
        run_str(&machines, &["set", "linux", "vmm", "guesthouse-vmm"]).unwrap();
        assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("VMM:             guesthouse-vmm"));
        assert!(run_str(&machines, &["set", "linux", "vmm", "invalid"]).is_err());
        run_str(&machines, &["set", "linux", "vmm", "auto"]).unwrap();
        let after = run_str(&machines, &["command", "linux"]).unwrap();
        assert!(after.contains("--disk-controller") && after.contains("virtio"), "{after}");

        // Preserved across duplicate and export/import.
        let copy = crate::duplicate::duplicate(&machines, "linux", "Linux Copy", false).unwrap();
        let archive = dir.0.join("linux.guesthouse");
        crate::carry::export(&machines, "linux", &archive).unwrap();
        let imported = crate::carry::import(&machines, &archive, None, None).unwrap();
        for id in ["linux", &copy, &imported] {
            let m = store::find(&machines, id).unwrap();
            assert!(m.system_disk_virtio, "{id}");
            assert!(m.launch.unwrap().system_disk_virtio, "{id}");
        }

        // Rejected while running.
        let run = store::run_folder(&machines, "linux");
        fs::create_dir_all(&run).unwrap();
        let pid = run.join(crate::agent::PID_FILE);
        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&pid, &me).unwrap();
        assert!(run_str(&machines, &["set", "linux", "system-disk-virtio", "off"]).is_err());
        fs::remove_file(pid).unwrap();

        run_str(&machines, &["set", "linux", "system-disk-virtio", "off"]).unwrap();
        assert_eq!(run_str(&machines, &["command", "linux"]).unwrap(), before);
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(machines.join("linux").join(store::MACHINE_FILE)).unwrap())
                .unwrap();
        assert!(saved.get("system_disk_virtio").is_none());
    }

    #[test]
    fn tso_is_kept_as_chosen_and_the_guest_hears_of_it_only_when_it_is_on() {
        let dir = scratch();
        let machines = dir.0.join("Machines");
        for kind in ["linux", "windows"] {
            let folder = machines.join(kind);
            fs::create_dir_all(&folder).unwrap();
            let settings = serde_json::json!({
                "name": kind, "kind": kind, "cores": 6, "memory_mb": 4096,
                "disk": "main.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd", "future": 17
            });
            fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
        }
        let file = machines.join("linux").join(store::MACHINE_FILE);
        let set = |value| run_str(&machines, &["set", "linux", "tso", value]);
        let check = |mode: &str, saved: Option<bool>| {
            let json: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert_eq!(json["future"], 17);
            assert_eq!(json.get("tso"), saved.map(serde_json::Value::Bool).as_ref());
            let shown = run_str(&machines, &["show", "linux"]).unwrap();
            assert!(shown.contains(&format!("TSO:             {mode}\n")));
            let command = run_str(&machines, &["command", "linux"]).unwrap();
            let enabled = saved == Some(true);
            assert!(command.contains(&format!("--tso \\\n  {}", u8::from(enabled))));
            assert_eq!(command.contains("opt/com.ruxn.guesthouse/tso=1"), enabled);
        };
        check("auto (off)", None);
        set("on").unwrap();
        assert!(matches!(set("maybe"), Err(Problem::Usage(_))));
        check("on", Some(true));
        set("off").unwrap();
        check("off", Some(false));
        set("on").unwrap();
        set("auto").unwrap();
        check("auto (off)", None);

        assert!(!run_str(&machines, &["show", "windows"]).unwrap().contains("TSO:"));
        for mode in ["on", "off", "auto"] {
            assert!(matches!(
                run_str(&machines, &["set", "windows", "tso", mode]),
                Err(Problem::Failed(msg)) if msg.contains("Linux")
            ));
        }
    }
}
