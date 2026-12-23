// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The window as upstream issues asked it: the ways to stop a machine, in the agent's words.

use std::sync::Arc;

use guesthouse_ui::{TabId, UiAction};

use super::{make_test_app, write_test_machine};
use crate::app::message::AppMsg;
use crate::shell::native::MockShell;

#[test]
fn the_more_menu_shuts_down_restarts_force_restarts_and_forces_off_with_the_agents_words() {
    use guesthouse_ui::areas::dialogs::{DialogsAction, MacUiAction, PowerAsk};

    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    let entries = |app: &crate::app::App| -> Vec<(String, bool)> {
        let model = app.build_model();
        model.machines[0].power_menu.iter().map(|e| (e.label.clone(), e.enabled)).collect()
    };

    app.machines[0].state = "off".into();
    assert!(entries(&app).is_empty());
    app.machines[0].state = "stopping_stalled".into();
    assert_eq!(
        entries(&app),
        [
            ("Shut Down".into(), true),
            ("Restart".into(), true),
            ("Force Restart".into(), false),
            ("Force Off".into(), true)
        ]
    );
    app.palette_open = true;
    assert!(!app.build_model().palette.entries.iter().any(|e| e.title.starts_with("Shut Down")));
    app.palette_open = false;
    app.machines[0].state = "running".into();
    assert!(entries(&app).iter().all(|(_, enabled)| *enabled));

    let asks = [PowerAsk::ShutDown, PowerAsk::Restart, PowerAsk::ForceRestart, PowerAsk::ForceOff];
    for ask in asks {
        app.more_menu_open = true;
        let action = MacUiAction::Power("win11".into(), ask);
        app.handle_message(AppMsg::Ui(UiAction::Dialogs(DialogsAction::Mac(action))));
        assert!(!app.more_menu_open);
    }
    let sent: Vec<serde_json::Value> =
        app.agent.sent.lock().unwrap().iter().map(|line| serde_json::from_str(line).unwrap()).collect();
    let ops: Vec<&str> = sent.iter().map(|req| req["op"].as_str().unwrap()).collect();
    assert_eq!(ops, ["shutdown", "restart", "reset", "force_off"]);
    assert!(sent.iter().all(|req| req["machine"] == "win11"));
    // A restart carries what a start does, for the start that follows the shutdown.
    assert_eq!(sent[1]["scale"], 2);
    assert!(sent[1]["refresh_hz"].is_u64());
}

#[test]
fn the_activity_log_shows_the_end_of_qemus_log_and_the_agents_lines_for_the_machine_only_when_shown() {
    use crate::app::activity::{AGENT_LINES, QEMU_LINES};
    use guesthouse_ui::areas::dialogs::{DialogsAction, MacUiAction};
    use std::io::Write;

    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");
    let run = tmp.path().join("Run");
    std::fs::create_dir_all(run.join("win11")).unwrap();
    // A VMM log far longer than what is read of it, and an agent log about two machines.
    let vmm: String = (0..20_000).map(|n| format!("vmm says {n}\n")).collect();
    std::fs::write(run.join("win11/vmm.log"), &vmm).unwrap();
    let mut agent = String::from("guesthouse-agent: started 2026-12-13 10:00:00 UTC, build 1\n");
    for n in 0..30 {
        agent.push_str(&format!("guesthouse-agent: win11: line {n}\nguesthouse-agent: other: line {n}\n"));
    }
    std::fs::write(run.join("agent.log"), &agent).unwrap();
    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(tmp.path(), shell.clone());

    // Not shown, not read.
    app.handle_message(AppMsg::Ui(UiAction::SelectTab(TabId::Storage)));
    let lines = app.build_model().machines[0].activity_lines.clone();
    assert!(lines.iter().all(|line| !line.starts_with("VMM: ")), "{lines:?}");
    assert_eq!(app.activity.reads(), 0);

    app.handle_message(AppMsg::Ui(UiAction::SelectTab(TabId::Overview)));
    let model = app.build_model();
    let lines = &model.machines[0].activity_lines;
    let agent_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with("Agent: ")).collect();
    let vmm_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with("VMM: ")).collect();
    assert_eq!(agent_lines.len(), AGENT_LINES);
    assert_eq!(agent_lines.last().unwrap().as_str(), "Agent: line 29");
    assert!(lines.iter().all(|line| !line.contains("other")));
    assert_eq!(vmm_lines.len(), QEMU_LINES);
    assert_eq!(vmm_lines.last().unwrap().as_str(), "VMM: vmm says 19999");
    assert_eq!(vmm_lines[0].as_str(), format!("VMM: vmm says {}", 20_000 - QEMU_LINES));
    assert_eq!(app.activity.reads(), 2);
    assert_eq!(
        model.machines[0].activity_buttons,
        [("Show in Finder".to_owned(), "show_run_folder".to_owned())]
    );

    // Unchanged files are not read again; a new line is.
    app.build_model();
    assert_eq!(app.activity.reads(), 2);
    let mut log = std::fs::OpenOptions::new().append(true).open(run.join("win11/vmm.log")).unwrap();
    writeln!(log, "guesthouse-vmm: terminating on signal 15").unwrap();
    drop(log);
    let lines = app.build_model().machines[0].activity_lines.clone();
    assert_eq!(lines.last().unwrap(), "VMM: guesthouse-vmm: terminating on signal 15");
    assert_eq!(app.activity.reads(), 3);

    // Show in Finder chooses vmm.log in the run folder, beside host.out and screen.log.
    let action = MacUiAction::OverviewBanner("show_run_folder".into());
    app.handle_message(AppMsg::Ui(UiAction::Dialogs(DialogsAction::Mac(action))));
    let revealed = shell.revealed.lock().unwrap().clone();
    assert_eq!(revealed, [run.join("win11/vmm.log").display().to_string()]);
}

