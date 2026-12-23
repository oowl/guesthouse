// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Library & Overview view-model mapping (`MachineVm`, `InstallProgressVm`, `ResourceMonitorVm`).

use std::time::Duration;

use guesthouse_core::install::plan::{Guest, Step};
use guesthouse_core::install::state::{Choice, InstallInfo, Phase as InstallPhase, StepStatus};
use guesthouse_core::{auto_snapshot, rules};
use guesthouse_state_core::common::State;
use guesthouse_ui::areas::dialogs::PowerAsk;
use guesthouse_ui::model::{
    InstallProgressPhase, InstallProgressVm, InstallStepVm, OverviewBannerVm, PowerEntryVm, ResourceMonitorVm,
};
use guesthouse_ui::{CredentialsVm, GuestKind, MachineIcon, MachineStatus, MachineVm, TabId};

use crate::app::{App, MachineEntry};

/// How long a start takes before Overview says that it is slow.
pub const SLOW_BOOT: Duration = Duration::from_secs(12);

/// Whether an installation's page stands in for the machine's tabs: until it was called off, or has
/// finished and its page was left.
pub fn shows_install_page(app: &App, entry: &MachineEntry) -> bool {
    entry.install.as_ref().is_some_and(|info| match info.state {
        InstallPhase::Cancelled => false,
        InstallPhase::Done => !app.seen_installs.contains(&entry.machine.id),
        _ => true,
    })
}

