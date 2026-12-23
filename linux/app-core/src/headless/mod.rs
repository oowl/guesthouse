//! `guesthouse-vm`: the machines from a terminal, with no window. It does what the app's buttons do, by
//! the same calls, so a machine started here is the app's to stop and the other way round.

mod app;
mod apps_page;
mod args;
mod backend;
mod change;
mod copies;
mod disks;
mod drive;
mod host_ram;
mod idle;
mod make;
mod mcp_forwarded;
pub(crate) mod mcp_frames;
mod mcp_guest;
mod mcp_pair;
mod mcp_pointer;
mod mcp_screen;
mod open;
mod pause;
mod pick;
mod plain;
mod plugins;
mod programs;
mod recipes;
mod setup;
mod share;
mod snapshots;
mod standalone;
mod steps;
#[cfg(test)]
mod tests;
mod windows;

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::log::read_log;
use crate::machine::{Kind, Machine, load_all};
use crate::network::{self, InUse};
use crate::network_settings::network_in_use;
use crate::setup::checks::machine_gpu_warning;
use crate::slots;
use crate::tasks::{State, Status, launch, status, still_working};
use args::{Command, parse};
use pick::find;
use std::fmt;
use std::io::{self, Write};
use std::time::Duration;
use steps::Steps;

pub use apps_page::look;
pub use open::{
    Opened, Opening, StartViewer, ViewerProcess, open_program, open_staged, runs, turn_on, wait_screen_closed,
};

/// How often a running task is looked at.
const POLL: Duration = Duration::from_millis(300);
const LOG_LINES: usize = 40;