#[test]
fn a_machine_that_stopped_unexpectedly_says_so_on_its_status_and_in_its_activity_log() {
    use crate::agent::{AgentEvent, AgentPacket};
    use guesthouse_core::protocol::MachineState;
    use guesthouse_ui::MachineStatus;

    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    // The agent that tells the states is there (Start is offered only then).
    app.agent_connected = true;
    let mut told = |state: MachineState| {
        app.handle_message(AppMsg::Agent(AgentEvent::Packet(Box::new(AgentPacket::State(state)))));
    };
    told(MachineState { machine: "win11".into(), state: "running".into(), ..MachineState::default() });
    told(MachineState {
        machine: "win11".into(),
        state: "failed".into(),
        reason: Some("QEMU was ended by signal 9 (SIGKILL)".into()),
        failure: Some("run".into()),
        log: Some("/Run/win11/qemu.log".into()),
        ..MachineState::default()
    });

    let model = app.build_model();
    let m = &model.machines[0];
    assert_eq!(m.status, MachineStatus::NeedsSetup { label: "Stopped unexpectedly".into() });
    assert!(m.can_start && !m.can_stop);
    assert_eq!(
        m.activity_lines[0],
        "Machine stopped unexpectedly: QEMU was ended by signal 9 (SIGKILL). Log: /Run/win11/qemu.log"
    );

    // Go Back on the banner leaves the failure, and the machine is plainly off again.
    use guesthouse_ui::areas::dialogs::{DialogsAction, MacUiAction};
    let action = MacUiAction::OverviewBanner("dismiss_failed".into());
    app.handle_message(AppMsg::Ui(UiAction::Dialogs(DialogsAction::Mac(action))));
    let model = app.build_model();
    assert_eq!(model.machines[0].status, MachineStatus::Off);
    assert!(model.machines[0].activity_lines.iter().all(|line| !line.contains("unexpectedly")));
}

