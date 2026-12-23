// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The cards beside a machine's picture: what it is made of, and the Mac's memory.

use std::sync::Arc;
use std::time::{Duration, Instant};

use guesthouse_core::install::plan::{Guest, Plan, Step};
use guesthouse_core::install::state::{InstallInfo, Source};
use guesthouse_core::telemetry::{MachineTelemetry, TelemetrySnapshot};
use guesthouse_ui::UiAction;
use guesthouse_ui::model::{MemoryShareVm, SpecsVm};

use super::{make_test_app, write_test_machine};
use crate::app::message::AppMsg;
use crate::shell::native::MockShell;

const GB: u64 = 1 << 30;

#[test]
fn the_specs_are_the_machine_s_own_and_what_is_not_known_is_left_out() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "work", "Work", "linux");
    let folder = tmp.path().join("Machines/work");
    let disk = std::fs::File::create(folder.join("disk.img")).unwrap();
    disk.set_len(64 * GB).unwrap();
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    let specs = |app: &crate::app::App| app.build_model().machines[0].specs.clone();
    let whole = SpecsVm {
        graphics: "Kosmodrom".into(),
        processor: "4 cores".into(),
        memory: "4 GB".into(),
        disk: "64 GB".into(),
        network: "Shared".into(),
    };
    assert_eq!(specs(&app), whole);

    // Its disk is on a volume that isn't there now.
    std::fs::remove_file(folder.join("disk.img")).unwrap();
    assert_eq!(specs(&app), SpecsVm { disk: String::new(), ..whole });

    let file = folder.join("machine.json");
    let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    config["cores"] = 1.into();
    config["memory_mb"] = 1536.into();
    config["network"] = serde_json::json!({ "mode": "none" });
    std::fs::write(&file, config.to_string()).unwrap();
    app.reload_machines();
    let now = specs(&app);
    assert_eq!((now.processor.as_str(), now.memory.as_str()), ("1 core", "1.5 GB"));
    assert_eq!(now.network, "None");
}

#[test]
fn the_memory_card_waits_for_a_reading_and_follows_the_machine_s_state() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "a", "One", "linux");
    write_test_machine(tmp.path(), "b", "Two", "windows");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    assert!(app.build_model().machines.iter().all(|m| m.memory.is_none()));

    let machine = |id: &str, held: Option<u64>| MachineTelemetry {
        id: id.into(),
        name: id.into(),
        kind: "linux".into(),
        running: held.is_some(),
        allocated_memory_mb: 4096,
        resident_memory_bytes: held,
        guest_ram_resident_bytes: None,
        phys_footprint_bytes: None,
        graphics_memory_bytes: None,
        frames_published: None,
    };
    app.telemetry = Some(TelemetrySnapshot {
        host_total_memory_bytes: 48 * GB,
        host_available_memory_bytes: 32 * GB,
        host_cpu_count: 12,
        total_guest_allocated_mb: 4096,
        total_guest_resident_bytes: 3 * GB,
        machines: vec![machine("a", Some(3 * GB)), machine("b", None)],
    });
    for entry in &mut app.machines {
        entry.state = if entry.machine.id == "a" { "running" } else { "off" }.into();
    }
    let model = app.build_model();
    let memory = |id: &str| model.machines.iter().find(|m| m.id == id).unwrap().memory;
    let share = MemoryShareVm { total: 48 << 10, host: 13 << 10, others: 0, machine: 3 << 10 };
    assert_eq!(memory("a"), Some(share));
    // The one that is off: what it is set to have, beside what the other holds.
    let set_to = Some(MemoryShareVm { others: 3 << 10, machine: 4 << 10, ..share });
    assert_eq!(memory("b"), set_to);

    // One that failed is off too. One that stopped answering still holds what it has.
    let failed = serde_json::from_str(r#"{"machine":"b","state":"failed"}"#).unwrap();
    app.agent_states.insert("b".into(), failed);
    for entry in &mut app.machines {
        entry.state = if entry.machine.id == "a" { "unresponsive" } else { "failed" }.into();
    }
    let model = app.build_model();
    let memory = |id: &str| model.machines.iter().find(|m| m.id == id).unwrap().memory;
    assert_eq!((memory("a"), memory("b")), (Some(share), set_to));
}