/// Maps a single `MachineEntry` into `shared/ui`'s `MachineVm`.
pub fn machine_vm(app: &App, entry: &MachineEntry) -> MachineVm {
    let m = &entry.machine;
    let is_windows = m.kind == "windows";
    let live = app.agent_states.get(&m.id);
    // How a failed machine ended, said on its status, card and Activity Log alike.
    let failed = live.filter(|_| entry.state == "failed").and_then(crate::app::crash::failure);
    let install_view = entry
        .install
        .as_ref()
        .filter(|_| shows_install_page(app, entry))
        .map(|info| build_install_vm(app, m.name.as_str(), info));
    // The agent's word for a machine that is being installed is off while files come down, and then
    // running. What it says of a machine that is stopped or has stopped answering goes first.
    let installing = entry.is_installing()
        && matches!(entry.state.as_str(), "installing" | "off" | "stopped" | "starting" | "running");
    let status = match entry.state.as_str() {
        _ if installing => MachineStatus::Installing {
            percent: install_view.as_ref().and_then(|view| view.percent),
            label: "Installing".into(),
        },
        "starting" => MachineStatus::Starting,
        "running" => MachineStatus::Running,
        "paused" => MachineStatus::Paused,
        "unresponsive" => MachineStatus::NeedsSetup { label: "Not responding".into() },
        "stopping" | "stopping_stalled" => MachineStatus::Stopping,
        _ => match &failed {
            Some(note) => MachineStatus::NeedsSetup { label: note.status() },
            None => MachineStatus::Off,
        },
    };

    let busy = entry.is_busy();
    // The core's rules (`rules.rs`): Start for an entry the agent can start (it names its
    // firmware), with the agent there, while off or failed; Show Screen for one with a screen
    // while a process may be up, shutting down included, or always for one run by hand.
    let state = rules::PageState::from_agent(&entry.state);
    let can_start =
        rules::can_start(m.startable, false, app.agent_connected, state) && !entry.is_installing();
    let can_stop = rules::is_alive(state);
    let stop_label = if matches!(entry.state.as_str(), "unresponsive" | "stopping_stalled" | "stopping") {
        "Force Off".into()
    } else {
        "Shut Down".into()
    };
    let can_screen = rules::can_open_screen(m.frames.is_some(), m.startable, state);
    let power_menu = power_menu(state, entry.is_installing());

    let thumb = app.thumbnails.get(&m.id).map(|(_, image)| image.clone());

    let mut banners = Vec::new();
    if entry.state == "stopping_stalled" {
        banners.push(OverviewBannerVm {
            id: "stopping_stalled".into(),
            title: "Shutdown is taking longer than expected".into(),
            detail: "Use Force Off if needed.".into(),
            ..OverviewBannerVm::default()
        });
    } else if matches!(entry.state.as_str(), "running" | "stopping")
        && let Some(why) = &entry.reason
    {
        banners.push(OverviewBannerVm {
            id: "runs_on".into(),
            title: if entry.state == "running" { "Still running" } else { "May not shut down" }.into(),
            detail: why.clone(),
            is_error: true,
            ..OverviewBannerVm::default()
        });
    } else if entry.state == "starting" && entry.starting_since.is_some_and(|t| t.elapsed() >= SLOW_BOOT) {
        banners.push(OverviewBannerVm {
            id: "slow_boot".into(),
            title: "Taking longer than usual to boot".into(),
            detail: "Its log may say what it is waiting for.".into(),
            action_label: "Show Log".into(),
            action_id: "show_run_folder".into(),
            is_error: false,
        });
    }
    if entry.state == "unresponsive" {
        banners.push(OverviewBannerVm {
            id: "monitor_unresponsive".into(),
            title: "Not responding".into(),
            detail: "The machine is still open. Guesthouse will keep checking its status. Forcing it off may lose unsaved work.".into(),
            action_label: "Show Log".into(),
            action_id: "show_run_folder".into(),
            is_error: true,
        });
    }
    if app.resolved_vmm().is_none() {
        banners.push(OverviewBannerVm {
            id: "missing_vmm".into(),
            title: "Hypervisor not found".into(),
            detail:
                "Guesthouse could not find guesthouse-vmm. Reinstall Guesthouse before starting this machine."
                    .into(),
            action_label: "Open Settings…".into(),
            action_id: "open_settings".into(),
            is_error: true,
        });
    }
    if let Some(note) = &failed {
        banners.push(OverviewBannerVm {
            id: "start_failed".into(),
            title: note.heading(),
            detail: note.detail.clone(),
            action_label: "Go Back".into(),
            action_id: "dismiss_failed".into(),
            is_error: true,
        });
    }
    if let Some(note) = live.and_then(crate::app::crash::graphics_banner) {
        banners.push(OverviewBannerVm {
            id: "graphics_restarted".into(),
            title: note.heading(),
            detail: note.detail,
            action_label: "Show Log".into(),
            action_id: "show_graphics_log".into(),
            is_error: false,
        });
    }
    if entry.serial_console_dir().is_some() {
        let detail = if entry.linux_iso().is_some() {
            "If the installer has no picture, try the serial console. \
             After installation, shut down and eject the ISO in Storage."
        } else {
            "Use Terminal to access the guest if it has a serial login prompt."
        };
        banners.push(OverviewBannerVm {
            id: "linux_serial".into(),
            title: "Linux serial console".into(),
            detail: detail.into(),
            action_label: "Open Serial Console".into(),
            action_id: "open_serial".into(),
            is_error: false,
        });
    } else if entry.linux_iso().is_some() {
        banners.push(OverviewBannerVm {
            id: "linux_iso".into(),
            title: "Linux installer ISO attached".into(),
            detail: "After installation, shut down and eject the ISO in Storage. \
                     Start the machine again to boot from disk."
                .into(),
            action_label: "Open Storage".into(),
            action_id: "open_storage".into(),
            is_error: false,
        });
    }
    if !busy && auto_snapshot::latest(&app.machines_dir(), &m.id).ok().flatten().is_some() {
        banners.push(OverviewBannerVm {
            id: "auto_snapshot".into(),
            title: "Fallback snapshot available".into(),
            detail:
                "If a recent change broke startup, revert to the automatic snapshot taken before the change."
                    .into(),
            action_label: "Go Back to Snapshot".into(),
            action_id: "revert_auto_snapshot".into(),
            is_error: false,
        });
    }

    let mut activity = Vec::new();
    if let Some(note) = &failed {
        activity.push(format!("{}: {}", note.heading(), note.detail));
    }

    let account = entry.install.as_ref().map(|i| i.account.as_str()).unwrap_or("");
    let credentials = app
        .revealed_credentials
        .get(&m.id)
        .map(|password| CredentialsVm { user: account.to_string(), password: password.clone() });

    let mut ssh_lines = Vec::new();
    let user = if !account.is_empty() { account } else { "user" };
    for fw in &m.network.forwards {
        if fw.guest == 22 {
            ssh_lines
                .push((format!("SSH (port {})", fw.host), format!("ssh -p {} {user}@127.0.0.1", fw.host)));
        }
    }
    let has_rdp = is_windows && m.remote_desktop == Some(true);

    // What the machine wrote, read only for the machine whose Overview is shown (#997).
    let mut activity_buttons = Vec::new();
    let shown = app.tab == TabId::Overview
        && install_view.is_none()
        && app.current().is_some_and(|current| current.machine.id == m.id);
    if shown {
        let run_dir = guesthouse_core::store::run_folder(&app.machines_dir(), &m.id);
        activity.extend(app.activity.lines(&app.support_dir, &run_dir, &m.id));
        if run_dir.is_dir() {
            activity_buttons.push(("Show in Finder".into(), "show_run_folder".into()));
        }
    }

    MachineVm {
        id: m.id.clone(),
        name: m.name.clone(),
        system_label: if is_windows { "Windows".into() } else { "Linux".into() },
        short_tag: if is_windows { "WIN".into() } else { "LNX".into() },
        icon: MachineIcon::default_for(if is_windows { GuestKind::Windows } else { GuestKind::Linux }),
        is_windows,
        status: status.clone(),
        can_start,
        can_stop,
        stop_label,
        can_screen,
        can_rdp: has_rdp && status == MachineStatus::Running,
        rdp_note: if has_rdp { "Connect on port 3389".into() } else { String::new() },
        ssh_lines,
        credentials,
        no_account: account.is_empty(),
        graphics_summary: "Kosmodrom".into(),
        graphics_detail: app.gpu_info.as_ref().map(|gpu| gpu.name.clone()).unwrap_or_default(),
        network_detail: format!("{} port forward(s)", m.network.forwards.len()),
        preview_image: thumb,
        can_delete: entry.is_off(),
        activity_lines: activity,
        activity_buttons,
        overview_banners: banners,
        resource_monitor: build_resource_monitor(app, &m.id),
        install_view,
        power_menu,
        ..MachineVm::default()
    }
}