#[test]
fn quitting_waits_for_each_close_reply_and_leaves_paused_and_kept_guests_alone() {
    use crate::agent::{AgentEvent, AgentPacket};
    use guesthouse_core::{
        protocol::Response,
        store::{self, OnClose},
    };
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    for (id, action) in [
        ("a", OnClose::Pause),
        ("b", OnClose::Shutdown),
        ("c", OnClose::Keep),
        ("d", OnClose::Shutdown),
        ("e", OnClose::Shutdown),
        ("f", OnClose::Shutdown),
    ] {
        write_test_machine(tmp.path(), id, id, "windows");
        store::set_on_close(&tmp.path().join("Machines"), id, action).unwrap();
    }
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.agent_connected = true;
    for entry in &mut app.machines {
        // The guest of "e" restarts just now, and "f" may be restarting for the user.
        entry.state = match entry.machine.id.as_str() {
            "d" => "paused",
            "e" => "starting",
            "f" => "stopping",
            _ => "running",
        }
        .into();
    }
    for _ in 0..2 {
        assert!(app.handle_message(AppMsg::Ui(UiAction::CloseWindow)).0);
    }
    let ops: Vec<serde_json::Value> =
        app.agent.sent.lock().unwrap().iter().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(ops.len(), 4);
    for (index, op) in ops.iter().enumerate() {
        assert_eq!(op["op"], "close");
        assert!(matches!(op["machine"].as_str(), Some("a" | "b" | "e" | "f")));
        let reply = AgentPacket::Reply(Arc::new(Response::ok(op["id"].as_u64().unwrap())));
        let (keep, _) = app.handle_message(AppMsg::Agent(AgentEvent::Packet(Box::new(reply))));
        assert_eq!(keep, index < 3);
        assert_eq!(app.closing.load(Ordering::Relaxed), index == 3);
    }
}

#[test]
fn a_disconnected_agent_does_not_trap_the_user_in_the_app() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "m", "Work", "linux");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.prefs.quit_behavior = crate::shell::prefs::QuitBehavior::ShutDownAll;
    app.machines[0].state = "running".into();
    assert!(!app.should_allow_close());
    assert!(app.toast.as_ref().unwrap().0.contains("Quit again"));
    assert!(app.should_allow_close());
    assert!(app.agent.sent.lock().unwrap().is_empty());
}

