//! The library: the machines listed, selected, started and stopped; what a failed start says.

use super::{act, app_with, machines};
use crate::app::{Message, Question};
use guesthouse_app_core::machine::ExtraDisk;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::areas::devices::{DevicesAction, DevicesRow};
use guesthouse_ui::{MachineStatus, ServiceView, TabId, UiAction};

#[test]
fn the_store_s_machines_are_listed_and_the_first_is_shown() {
    let scratch = Scratch::new();
    let app = app_with(&scratch, machines(&scratch));
    let model = crate::view_model::build(&app);
    assert_eq!(model.service, ServiceView::Ready);
    let names: Vec<_> = model.machines.iter().map(|machine| machine.name.as_str()).collect();
    assert_eq!(names, ["Windows 11", "Ubuntu"]);
    assert_eq!(model.selected_machine.as_deref(), Some("w11"));
    assert_eq!(model.tabs(), crate::view_model::tabs(), "a Windows machine has every tab");
    assert_eq!(model.tabs().len(), 9);
    assert!(model.machines[0].console.is_none());
}

#[test]
fn choosing_a_machine_shows_it() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    assert_eq!(model.current_machine().map(|machine| machine.name.as_str()), Some("Ubuntu"));
    let model = act(&mut app, UiAction::SelectTab(TabId::Display));
    assert_eq!(model.shown_tab(), TabId::Display);
}

#[test]
fn start_launches_the_start_task_on_a_job() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, UiAction::StartMachine("w11".into()));
    // On a PC whose card or driver isn't the one the guest was tried with, it asks first, as the GTK
    // app does. Which this PC is depends on its driver, so both are taken.
    if let Some(Question::StartAnyway { title, .. }) = &app.question {
        assert_eq!(model.dialog.expect("the question").confirm_label, "Start Anyway");
        assert!(["Experimental Card", "Different NVIDIA Driver"].contains(&title.as_str()));
        assert!(app.jobs.whats().is_empty());
        act(&mut app, UiAction::ConfirmDialog);
    }
    // Nothing ran yet: the window is never held up.
    assert!(app.jobs.whats().contains(&"start w11".to_owned()), "{:?}", app.jobs.whats());
}

#[test]
fn stop_shuts_a_running_machine_down_and_asks_before_cutting_the_power() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.entry_mut("w11").unwrap().status = Status { state: State::Running, ..Status::default() };
    let model = act(&mut app, UiAction::StopMachine("w11".into()));
    assert_eq!(model.machines[0].stop_label, "Shut Down");
    assert!(app.jobs.whats().contains(&"stop w11".to_owned()));

    app.entry_mut("w11").unwrap().status = Status { state: State::Starting, busy: true, ..Status::default() };
    let model = act(&mut app, UiAction::StopMachine("w11".into()));
    assert_eq!(app.question, Some(Question::ForceOff("w11".into())));
    let dialog = model.dialog.expect("a question");
    assert_eq!(dialog.confirm_label, "Force Off");
    assert!(dialog.body.contains("cuts the power"));
    act(&mut app, UiAction::ConfirmDialog);
    assert!(app.jobs.whats().contains(&"force w11".to_owned()));
}

#[test]
fn a_failed_start_says_why_on_the_machine_and_in_a_toast() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.watch.looked = true;
    let mut statuses = std::collections::BTreeMap::new();
    let failed = Status { error: "The VM stopped: the card is in use.".into(), ..Status::default() };
    statuses.insert("w11".to_owned(), failed);
    statuses.insert("ubuntu".to_owned(), Status::default());
    app.update(Message::Looked(Box::new(crate::app::refresh::Report {
        statuses,
        paused: Vec::new(),
        left: Default::default(),
        rebooted: Vec::new(),
        checked: false,
        saved: Vec::new(),
        vm_running: false,
        deleted: Vec::new(),
        pictures: Default::default(),
        ram: None,
        counters: Default::default(),
        waiting: Default::default(),
        tools_owed: Default::default(),
        logs: Default::default(),
        writes_at_look: app.writes,
    })));
    let model = crate::view_model::build(&app);
    assert_eq!(model.machines[0].status, MachineStatus::Off);
    assert!(model.machines[0].activity_lines.iter().any(|line| line.contains("the card is in use")));
    let toast = model.toast.expect("a toast");
    assert!(toast.is_error && toast.message.contains("the card is in use"));
}