pub const USAGE: &str = "usage: guesthouse-vm COMMAND [MACHINE]

  list [--json]              each machine and what it is doing
  plugins list [MACHINE] [--json]
                             the plugins on this PC, and with a machine, whether each is on for it
                             and how it runs
  plugins install ZIP_OR_FOLDER
                             install or replace a plugin from a ZIP or folder
  plugins enable MACHINE PLUGIN [--yes --sha256 HASH]
                             turn a plugin on for a machine. It says what the plugin asks for and
                             the SHA-256 of its folder, and goes ahead only with --yes and that
                             SHA-256. A running machine starts it at once
  plugins disable MACHINE PLUGIN
                             turn it off for the machine, which ends it if the machine runs
  plugins set MACHINE PLUGIN KEY VALUE
                             set one of a plugin's settings, for the machine or for every machine
                             as the setting says. A running machine's plugin is told at once
  plugins remove PLUGIN [--yes]
                             take one of your plugins off every machine and delete it
  plugins logs MACHINE PLUGIN
                             where the plugin's program writes on a machine, and the end of it
  status MACHINE             one machine in full
  start MACHINE [--no-wait]  start it, saying each step until it is ready
  stop MACHINE               ask the guest to shut down, and wait for it
  off MACHINE                cut the power, as Force Off does
  pause MACHINE              hold a running machine where it is. The video memory of a Windows machine
                             moves into this PC's RAM meanwhile, if there is room
  continue MACHINE           let a paused machine go on
  log MACHINE                where the log is, and the end of it
  command MACHINE            what would start it beside your own QEMU or libvirt, printed
  snapshots MACHINE          its snapshots, and which ones Guesthouse took by itself
  take-snapshot MACHINE NAME keep its disk and firmware settings as they are now, by that name
  go-back MACHINE [SNAPSHOT] [--yes]
                             back to a snapshot, by its name or its tag, or with none after a
                             start that failed, back to the one taken before it
  delete-snapshot MACHINE SNAPSHOT [--yes]
                             delete a snapshot, by its name or its tag
  idle MACHINE [--minutes N] read how busy a running machine is, and say if it would count as
                             idle. It changes nothing
  windows MACHINE [--json]   the app windows of a running Windows guest that has app-windows on, a
                             line each, or with --json the helper's own layout. If the helper in the
                             guest is not running, it is started for the look and ended after
  app MACHINE PROGRAM [--start-menu]
                             start a program in a running Windows guest that has app-windows on, by
                             its path or name in the guest, such as C:\\Windows\\notepad.exe, or with
                             --start-menu by the id of a Start menu program from apps. The helper is
                             started if it is not running, and left running. guesthouse --app
                             MACHINE PROGRAM does this and the rest in one step: it starts the
                             machine if it is off and opens the window viewer
  apps MACHINE               the Start menu programs of a running Windows guest that has app-windows
                             on. Store apps such as Notepad and Calculator are not in it, and are
                             started by name or path
  launcher MACHINE list|add PROGRAM|remove PROGRAM
                             the machine's programs in this desktop's menu, one entry each, which
                             start with guesthouse --app. add takes a Start menu id or name, or a
                             program's path or name. The entries go when the machine is removed
  allow-mcp                  (via set MACHINE allow-mcp on|off)
  mcp-screen MACHINE         local stdio screenshot & input handler for ruxn-mcp
  mcp-pair MACHINE [SECONDS] open pairing for a machine whose remote view is on, for ruxn-mcp: a
                             line of JSON for each change, and accept, decline or close on its
                             input. It stays until the pairing is over
  share                      how each card with a running machine is shared, as the library
                             page shows it. It changes nothing
  host-ram [desktop|server]  how much RAM this PC keeps from its machines: a quarter with at least
                             6 GiB as a desktop, which it is until told otherwise, or a tenth with
                             at least 3 GiB as a server that only runs machines. With no word it
                             says which it is

  new NAME --iso PATH [--kind windows|ubuntu|plain] [--disk GIB] [--disk-folder PATH]
                             [--cores N] [--ram GIB] [--user NAME] [--amd-card PCI]
                             [--amd-driver PATH] [--intel-driver PATH]
                             [--remote-desktop on|off] [--ssh on|off]
                             [--set-up-for RECIPE [--yes]] [--lean on|off]
                             [--skip-scanning on|off] [--windows-server-index INDEX]
                             [--backend native|qemu]
                             --windows-server-index opts into experimental GPU-PV for a specific
                             x64 Windows Server 2025 Desktop Experience image (Standard or Datacenter).
                             Use media that installs without a product key. GPU support is unverified.
                             --backend native has guesthouse-vmm run it, with a raw disk, and not QEMU.
                             It is experimental. Windows installs on QEMU and moves by itself at the end.
                             It runs no Ubuntu machines yet
  new NAME --kind macos [--disk GIB] [--cores N] [--ram GIB]
  new NAME --kind android [--iso IMAGE] [--play on|off] [--disk GIB] [--cores N] [--ram GIB]
  install MACHINE [--no-wait]
                             run the install of a Windows or Ubuntu machine
  remove MACHINE [--yes]     delete it, or forget it if its disk is elsewhere
  recipes                    the recipes a machine can be set up for
  recipe MACHINE [--no-wait] run a machine's recipe steps again, in the running guest
  duplicate MACHINE [--name NAME] [--throwaway [--delete-when-stopped]] [--no-wait]
                             a copy of a machine that is off, with its own disk.
                             A throwaway starts clean each time, and one made with
                             --delete-when-stopped is deleted once it has run and stopped
  refresh-clean MACHINE      for a throwaway that is off: start it once with its changes kept, so
                             the start brings NVIDIA's driver in it up to this PC's, shut it down,
                             and make that its clean state. If that fails, the old one stays
  export MACHINE FILE [--no-wait]
                             the machine in one file, for Guesthouse on another PC
  import FILE [--name NAME]  a machine from such a file
  lean MACHINE [--no-wait]   take out again what lean Windows takes out, in the running guest
  scan-all MACHINE [--no-wait]
                             have Defender scan the folders it was told to leave out again

  show MACHINE               its settings
  set MACHINE SETTING VALUE  cores, ram, vram, screen, refresh, network, passt, bridge, only-through,
                             dns, sound, microphone, share, window-speed, dlss, start-unjailed, remote-desktop, ssh,
                             app-windows, remote-view, auto-snapshot, share-read-only, iso,
                             throwaway, vendor-id, allow-mcp, virtio-net, virtio-disk, backend,
                             on-close, pause-on-sleep, idle-action, idle-minutes, system-drive
                             ram takes a size in GiB or auto for installed Windows guests.
                             only-through is an interface's name, such as wg0, or off. dns is an
                             IPv4 address, or auto. iso is an ISO path, or none. vendor-id takes
                             retry: a Windows machine kept on Microsoft's vendor ID has its card
                             maker's tried again at the next start. on-close is what happens to
                             the machine when its window or the app closes: default, keep, pause or
                             shutdown. pause-on-sleep on pauses it while this PC sleeps, if the app
                             is open. idle-action is what happens to a Windows machine nobody has
                             used for idle-minutes (5 to 1440): off, pause or shutdown. system-drive
                             has a Windows machine that is off start from a whole drive of this PC,
                             by its name in /dev/disk/by-id or a path to it, or none for its image
                             virtio-disk off has a Windows machine's next start move its disk from
                             virtio to NVMe, which a change of its backend needs
                             backend is native or qemu: the machine's disks are written again in the
                             format that one takes, and the ones there are stay
  old-disk MACHINE [go-back|forget] [--yes]
                             what a machine keeps from before its last change of backend: say it, go
                             back to it, or forget it. Its disks stay, for you to delete
  forward MACHINE add|remove tcp|udp HOST GUEST
                             a port on this PC that reaches a port in the guest
  disk MACHINE list|add GIB [--folder PATH]|attach PATH|grow PATH GIB|remove PATH [--delete]
                             extra virtual disks of a machine that is off, qcow2 ones on QEMU and
                             raw ones on the native backend

  setup [--driver PATH] [--card PCI]
                             the first-run setup for GPU machines