fn power_menu(state: rules::PageState, installing: bool) -> Vec<PowerEntryVm> {
    if !rules::is_alive(state) {
        return Vec::new();
    }
    let paused = rules::next_step(state) == Some(rules::Step::Continue);
    let running = rules::next_step(state) == Some(rules::Step::OpenScreen);
    let mut entries = Vec::new();
    let mut add =
        |label: &str, ask, enabled| entries.push(PowerEntryVm { label: label.into(), ask, enabled });
    if paused {
        add("Continue", PowerAsk::Continue, true);
    } else if state.can_pause(installing) {
        add("Pause", PowerAsk::Pause, true);
    }
    // A guest that has not gone can be asked again, not only cut off.
    let stalled = state == rules::PageState::Shared(State::StoppingStalled);
    add("Shut Down", PowerAsk::ShutDown, running || paused || stalled);
    add("Restart", PowerAsk::Restart, running || paused || stalled);
    add("Force Restart", PowerAsk::ForceRestart, running);
    add("Force Off", PowerAsk::ForceOff, true);
    entries
}

fn build_resource_monitor(app: &App, id: &str) -> Option<ResourceMonitorVm> {
    let gpu = app.gpu_info.as_ref()?;
    let gpu_mem = if gpu.recommended_working_set_bytes > 0 {
        format!(
            "{:.1} / {:.1} GB",
            gpu.current_allocated_bytes as f64 / 1e9,
            gpu.recommended_working_set_bytes as f64 / 1e9
        )
    } else {
        format!("{:.1} GB", gpu.current_allocated_bytes as f64 / 1e9)
    };
    let host_mem = match &app.telemetry {
        Some(snap) if snap.host_total_memory_bytes > 0 => {
            let used = snap.host_total_memory_bytes.saturating_sub(snap.host_available_memory_bytes);
            format!("{:.1} / {:.0} GB", used as f64 / 1e9, snap.host_total_memory_bytes as f64 / 1e9)
        }
        _ => "Not read yet".into(),
    };
    let pvg_memory = app.telemetry.as_ref().and_then(|snap| {
        let vm = snap.machines.iter().find(|t| t.id == id)?;
        let what = if vm.guest_ram_resident_bytes.is_some() { "guest RAM" } else { "VM RSS" };
        Some(format!("{:.0} MB {what}", vm.held_bytes()? as f64 / (1024.0 * 1024.0)))
    });
    Some(ResourceMonitorVm {
        gpu_name: gpu.name.clone(),
        gpu_memory: gpu_mem,
        host_memory: host_mem,
        pvg_memory,
    })
}