#[test]
fn a_look_at_the_scratch_store_finds_its_machines_off() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.look();
    super::run_jobs(&mut app);
    assert!(!app.watch.reading);
    assert_eq!(app.entry("w11").unwrap().status.state, State::Off);
}

#[test]
fn two_machines_of_one_name_are_chosen_and_acted_on_by_their_ids() {
    let scratch = Scratch::new();
    let mut twins = machines(&scratch);
    twins[1].name = twins[0].name.clone();
    let mut app = app_with(&scratch, twins);
    let model = crate::view_model::build(&app);
    let keys: Vec<&str> = model.machines.iter().map(|machine| machine.key()).collect();
    assert_eq!(keys, ["w11", "ubuntu"]);
    // The second can be chosen, and only it is the one shown and acted on.
    let model = act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));
    assert_eq!(model.current_machine().map(|machine| machine.id.as_str()), Some("ubuntu"));
    assert_eq!(app.current().map(|entry| entry.machine.id.as_str()), Some("ubuntu"));
    // A name chooses nothing.
    let model = act(&mut app, UiAction::SelectMachine("Windows 11".into()));
    assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));
}

#[test]
fn a_machine_is_offered_only_the_tabs_it_has_cards_on_and_overview_takes_over() {
    use guesthouse_ui::TabId::*;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(Network));
    let model = act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    assert_eq!(model.tabs(), [Overview, Hardware, Display, Storage, Sharing, Plugins, Advanced]);
    // Network isn't Ubuntu's: Overview shows, and stays when Windows is chosen again.
    assert_eq!((app.tab, model.shown_tab()), (Overview, Overview));
    let model = act(&mut app, UiAction::SelectMachine("w11".into()));
    assert_eq!((model.tabs().len(), model.shown_tab()), (9, Overview));
    // A tab both have is kept.
    act(&mut app, UiAction::SelectTab(Display));
    let model = act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    assert_eq!(model.shown_tab(), Display);
}

#[test]
fn a_plain_machine_has_no_network_or_apps_tab_but_its_ports_are_kept() {
    use guesthouse_app_core::machine::{Kind, Machine};
    use guesthouse_ui::TabId::*;
    let scratch = Scratch::new();
    let mut all = machines(&scratch);
    let mut plain =
        Machine::new("plain", "FreeBSD", &scratch.path("disks/plain.qcow2").to_string_lossy(), "");
    plain.kind = Kind::Plain;
    all.push(plain);
    let mut app = app_with(&scratch, all);
    let model = act(&mut app, UiAction::SelectMachine("plain".into()));
    // A plain machine has the Network card and port forwards, and no app windows.
    assert!(model.tabs().contains(&Network) && !model.tabs().contains(&Apps), "{:?}", model.tabs());
}

#[test]
fn the_network_s_detail_says_what_is_set() {
    use guesthouse_app_core::network::{Forward, Mode, Protocol};
    let scratch = Scratch::new();
    let mut made = machines(&scratch);
    let app = app_with(&scratch, made.clone());
    let model = crate::view_model::build(&app);
    assert_eq!(model.machines[0].network_detail, "Intel network card");
    // Ubuntu's network is fixed.
    assert_eq!(model.machines[1].network_detail, "virtio network card");

    made[0].forwards = vec![Forward::new(Protocol::ALL[0], 8080, 80)];
    let app = app_with(&scratch, made.clone());
    let model = crate::view_model::build(&app);
    assert_eq!(model.machines[0].network_detail, "1 port forward");

    made[0].network_mode = Mode::Bridged;
    made[0].bridge = "br0".into();
    made[0].mac = "52:54:00:12:34:56".into();
    let model = crate::view_model::build(&app_with(&scratch, made.clone()));
    assert_eq!(model.machines[0].network_detail, "On br0", "a bridged machine's forwards are not counted");
    made[0].network_mode = Mode::None;
    let model = crate::view_model::build(&app_with(&scratch, made));
    assert_eq!(model.machines[0].network_detail, "No internet");
}