MACHINE is a machine's id, or its name in any case.";

/// Why a command did not happen. A mistake in the words typed is told apart, as it ends with the usage.
#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Usage(String),
    Failed(Failure),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(text) => f.write_str(text),
            Self::Failed(failure) => f.write_str(&guesthouse_basics::text::shown(&failure.to_string(), true)),
        }
    }
}

impl From<Failure> for Problem {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// Runs what the words ask, writing what a person should read to `out`.
pub fn run(context: &Context, arguments: &[String], out: &mut dyn Write) -> std::result::Result<(), Problem> {
    let mut plain = plain::Plain(out);
    let out: &mut dyn Write = &mut plain;
    match parse(arguments)? {
        Command::Help => writeln!(out, "{USAGE}")?,
        Command::Plugins(change) => plugins::run(context, &change, out)?,
        Command::List { json } => list(context, json, out)?,
        Command::Share => share::run(context, out)?,
        Command::HostRam(word) => host_ram::run(context, word, out)?,
        Command::McpScreen(name) => mcp_screen::run(context, &find(context, name)?)?,
        Command::McpPair { machine, seconds } => mcp_pair::run(context, &find(context, machine)?, seconds)?,
        Command::Status(name) => show_status(context, &find(context, name)?, out)?,
        Command::Show(name) => change::show(context, &find(context, name)?, out)?,
        Command::Start { name, wait } => start(context, &find(context, name)?, wait, out)?,
        Command::Install { name, wait } => make::install(context, &find(context, name)?, wait, out)?,
        Command::Recipes => recipes::show_all(context, out)?,
        Command::RunRecipe { name, wait } => recipes::run_again(context, &find(context, name)?, wait, out)?,
        Command::Lean { name, wait } => recipes::lean_again(context, &find(context, name)?, wait, out)?,
        Command::ScanAll { name, wait } => recipes::scan_all(context, &find(context, name)?, wait, out)?,
        Command::Stop(name) => stop(context, &find(context, name)?, "stop", out)?,
        Command::Pause(name) => pause::pause(context, &find(context, name)?, out)?,
        Command::Continue(name) => pause::go_on(context, &find(context, name)?, out)?,
        Command::RefreshClean(name) => snapshots::refresh_clean(context, &find(context, name)?, out)?,
        Command::Off(name) => stop(context, &find(context, name)?, "force", out)?,
        Command::Log(name) => show_log(context, &find(context, name)?, out)?,
        Command::Idle { name, minutes } => idle::run(context, &find(context, name)?, minutes, out)?,
        Command::Windows { name, json } => windows::run(context, &find(context, name)?, json, out)?,
        Command::App { name, program, start_menu } => {
            app::run(context, &find(context, name)?, program, start_menu, out)?
        }
        Command::Apps(name) => programs::apps(context, &find(context, name)?, out)?,
        Command::Launcher { name, action, program } => {
            programs::launcher(context, &find(context, name)?, action, program, out)?
        }
        Command::Standalone(name) => standalone::command(context, &find(context, name)?, out)?,
        Command::New { name, options } => make::new_machine(context, name, &options, out)?,
        Command::Set { name, key, value } => change::set(context, find(context, name)?, key, value, out)?,
        Command::Forward { name, change } => change::forward(context, find(context, name)?, &change, out)?,
        Command::Disk { name, change } => disks::run(context, find(context, name)?, &change, out)?,
        Command::Setup { driver, card } => setup::setup(context, driver, card, out)?,
        Command::Remove { name, yes } => make::remove(context, &find(context, name)?, yes, out)?,
        Command::Snapshots(name) => snapshots::list(context, &find(context, name)?, out)?,
        Command::GoBack { name, snapshot: None, yes } => {
            snapshots::go_back(context, &find(context, name)?, yes, out)?
        }
        Command::GoBack { name, snapshot: Some(snapshot), yes } => {
            snapshots::go_back_to(context, &find(context, name)?, snapshot, yes, out)?
        }
        Command::TakeSnapshot { name, snapshot } => {
            snapshots::take(context, &find(context, name)?, snapshot, out)?
        }
        Command::DeleteSnapshot { name, snapshot, yes } => {
            snapshots::delete(context, &find(context, name)?, snapshot, yes, out)?
        }
        Command::OldDisk { name, change, yes } => {
            backend::old(context, &find(context, name)?, change, yes, out)?
        }
        Command::Duplicate { name, copy, throwaway, delete, wait } => {
            let source = find(context, name)?;
            copies::duplicate(context, &source, copies::Copy { name: copy, throwaway, delete }, wait, out)?
        }
        Command::Export { name, file, wait } => {
            copies::export(context, &find(context, name)?, file, wait, out)?
        }
        Command::Import { file, name } => copies::import(context, file, name, out)?,
    }
    Ok(())
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Windows => "windows",
        Kind::Plain => "plain",
        Kind::Linux => "linux",
    }
}