#[test]
fn a_machine_that_is_being_installed_says_so_and_can_still_be_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win", "Windows 11", "windows");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.agent_connected = true;
    let mut info = InstallInfo::new("win", &Plan::for_guest(Guest::Windows), Source::Download);
    info.start_step(Step::Fetch, 0);
    info.finish_step(Step::Fetch);
    app.machines[0].install = Some(info.clone());
    let mut now = |state: &str| {
        app.machines[0].state = state.into();
        app.build_model().machines.remove(0)
    };
    // The agent calls it stopped while files come down, and running while the system installs.
    for (state, stops) in [("stopped", false), ("starting", true), ("running", true)] {
        let m = now(state);
        assert_eq!(m.status.label(), "Installing · 25%", "{state}");
        assert_eq!((m.can_stop, m.can_start, m.power_menu.is_empty()), (stops, false, !stops), "{state}");
    }
    for (state, says) in [("stopping", "Stopping"), ("paused", "Paused"), ("unresponsive", "Not responding")]
    {
        let m = now(state);
        assert_eq!((m.status.label().as_str(), m.can_stop), (says, true));
    }
    app.machines[0].state = "running".into();
    app.handle_message(AppMsg::Ui(UiAction::OpenPalette));
    let titles: Vec<_> = app.build_model().palette.entries.into_iter().map(|entry| entry.title).collect();
    assert!(titles.contains(&"Shut Down Windows 11".to_owned()), "{titles:?}");

    info.fail(Step::InstallSystem, None, "It stopped.");
    app.machines[0].install = Some(info);
    assert_eq!(app.build_model().machines[0].status.label(), "Running");
}

#[test]
fn a_slow_start_and_a_slow_shutdown_are_said_on_the_page_and_not_in_the_log_too() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win", "Windows 11", "windows");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.native_vmm_override = Some(Some("/vmm".into()));
    let mut now = |state: &str, since: Duration| {
        app.machines[0].state = state.into();
        app.machines[0].starting_since = Instant::now().checked_sub(since);
        let m = app.build_model().machines.remove(0);
        assert!(m.activity_lines.is_empty(), "{:?}", m.activity_lines);
        m.overview_banners.into_iter().map(|banner| banner.id).collect::<Vec<_>>()
    };
    assert_eq!(now("starting", Duration::from_secs(1)), Vec::<String>::new());
    assert_eq!(now("starting", Duration::from_secs(13)), ["slow_boot"]);
    assert_eq!(now("stopping", Duration::ZERO), Vec::<String>::new());
    assert_eq!(now("stopping_stalled", Duration::ZERO), ["stopping_stalled"]);
}

#[test]
fn resource_monitor_shows_the_guest_s_ram_and_says_so_where_it_has_only_the_process_s() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "lin", "Fedora", "linux");
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    app.gpu_info = Some(crate::shell::MetalGpuInfo::default());
    let mut snapshot = guesthouse_core::telemetry::collect(&app.machines_dir()).unwrap();
    let reading =
        |app: &crate::app::App| app.build_model().machines.remove(0).resource_monitor.unwrap().pvg_memory;
    snapshot.machines[0].running = true;
    snapshot.machines[0].resident_memory_bytes = Some(3 << 30);
    snapshot.machines[0].phys_footprint_bytes = Some(6 << 30);
    app.telemetry = Some(snapshot);
    assert_eq!(reading(&app).as_deref(), Some("3072 MB VM RSS"));
    app.telemetry.as_mut().unwrap().machines[0].guest_ram_resident_bytes = Some(2 << 30);
    assert_eq!(reading(&app).as_deref(), Some("2048 MB guest RAM"));
}