/// All labels and advice are local. Only the four numeric version parts are formatted.
pub(super) fn tools_summary(
    tools: guesthouse_core::guest_channel::health::Tools,
    info: Option<&InstallInfo>,
) -> String {
    use guesthouse_core::guest_channel::health::State;
    let mut lines = Vec::new();
    let mut row = |name: &str, state, ready: &str, remedy: &str| {
        let detail = match state {
            State::Ready => ready.to_owned(),
            State::Installed => format!("not active. {remedy}"),
            State::Missing => format!("missing. {remedy}"),
            State::Unknown => format!("not verified. {remedy}"),
        };
        lines.push(format!("{name}: {detail}"));
    };
    let [a, b, c, d] = tools.version;
    row("Kosmodrom", tools.graphics, &format!("running {a}.{b}.{c}.{d}"), "Reinstall the driver in Display.");
    row("Clipboard helper", tools.clipboard, "running", "Update Tools and sign in again.");
    row("Osmose", tools.osmose, "running", "Update Tools or reinstall the driver in Display.");
    row("Video decoder", tools.decoder, "registered (32/64-bit)", "Reinstall Guesthouse Graphics.");
    row("Shared drive", tools.share, "mapped", "Choose a shared folder and restart Windows to use it.");
    if info.is_some_and(|i| i.lean) {
        row("Lean Windows", tools.lean, "completed", "Check the Lean setup log in Windows.");
    }
    if info.is_some_and(|i| i.remote_desktop) {
        row("Remote Desktop", tools.rdp, "running", "Check Remote Desktop in Windows Settings.");
    }
    if info.is_some_and(|i| i.ssh) {
        row("SSH", tools.ssh, "running", "Check OpenSSH Server in Windows Optional Features.");
    }
    lines.join("\n")
}

fn express_summary(info: &InstallInfo) -> String {
    if info.status_of(Step::InstallDriver) != StepStatus::Done
        || info.status_of(Step::FirstStart) != StepStatus::Done
    {
        return "Windows is installed without verified drivers. Use Display to install Kosmodrom.".into();
    }
    let details = info.windows_tools.map_or_else(
        || "No component report. Sign in and open Display to check Guesthouse Tools.".into(),
        |tools| tools_summary(tools, Some(info)),
    );
    format!("Windows reported an active network driver, guest agent and update task.\n{details}")
}