/// The state as the app's row opens its subtitle, with the step while there is one.
fn state_text(found: &Status) -> String {
    if found.step.is_empty() {
        found.state.name().to_owned()
    } else {
        format!("{}: {}", found.state.name(), found.step)
    }
}

fn list(context: &Context, json: bool, out: &mut dyn Write) -> Result<()> {
    crate::duplicate::sweep_abandoned(context);
    let gone = crate::throwaway::delete_finished(context);
    if !json {
        for gone in gone {
            writeln!(out, "{} had run and stopped, and was deleted, as it was made to be.", gone.id)?;
            gone.left.map_or(Ok(()), |left| writeln!(out, "{left}"))?;
        }
    }
    let (machines, unreadable) = load_all(context);
    for machine in &machines {
        pause::reconcile_machine(context, machine);
    }
    if json {
        let items: Vec<serde_json::Value> = machines
            .iter()
            .map(|machine| {
                let st = status(context, machine);
                let remote = crate::remote_view::allowed(context, machine).then(|| {
                    let info = crate::remote_view::info(context, machine);
                    // Where a device reaches it, for whoever makes a link to hand to a person.
                    let (address, fingerprint) = crate::remote_view::reach(context, machine).unzip();
                    serde_json::json!({
                        "port": info.port,
                        "address": address.flatten().map(|address| address.to_string()),
                        "fingerprint": fingerprint.flatten(),
                    })
                });
                serde_json::json!({
                    "id": machine.id,
                    "name": machine.name,
                    "os": kind_word(machine.kind),
                    "running": st.state == State::Running,
                    "paused": st.state == State::Paused,
                    "allow_mcp": machine.allow_mcp,
                    "remote_view": remote,
                })
            })
            .collect();
        writeln!(out, "{}", guesthouse_basics::json_text::compact(&serde_json::Value::Array(items)))?;
        return Ok(());
    }
    let rows: Vec<[String; 4]> = machines
        .iter()
        .map(|machine| {
            let state = state_text(&status(context, machine));
            [machine.name.clone(), machine.id.clone(), kind_word(machine.kind).to_owned(), state]
        })
        .collect();
    let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).max().unwrap_or(0);
    let (names, ids, kinds) = (width(0), width(1), width(2));
    for [name, id, kind, state] in &rows {
        writeln!(out, "{name:names$}  {id:ids$}  {kind:kinds$}  {state}")?;
    }
    if machines.is_empty() && unreadable.is_empty() {
        writeln!(out, "There are no machines yet. They are made in the app.")?;
    }
    for problem in unreadable {
        writeln!(out, "{problem}")?;
    }
    Ok(())
}