#[test]
fn an_unresponsive_monitor_keeps_only_force_off_and_the_log() {
    use crate::agent::{AgentEvent, AgentPacket};
    use guesthouse_core::protocol::MachineState;
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "m", "Work", "linux");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.agent_connected = true;
    let state: MachineState =
        serde_json::from_str(r#"{"machine":"m","state":"stopping_stalled","monitor_unresponsive":true}"#)
            .unwrap();
    app.handle_message(AppMsg::Agent(AgentEvent::Packet(Box::new(AgentPacket::State(state)))));
    let model = app.build_model();
    let m = &model.machines[0];
    assert_eq!(m.status.label(), "Not responding");
    assert!(!m.can_start && !m.can_delete && !m.can_screen && m.can_stop);
    assert_eq!(m.stop_label, "Force Off");
    assert!(m.overview_banners.iter().any(|b| b.action_id == "show_run_folder"));
    assert_eq!(
        m.power_menu.iter().filter(|e| e.enabled).map(|e| e.label.as_str()).collect::<Vec<_>>(),
        ["Force Off"]
    );
    app.handle_message(AppMsg::Ui(UiAction::StopMachine("m".into())));
    assert!(app.agent.sent.lock().unwrap()[0].contains("force_off"));
    let old: MachineState = serde_json::from_str(r#"{"machine":"m","state":"stopping_stalled"}"#).unwrap();
    assert_eq!(old.display_state(), "stopping_stalled");
}

#[test]
fn a_shutdown_windows_passes_over_is_told_and_the_machine_stays_usable() {
    use crate::agent::{AgentEvent, AgentPacket};
    use guesthouse_core::protocol::MachineState;
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.agent_connected = true;
    let mut tell = |state: &str, reason: Option<&str>| {
        let line = MachineState {
            machine: "win11".into(),
            state: state.into(),
            reason: reason.map(str::to_owned),
            ..Default::default()
        };
        app.handle_message(AppMsg::Agent(AgentEvent::Packet(Box::new(AgentPacket::State(line)))));
        let told = app.toast.take().map(|toast| toast.0);
        (app.build_model().machines.remove(0), told)
    };
    let why = guesthouse_core::guest_channel::BEHIND_LOCK_SCREEN;
    assert_eq!(tell("running", None).1, None);
    assert_eq!(tell("stopping", None).1, None);
    // Said while it is still being asked, and not again when it runs on.
    let (m, told) = tell("stopping", Some(why));
    assert_eq!(told.as_deref(), Some(why));
    assert!(m.overview_banners.iter().any(|b| b.title == "May not shut down" && b.detail == why));
    let (m, told) = tell("running", Some(why));
    assert_eq!(told, None);
    assert_eq!((m.status.label().as_str(), m.stop_label.as_str()), ("Running", "Shut Down"));
    assert!(m.power_menu.iter().all(|e| e.enabled));
    assert!(m.overview_banners.iter().any(|b| b.id == "runs_on" && b.detail == why));
    // Gone with the next request.
    assert!(!tell("stopping", None).0.overview_banners.iter().any(|b| b.id == "runs_on"));
}

#[test]
fn paused_is_busy_keeps_the_screen_and_continues_through_the_agent() {
    use crate::agent::{AgentEvent, AgentPacket};
    use guesthouse_core::protocol::{MachineState, Response};
    use guesthouse_ui::areas::dialogs::{DialogsAction, MacUiAction};
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "m", "Work", "linux");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.agent_connected = true;
    let tell = |app: &mut crate::app::App, state: &str| {
        let line = MachineState { machine: "m".into(), state: state.into(), ..Default::default() };
        app.handle_message(AppMsg::Agent(AgentEvent::Packet(Box::new(AgentPacket::State(line)))));
    };
    let choose = |app: &mut crate::app::App, label: &str| {
        let model = app.build_model();
        let entry = model.machines[0].power_menu.iter().find(|e| e.label == label && e.enabled).unwrap();
        let action = MacUiAction::Power("m".into(), entry.ask);
        app.handle_message(AppMsg::Ui(UiAction::Dialogs(DialogsAction::Mac(action))));
    };
    for state in ["off", "failed", "starting", "installing", "stopping", "stopping_stalled"] {
        tell(&mut app, state);
        assert!(
            app.build_model().machines[0]
                .power_menu
                .iter()
                .all(|e| !matches!(e.label.as_str(), "Pause" | "Continue"))
        );
    }
    tell(&mut app, "running");
    choose(&mut app, "Pause");
    tell(&mut app, "paused");
    assert!(app.machines[0].is_busy() && !app.machines[0].is_running());
    app.palette_open = true;
    let model = app.build_model();
    let m = &model.machines[0];
    assert_eq!(m.status.label(), "Paused");
    assert!(m.can_screen && m.can_stop && !m.can_start && !m.can_delete);
    assert!(!m.areas.storage.extra_disks.as_ref().unwrap().can_add);
    assert_eq!(
        m.power_menu.iter().filter(|e| e.enabled).map(|e| e.label.as_str()).collect::<Vec<_>>(),
        ["Continue", "Shut Down", "Restart", "Force Off"]
    );
    assert!(model.palette.entries.iter().any(|e| e.title == "Continue Work"));
    app.start_machine("m");
    assert!(app.toast.as_ref().unwrap().0.contains("paused"));
    choose(&mut app, "Continue");
    let error = Response::error(2, "the machine is shutting down");
    app.handle_message(AppMsg::Agent(AgentEvent::Packet(Box::new(AgentPacket::Reply(Arc::new(error))))));
    assert_eq!(app.toast.as_ref().unwrap().0, "the machine is shutting down");
    tell(&mut app, "running");
    assert_eq!(app.build_model().machines[0].status.label(), "Running");
    let sent = app.agent.sent.lock().unwrap();
    let ops: Vec<serde_json::Value> = sent.iter().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(ops.len(), 2);
    for (line, op) in ops.iter().zip(["pause", "continue"]) {
        assert_eq!(line["op"], op);
        assert_eq!(line["machine"], "m");
    }
}

#[test]
fn self_update_install_closes_the_app_for_the_swapper_and_surfaces_errors() {
    use guesthouse_core::self_update::InstallOutcome;
    use std::sync::atomic::Ordering;

    let tmp = tempfile::tempdir().unwrap();
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.updates.downloading = true;

    let (keep, dirty) = app.handle_message(AppMsg::UpdateInstalled(Err("Stop running machines".into())));
    assert!(keep && dirty);
    assert!(!app.updates.downloading);
    assert_eq!(app.updates.install_error.as_deref(), Some("Stop running machines"));
    assert_eq!(app.updates.error, None, "an install that failed is not a check that failed");
    assert_eq!(
        app.toast.as_ref().map(|(m, err, _)| (m.as_str(), *err)),
        Some(("Stop running machines", true))
    );
    assert!(!app.closing.load(Ordering::Relaxed));

    app.updates.downloading = true;
    let outcome = InstallOutcome {
        version: "0.1.20261224".into(),
        app_bundle: "/Applications/Guesthouse.app".into(),
        relaunching: true,
    };
    let (keep, dirty) = app.handle_message(AppMsg::UpdateInstalled(Ok(outcome)));
    assert!(!keep && dirty);
    assert!(!app.updates.downloading);
    assert!(app.closing.load(Ordering::Relaxed));
    assert!(app.build_model().should_close);
    assert!(app.toast.as_ref().unwrap().0.contains("0.1.20261224"));
}