#[test]
fn overview_says_what_a_running_machine_takes_and_nothing_of_one_that_is_off() {
    use guesthouse_app_core::machine_use::Use;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    assert!(crate::view_model::build(&app).machines[0].use_rows.is_empty());
    let entry = app.entry_mut("w11").expect("w11");
    entry.status.state = State::Running;
    let (cores, ram) = (entry.machine.cores, entry.machine.ram_gib);
    // A first look has what it holds and no rate yet.
    entry.taking = Some(Use { memory_bytes: Some(u64::from(ram) << 29), ..Use::default() });
    let rows = crate::view_model::build(&app).machines[0].use_rows.clone();
    let said: Vec<(&str, &str)> = rows.iter().map(|row| (row.label.as_str(), row.value.as_str())).collect();
    let half = format!("{:.1} of {ram} GB", f64::from(ram) / 2.0);
    assert_eq!(said, [("Processor", "Reading"), ("Memory", half.as_str())]);
    assert_eq!((rows[0].percent, rows[1].percent), (None, Some(50)));

    let entry = app.entry_mut("w11").expect("w11");
    entry.taking = Some(Use {
        cpu_percent: Some(113),
        memory_bytes: None,
        read_per_second: Some(0),
        written_per_second: Some(2_500_000),
    });
    let rows = crate::view_model::build(&app).machines[0].use_rows.clone();
    let said: Vec<(&str, &str)> = rows.iter().map(|row| (row.label.as_str(), row.value.as_str())).collect();
    assert_eq!(said, [("Processor", "113%"), ("Storage", "Reading 0.0 MB/s, writing 2.5 MB/s")]);
    assert_eq!(rows[0].percent, Some(100), "the bar stops at full");
    assert_eq!(rows[0].note, format!("Of its {cores} cores"));

    // What it took is not said once it has stopped.
    app.entry_mut("w11").expect("w11").status.state = State::Off;
    assert!(crate::view_model::build(&app).machines[0].use_rows.is_empty());
}

#[test]
fn what_waits_for_a_running_machines_next_start_is_said_on_its_overview() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let banner =
        |app: &crate::app::App| crate::view_model::build(app).machines[0].needs_restart_banner.clone();
    assert_eq!(banner(&app), None);
    let said = "This machine's next start brings it a newer display driver. Restart it when it suits you.";
    let entry = app.entry_mut("w11").unwrap();
    entry.waiting = Some(said.to_owned());
    // A machine that is off gets it at its start: nothing to say.
    assert_eq!(banner(&app), None);
    app.entry_mut("w11").unwrap().status.state = State::Running;
    assert_eq!(banner(&app).as_deref(), Some(said));
}