fn build_install_vm(app: &App, machine_name: &str, info: &InstallInfo) -> InstallProgressVm {
    let phase = match info.state {
        InstallPhase::Running => InstallProgressPhase::Running,
        InstallPhase::Failed => {
            let mut choices = Vec::new();
            let mut code = None;
            if let Some(f) = &info.failure {
                code = f.code.clone();
                if info.windows_express
                    && matches!(f.step, Step::InstallSystem | Step::InstallDriver | Step::FirstStart)
                {
                    choices.push(("open_screen".into(), "Open Screen".into()));
                }
                if f.choices.contains(&Choice::TryAgain) {
                    choices.push(("try_again".into(), "Try Again".into()));
                }
                if f.choices.contains(&Choice::ChooseInstaller) {
                    choices.push(("choose_installer".into(), "Choose Installer…".into()));
                }
                if f.choices.contains(&Choice::OpenWithoutDriver) {
                    choices.push(("open_without_driver".into(), "Open Without Driver".into()));
                }
            }
            InstallProgressPhase::Failed { code, choices }
        }
        InstallPhase::Done | InstallPhase::Cancelled => InstallProgressPhase::Done {
            account: info.account.clone(),
            password: if info.state == InstallPhase::Done {
                crate::actions::library::saved_password(app, info)
            } else {
                None
            },
            test_mode_note: info.guest == Guest::Windows
                && info.status_of(Step::InstallDriver) == StepStatus::Done,
        },
    };

    let mut percent_sum = 0.0f64;
    let mut step_count = 0usize;
    let steps = info
        .steps
        .iter()
        .filter_map(|s| {
            let label = match (info.windows_express, s.step) {
                (true, Step::Fetch) => "Check Windows ISO and download verified drivers".into(),
                (true, Step::InstallSystem) => "Install Windows 11 and complete sign-in".into(),
                (true, Step::InstallDriver) => "Install Kosmodrom and Guesthouse Tools".into(),
                (true, Step::FirstStart) => "Verify display, network and Tools after restart".into(),
                _ => s.step.label(info.guest)?,
            };
            step_count += 1;
            percent_sum += if matches!(s.status, StepStatus::Done | StepStatus::Skipped) {
                1.0
            } else if s.status == StepStatus::Running {
                s.progress.fraction.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let state = match s.status {
                StepStatus::Done | StepStatus::Skipped => "done",
                StepStatus::Running => "active",
                StepStatus::Failed => "failed",
                StepStatus::Pending => "pending",
            }
            .to_string();
            let detail = match s.status {
                StepStatus::Done => "Done".into(),
                StepStatus::Skipped => "Skipped".into(),
                StepStatus::Failed => "Failed".into(),
                StepStatus::Pending => "Waiting".into(),
                StepStatus::Running if info.windows_express => "In progress".into(),
                StepStatus::Running => format!("{}%", (s.progress.fraction * 100.0).round() as u64),
            };
            Some(InstallStepVm { label, detail, state })
        })
        .collect();

    let pct = if step_count > 0 {
        Some(((percent_sum / step_count as f64) * 100.0).round().clamp(0.0, 100.0) as u8)
    } else {
        None
    };

    let subtitle = match info.state {
        InstallPhase::Failed => {
            info.failure.as_ref().map(|f| f.reason.clone()).unwrap_or_else(|| "Install failed.".into())
        }
        InstallPhase::Done if info.windows_express => express_summary(info),
        InstallPhase::Running if info.windows_express => match info.current {
            Some(Step::InstallSystem) => match info.quiet_minutes {
                Some(minutes) => format!("No disk writes for {minutes} min. Open the screen to check for Windows prompts."),
                None => "Choose Watch It Install to review the license, enter your key and set up a local account.".into(),
            },
            Some(Step::InstallDriver) => "Keep Windows running. It will restart automatically.".into(),
            Some(Step::FirstStart) => "Sign in again on the Windows screen to finish checking the display and Tools.".into(),
            Some(Step::MakeDisk) => "Preparing the disk and firmware…".into(),
            _ => "Checking the installer and preparing drivers…".into(),
        },
        InstallPhase::Done => "Installation finished and the machine is ready.".into(),
        _ => info
            .quiet_minutes
            .map(|m| format!("Installer active (no disk writes for {m} min, still running)"))
            .unwrap_or_else(|| "Installing guest system…".into()),
    };

    InstallProgressVm {
        phase,
        title: if info.state == InstallPhase::Done {
            machine_name.to_owned()
        } else {
            format!("Installing {machine_name}")
        },
        subtitle,
        percent: pct,
        steps,
        can_cancel: info.can_cancel(),
        can_watch_screen: info.state == InstallPhase::Running
            && (!info.windows_express
                || matches!(
                    info.current,
                    Some(Step::InstallSystem | Step::InstallDriver | Step::FirstStart)
                )),
    }
}