fn show_status(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    pause::reconcile_machine(context, machine);
    let found = status(context, machine);
    writeln!(out, "Name:  {}", machine.name)?;
    writeln!(out, "Id:    {}", machine.id)?;
    writeln!(out, "Kind:  {}", kind_word(machine.kind))?;
    writeln!(out, "State: {}", state_text(&found))?;
    if let Some(slot) = found.slot {
        writeln!(out, "Slot:  {slot}")?;
    }
    let notes = [
        &found.error,
        &found.display_problem,
        &found.identity_note,
        &found.jail_note,
        &found.card_note,
        &found.guest_gpu,
    ];
    for note in notes.into_iter().filter(|note| !note.is_empty()) {
        writeln!(out, "{note}")?;
    }
    if let Some(point) = &found.restore_point {
        writeln!(out, "{}", snapshots::offer(&machine.id, point))?;
    }
    // A machine held to one interface that has gone still runs, with no network.
    let in_use = found.slot.and_then(|_| network_in_use(context, machine));
    if in_use == Some(InUse::Cut) {
        writeln!(out, "{}", network::in_use_text(in_use))?;
    }
    Ok(())
}

/// Says each step of the task as the log gets it, until `ended` says it has. A step that comes and goes
/// between two looks is in the log, so it is said all the same.
fn follow(
    context: &Context,
    machine: &Machine,
    steps: &mut Steps,
    out: &mut dyn Write,
    mut ended: impl FnMut() -> bool,
) -> Result<Status> {
    loop {
        let done = ended();
        for step in steps.new_steps() {
            writeln!(out, "{step}")?;
        }
        if done {
            return Ok(status(context, machine));
        }
        context.clock.sleep(POLL);
    }
}

/// Starts the task and, unless told not to, follows it to its end.
fn run_task(
    context: &Context,
    machine: &Machine,
    action: &str,
    wait: bool,
    out: &mut dyn Write,
) -> Result<Option<Status>> {
    run_task_with(context, machine, action, &[], wait, out)
}