/// A look after the app starts finds a Windows machine that ran on through an update, and has its
/// tools brought on a job, once for the run of its VM; one whose agent didn't answer is tried again
/// later, and a look-only run does nothing.
#[test]
fn a_running_machine_gets_this_builds_tools_once_for_its_run() {
    use crate::app::running_tools::{ASK_AGAIN, ToolsKept};
    use guesthouse_app_core::actions::running_tools::Kept;
    use guesthouse_app_core::process_stat::Seen;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    // A page that reads nothing of its own at a look, so only the tools' jobs are seen.
    app.tab = TabId::Network;
    let context = app.context.clone();
    let seen = |pid: u32, started: u64| {
        let folder = context.processes.join(pid.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let stat = format!("{pid} (qemu) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {started} 1 2");
        std::fs::write(folder.join("stat"), stat).unwrap();
        Seen::now(&context, pid).unwrap()
    };
    let (first, second) = (seen(40, 1000), seen(41, 2000));
    let look = |app: &mut crate::app::App, qemu: Seen, busy: bool| {
        let running =
            Status { state: State::Running, busy, slot: Some(1), qemu: Some(qemu), ..Status::default() };
        app.update(Message::Looked(Box::new(crate::app::refresh::Report {
            statuses: [("w11".to_owned(), running)].into(),
            paused: Vec::new(),
            left: Default::default(),
            rebooted: Vec::new(),
            checked: false,
            saved: Vec::new(),
            vm_running: false,
            deleted: Vec::new(),
            pictures: Default::default(),
            ram: None,
            counters: Default::default(),
            waiting: Default::default(),
            tools_owed: ["w11".to_owned()].into(),
            logs: Default::default(),
            writes_at_look: app.writes,
        })));
        app.jobs.take().into_iter().map(|job| job.what).collect::<Vec<_>>()
    };
    // A machine a task works on is left to it.
    assert!(look(&mut app, first, true).is_empty());
    assert_eq!(look(&mut app, first, false), ["guest tools w11"]);
    assert!(look(&mut app, first, false).is_empty(), "one job for the run");
    app.update(Message::ToolsKept(ToolsKept { id: "w11".into(), qemu: first, kept: Kept::NoAnswer }));
    assert!(look(&mut app, first, false).is_empty(), "not again at once");
    let tried = app.watch.tools_tried.get_mut("w11").unwrap();
    tried.again = Some(std::time::Instant::now() - ASK_AGAIN);
    assert_eq!(look(&mut app, first, false), ["guest tools w11"], "tried again later");
    app.update(Message::ToolsKept(ToolsKept { id: "w11".into(), qemu: first, kept: Kept::Behind }));
    assert!(look(&mut app, first, false).is_empty(), "left behind: the next start tries");
    assert!(app.toast.is_none());
    // Tools later than this build's: the user is told this build is the older one, once for the run.
    app.update(Message::ToolsKept(ToolsKept {
        id: "w11".into(),
        qemu: first,
        kept: Kept::Newer("99.0.0".into()),
    }));
    let toast = app.toast.take().expect("a note");
    assert!(toast.text.contains("Guesthouse Tools 99.0.0") && !toast.bad, "{}", toast.text);
    assert!(look(&mut app, first, false).is_empty());
    assert_eq!(look(&mut app, second, false), ["guest tools w11"], "a new run of the VM");
    app.look_only = true;
    assert!(look(&mut app, seen(42, 3000), false).is_empty());
}

#[test]
fn power_menu_offers_graceful_and_forced_options_and_dispatches_each() {
    use guesthouse_ui::areas::dialogs::{DialogsAction, MacUiAction, PowerAsk};
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    // Stopped machine has no power menu.
    assert!(crate::view_model::build(&app).machines[0].power_menu.is_empty());

    app.entry_mut("w11").unwrap().status = Status { state: State::Running, ..Status::default() };
    let model = crate::view_model::build(&app);
    let asks: Vec<PowerAsk> = model.machines[0].power_menu.iter().map(|i| i.ask).collect();
    assert_eq!(
        asks,
        [PowerAsk::Pause, PowerAsk::ShutDown, PowerAsk::Restart, PowerAsk::ForceRestart, PowerAsk::ForceOff]
    );

    act(&mut app, UiAction::Dialogs(DialogsAction::Mac(MacUiAction::Power("w11".into(), PowerAsk::Restart))));
    assert!(app.jobs.whats().contains(&"restart w11".to_owned()));

    act(
        &mut app,
        UiAction::Dialogs(DialogsAction::Mac(MacUiAction::Power("w11".into(), PowerAsk::ForceRestart))),
    );
    assert!(app.jobs.whats().contains(&"force_restart w11".to_owned()));

    let model = act(
        &mut app,
        UiAction::Dialogs(DialogsAction::Mac(MacUiAction::Power("w11".into(), PowerAsk::ForceOff))),
    );
    assert_eq!(app.question, Some(Question::ForceOff("w11".into())));
    assert_eq!(model.dialog.expect("force off confirm").confirm_label, "Force Off");
}

#[test]
fn pause_is_offered_only_where_it_is_turned_on_and_a_paused_machine_offers_continue() {
    use guesthouse_ui::areas::dialogs::{DialogsAction, MacUiAction, PowerAsk};
    let power = |ask| UiAction::Dialogs(DialogsAction::Mac(MacUiAction::Power("w11".into(), ask)));
    let asks = |app: &crate::app::App| -> Vec<PowerAsk> {
        crate::view_model::build(app).machines[0].power_menu.iter().map(|entry| entry.ask).collect()
    };
    let titles = |app: &crate::app::App| -> Vec<String> {
        app.palette_commands().into_iter().filter(|c| c.group == "Machine").map(|c| c.title).collect()
    };
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.entry_mut("w11").unwrap().status = Status { state: State::Running, ..Status::default() };
    app.palette = Some(Default::default());
    assert_eq!(asks(&app)[0], PowerAsk::Pause);
    assert!(titles(&app).contains(&"Pause".to_owned()));
    act(&mut app, power(PowerAsk::Pause));
    assert!(app.jobs.whats().contains(&"pause w11".to_owned()), "{:?}", app.jobs.whats());

    app.entry_mut("w11").unwrap().status = Status { state: State::Paused, ..Status::default() };
    let model = crate::view_model::build(&app);
    let machine = &model.machines[0];
    assert_eq!(machine.status, MachineStatus::Paused);
    assert_eq!(machine.stop_label, "Shut Down");
    let menu: Vec<(PowerAsk, bool)> =
        machine.power_menu.iter().map(|entry| (entry.ask, entry.enabled)).collect();
    assert_eq!(
        menu,
        [
            (PowerAsk::Continue, true),
            (PowerAsk::ShutDown, true),
            (PowerAsk::Restart, true),
            (PowerAsk::ForceRestart, false),
            (PowerAsk::ForceOff, true),
        ]
    );
    assert!(titles(&app).contains(&"Continue".to_owned()));
    act(&mut app, power(PowerAsk::Continue));
    assert!(app.jobs.whats().contains(&"continue w11".to_owned()));
    // Shut Down of a paused machine is the stop task, which continues it first.
    act(&mut app, UiAction::StopMachine("w11".into()));
    assert!(app.jobs.whats().contains(&"stop w11".to_owned()));
}

#[test]
fn gpu_info_lives_in_the_page_s_head_and_activity_log_reads_real_logs() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.entry_mut("w11").unwrap().status = Status {
        state: State::Running,
        guest_gpu: "GPU: AMD Radeon AI PRO R9700 · Driver 32.0".into(),
        ..Status::default()
    };
    let kept = guesthouse_app_core::kept_logs::kept_folder(&app.context, "w11");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("qemu.log"), "char device redirected to /dev/pts/4\n").unwrap();
    std::fs::write(kept.join(guesthouse_app_core::daemon::OUTPUT_FILE), "guesthouse-gpu ready\n").unwrap();

    let tailed = crate::app::logs::tail_for_machine(
        &app.context,
        &app.entry("w11").unwrap().machine,
        &app.entry("w11").unwrap().status,
    );
    assert!(tailed.iter().any(|l| l.contains("[qemu] char device redirected")));
    assert!(tailed.iter().any(|l| l.contains("[daemon] guesthouse-gpu ready")));

    app.entry_mut("w11").unwrap().logs = tailed;
    let model = crate::view_model::build(&app);
    assert!(model.machines[0].graphics_detail.contains("AMD Radeon AI PRO R9700"));
    assert!(model.machines[0].activity_lines.iter().any(|l| l.contains("[qemu]")));
    assert!(model.machines[0].activity_lines.iter().any(|l| l.contains("[daemon]")));
}