#[test]
fn the_activity_log_prefers_vmm_log_and_reveals_it_for_native_vmm_runs() {
    use crate::app::activity::QEMU_LINES;
    use guesthouse_ui::areas::dialogs::{DialogsAction, MacUiAction};
    use std::io::Write;

    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "fed", "Fedora", "linux");
    let run = tmp.path().join("Run");
    std::fs::create_dir_all(run.join("fed")).unwrap();
    std::fs::write(run.join("fed/qemu.log"), "stale qemu line\n").unwrap();
    let vmm: String = (0..100).map(|n| format!("vmm line {n}\n")).collect();
    std::fs::write(run.join("fed/vmm.log"), &vmm).unwrap();
    std::fs::write(run.join("fed/vmm.backend"), "guesthouse-vmm\n").unwrap();

    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(tmp.path(), shell.clone());
    app.handle_message(AppMsg::Ui(UiAction::SelectTab(TabId::Overview)));

    let lines = app.build_model().machines[0].activity_lines.clone();
    let vmm_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with("VMM: ")).collect();
    assert_eq!(vmm_lines.len(), QEMU_LINES);
    assert_eq!(vmm_lines.last().unwrap().as_str(), "VMM: vmm line 99");
    assert!(lines.iter().all(|l| !l.contains("stale qemu line")), "{lines:?}");

    let mut log = std::fs::OpenOptions::new().append(true).open(run.join("fed/vmm.log")).unwrap();
    writeln!(log, "guesthouse-vmm: guest powered off").unwrap();
    drop(log);
    let lines = app.build_model().machines[0].activity_lines.clone();
    assert_eq!(lines.last().unwrap(), "VMM: guesthouse-vmm: guest powered off");

    let action = MacUiAction::OverviewBanner("show_run_folder".into());
    app.handle_message(AppMsg::Ui(UiAction::Dialogs(DialogsAction::Mac(action))));
    let revealed = shell.revealed.lock().unwrap().clone();
    assert_eq!(revealed, [run.join("fed/vmm.log").display().to_string()]);
}

#[test]
fn native_vmm_suppresses_missing_hypervisor_banner_enables_virtiofs_and_skips_qemu_mtu_probe() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "fed", "Fedora", "linux");
    let helpers = tmp.path().join("Helpers");
    std::fs::create_dir_all(&helpers).unwrap();
    let vmm_bin = helpers.join("guesthouse-vmm");
    let fsd_bin = helpers.join("guesthouse-fsd");
    std::fs::write(&vmm_bin, "").unwrap();
    std::fs::write(&fsd_bin, "").unwrap();
    std::fs::set_permissions(&vmm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&fsd_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.agent_connected = true;

    // Without native VMM, the missing-hypervisor banner appears and no fsd is found.
    app.native_vmm_override = Some(None);
    assert!(!app.has_virtiofs_helper());
    assert!(app.build_model().machines[0].overview_banners.iter().any(|b| b.id == "missing_vmm"));

    // With native guesthouse-vmm present, no missing banner appears, fsd beside guesthouse-vmm is
    // discovered, and Linux NAT large MTU is available without probing the agent.
    app.native_vmm_override = Some(Some(vmm_bin.display().to_string()));
    assert!(app.has_virtiofs_helper());
    assert!(app.build_model().machines[0].overview_banners.iter().all(|b| b.id != "missing_vmm"));

    app.handle_message(AppMsg::Ui(UiAction::SelectTab(TabId::Network)));
    assert!(app.agent.sent.lock().unwrap().is_empty(), "native VMM must not send an MTU probe");
    let mtu =
        app.build_model().machines[0].areas.network.network.as_ref().unwrap().large_mtu.clone().unwrap();
    assert!(mtu.on && mtu.unavailable.is_none(), "{mtu:?}");
}