/// The same, for an action that takes arguments.
fn run_task_with(
    context: &Context,
    machine: &Machine,
    action: &str,
    arguments: &[String],
    wait: bool,
    out: &mut dyn Write,
) -> Result<Option<Status>> {
    let mut steps = Steps::from_end(context, action);
    let mut task = launch(context, action, machine, arguments, None)?;
    if !wait {
        return Ok(None);
    }
    // A start can go on watching the desktop once it has said it's done.
    let pid = task.id();
    let ended = || !matches!(task.try_wait(), Ok(None)) || !still_working(context, pid);
    follow(context, machine, &mut steps, out, ended).map(Some)
}

/// What a task that ended without a word of its own still owes the person who waited for it.
fn follow_up(found: &Status, said_nothing: String) -> Failure {
    Failure(if found.error.is_empty() { said_nothing } else { found.error.clone() })
}

fn start(context: &Context, machine: &Machine, wait: bool, out: &mut dyn Write) -> Result<()> {
    let name = &machine.name;
    if machine.installing {
        let text = format!("The install of {name} did not finish. Start Over in the app runs it again.");
        return Err(Failure(text));
    }
    let before = status(context, machine);
    match before.state {
        State::Running => return Ok(writeln!(out, "{name} is already running.")?),
        State::Paused => return Err(Failure(format!("{name} is paused. continue lets it go on."))),
        State::Off => {}
        _ => {
            return Err(Failure(format!("{name} is {}.", before.state.name().to_lowercase())));
        }
    }
    if let Some(warning) = machine_gpu_warning(context, machine) {
        writeln!(out, "Note: {warning}")?;
    }
    let Some(found) = run_task(context, machine, "start", wait, out)? else {
        return Ok(writeln!(out, "Starting {name}. status shows how far it is.")?);
    };
    if found.state != State::Running {
        let log = context.paths.log_file();
        let mut failure =
            follow_up(&found, format!("{name} did not start. The log has more: {}", log.display()));
        if let Some(point) = &found.restore_point {
            failure.0 = format!("{} {}", failure.0, snapshots::offer(&machine.id, point));
        }
        return Err(failure);
    }
    if !found.error.is_empty() {
        writeln!(out, "Note: {}", found.error)?;
    }
    Ok(writeln!(out, "{name} is running.")?)
}

/// `stop` asks the guest, and `force` cuts the power. Both leave the machine off.
fn stop(context: &Context, machine: &Machine, action: &str, out: &mut dyn Write) -> Result<()> {
    let name = &machine.name;
    let before = status(context, machine);
    match (before.state, action) {
        (State::Off, _) => return Ok(writeln!(out, "{name} is already off.")?),
        // A paused machine is let go first, so its guest hears the shutdown.
        (State::Running | State::Paused, _) | (_, "force") => {}
        _ => {
            let text = format!("{name} is {}. off turns it off now.", before.state.name().to_lowercase());
            return Err(Failure(text));
        }
    }
    let found = run_task(context, machine, action, true, out)?.unwrap_or_default();
    if found.state != State::Off {
        return Err(follow_up(&found, format!("{name} is still running.")));
    }
    if !found.error.is_empty() {
        writeln!(out, "Note: {}", found.error)?;
    }
    Ok(writeln!(out, "{name} is off.")?)
}

fn show_log(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "Log: {}", context.paths.log_file().display())?;
    if let Some(slot) = status(context, machine).slot {
        let folder = context.run_folder(Some(slots::number(slot)));
        writeln!(out, "Run folder: {}", folder.display())?;
    }
    let text = read_log(context);
    if text.is_empty() {
        return Ok(writeln!(out, "The log is empty.")?);
    }
    writeln!(out, "The log has every machine's lines. The end of it:\n")?;
    let lines: Vec<&str> = text.lines().collect();
    for line in &lines[lines.len().saturating_sub(LOG_LINES)..] {
        writeln!(out, "{line}")?;
    }
    Ok(())
}