/// Nothing in the app names a machine's extra disks any more once it has gone.
#[test]
fn a_machine_that_goes_leaves_word_of_the_disks_that_stay() {
    let scratch = Scratch::new();
    let mut machines = machines(&scratch);
    let photos = scratch.write("other drive/photos.qcow2", "p").display().to_string();
    machines[0].extra_disks.push(ExtraDisk::attached(photos.clone()));
    let mut app = app_with(&scratch, machines);
    act(&mut app, UiAction::SelectTab(TabId::Advanced));
    app.update(Message::Tick);
    super::run_jobs(&mut app);
    let model = act(&mut app, UiAction::Devices(DevicesAction::Remove));
    let rows = model.machines[0].areas.devices.clone().machine.unwrap().rows;
    let asked = rows.iter().find_map(|row| match row {
        DevicesRow::Question(question) => Some(question.body.clone()),
        _ => None,
    });
    assert!(asked.as_ref().unwrap().contains(&photos), "{asked:?}");
    act(&mut app, UiAction::Devices(DevicesAction::Answer(true)));
    super::run_jobs(&mut app);
    assert!(app.entry("w11").is_none());
    let news = crate::view_model::build(&app).news.expect("a banner, which stays");
    assert!(news.contains("Windows 11") && news.contains(&photos), "{news}");
    // Another one that goes takes nothing of it away.
    app.left_behind(Some("Ubuntu too.".into()));
    assert!(app.news.as_ref().unwrap().contains(&photos) && app.news.as_ref().unwrap().contains("Ubuntu"));
    act(&mut app, UiAction::DismissNews);
    assert_eq!(app.news, None);
}
