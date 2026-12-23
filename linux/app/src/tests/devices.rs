//! The Devices area's model tests: feed its `UiAction`s to `super::app_with`, look at
//! `view_model::build`. `display.rs` is the pattern.

use super::{act, app_with, machines, run_jobs};
use crate::actions::devices::facts::{DevicesFacts, RecipeFacts};
use crate::app::{App, Message};
use guesthouse_app_core::machine::load;
use guesthouse_app_core::tasks::State;
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::areas::devices::{
    CardVm, ChoiceVm, DevicesAction, DevicesArea, DevicesChoice, DevicesRow, DevicesStepper, DevicesSwitch,
    NoteVm, StepperVm,
};
use guesthouse_ui::{GuestKind, MachineGlyph, MachineIcon, MachineTint, TabId, UiAction};

fn area(app: &App, n: usize) -> DevicesArea {
    crate::view_model::build(app).machines[n].areas.devices.clone()
}

fn devices(action: DevicesAction) -> UiAction {
    UiAction::Devices(action)
}

fn stepper(card: &CardVm<DevicesRow>, key: DevicesStepper) -> StepperVm {
    card.rows
        .iter()
        .find_map(|row| match row {
            DevicesRow::Stepper(vm) if vm.key == key => Some(vm.clone()),
            _ => None,
        })
        .expect("the stepper")
}

fn switch(card: &CardVm<DevicesRow>, key: DevicesSwitch) -> Option<(bool, bool)> {
    card.rows.iter().find_map(|row| match row {
        DevicesRow::Switch(vm) if vm.key == key => Some((vm.on, vm.can_edit)),
        _ => None,
    })
}

fn note(card: &CardVm<DevicesRow>, id: &str) -> Option<NoteVm<DevicesAction>> {
    card.rows.iter().find_map(|row| match row {
        DevicesRow::Note(vm) | DevicesRow::PluginHeader { note: vm, .. } if vm.id == id => Some(vm.clone()),
        _ => None,
    })
}

#[test]
fn scheduling_is_per_machine_and_can_be_released_while_running() {
    use guesthouse_app_core::cpu_scheduling::Scheduling;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut facts = DevicesFacts::unknown("w11");
    facts.cpu_scheduling.pressure = true;
    app.areas.devices.facts = Some(facts);
    app.entry_mut("w11").unwrap().status.state = State::Running;
    let card = area(&app, 0).processor.unwrap();
    let row = card
        .rows
        .iter()
        .find_map(|r| match r {
            DevicesRow::Choice(c) if c.key == DevicesChoice::HostScheduling => Some(c),
            _ => None,
        })
        .unwrap();
    assert_eq!(row.labels, ["Default", "Background", "Automatic"]);
    assert!(row.can_edit);
    let before = load(&app.context, "w11").unwrap();
    for (index, mode) in [(1, Scheduling::Background), (2, Scheduling::Automatic), (0, Scheduling::Default)] {
        act(&mut app, devices(DevicesAction::Choose(DevicesChoice::HostScheduling, index)));
        run_jobs(&mut app);
        let mut expected = before.clone();
        expected.cpu_scheduling = mode;
        assert_eq!(load(&app.context, "w11").unwrap(), expected);
    }
}

#[test]
fn cores_and_ram_wait_for_what_this_pc_allows_then_step_within_it() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let figures = area(&app, 0).processor.unwrap();
    assert_eq!(figures.title, "Processor and Memory");
    let cores = stepper(&figures, DevicesStepper::Cores);
    assert!(!cores.can_less && !cores.can_more, "nothing to step within until the facts are read");
    let cores_now = app.entry("w11").unwrap().machine.cores;
    let mut facts = DevicesFacts::unknown("w11");
    facts.most_cores = cores_now + 1;
    app.areas.devices.facts = Some(facts);
    let cores = stepper(&area(&app, 0).processor.unwrap(), DevicesStepper::Cores);
    assert!(cores.can_less && cores.can_more);
    assert_eq!(cores.subtitle, "This PC has 16");
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Cores, 1)));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().cores, cores_now + 1);
    // At the top, a step more does nothing.
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Cores, 1)));
    assert!(app.jobs.whats().is_empty());
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Ram, -1)));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().ram_gib, machines(&scratch)[0].ram_gib - 1);
}

#[test]
fn a_running_machine_s_figures_cannot_change_and_say_so() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.areas.devices.facts = Some(DevicesFacts::unknown("w11"));
    app.entry_mut("w11").unwrap().status.state = State::Running;
    let figures = area(&app, 0).processor.unwrap();
    assert_eq!(figures.note, "Power off to change the CPU size, RAM or pinning.");
    let ram = stepper(&figures, DevicesStepper::Ram);
    assert!(!ram.can_less && !ram.can_more);
    let sound = area(&app, 0).sound.unwrap();
    assert_eq!(switch(&sound, DevicesSwitch::Sound).map(|(_, edit)| edit), Some(false));
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Ram, -1)));
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::Sound)));
    assert!(app.jobs.whats().is_empty(), "nothing is saved while it runs");
    // Starting with the PC can change whenever.
    let startup = area(&app, 0).startup.unwrap();
    assert_eq!(switch(&startup, DevicesSwitch::StartWithPc).map(|(_, edit)| edit), Some(true));
}

#[test]
fn the_switches_save_and_only_a_gpu_machine_has_sound() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    assert!(area(&app, 1).sound.is_none(), "Ubuntu has none");
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::StartWithPc)));
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::NoJail)));
    run_jobs(&mut app);
    let machine = load(&app.context, "w11").unwrap();
    assert!(machine.start_with_pc);
    assert!(machine.start_without_jail);
    let processor = area(&app, 0).processor.unwrap();
    assert!(!switch(&processor, DevicesSwitch::VcachePin).unwrap().1, "no V-Cache cores were found");
    let video_memory = area(&app, 0).video_memory.unwrap();
    assert_eq!(stepper(&video_memory, DevicesStepper::Vram).subtitle, "In GiB, 0 for none");
    assert!(area(&app, 1).video_memory.is_none(), "only Windows has a cap");
}

#[test]
fn the_account_row_names_the_password_file_and_copies_its_path() {
    let scratch = Scratch::new();
    let app = app_with(&scratch, machines(&scratch));
    let account = note(&area(&app, 0).guest.unwrap(), "account").unwrap();
    let file = app.entry("w11").unwrap().machine.password_file(&app.context);
    assert!(account.subtitle.ends_with(&format!("with its password in {}", file.display())));
    assert_eq!(account.buttons[0].action, DevicesAction::Copy(file.display().to_string()));
}

#[test]
fn run_again_needs_a_machine_that_runs() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut facts = DevicesFacts::unknown("w11");
    facts.recipe =
        Some(RecipeFacts { name: "Steam".into(), said: "From the shelf".into(), runs: "steam".into() });
    app.areas.devices.facts = Some(facts);
    let guest = area(&app, 0).guest.unwrap();
    assert!(!note(&guest, "recipe").unwrap().buttons[1].enabled);
    assert_eq!(guest.note, "The machine has to be running: the steps run in the guest.");
    act(&mut app, devices(DevicesAction::RunRecipeAgain));
    assert!(app.jobs.whats().is_empty());
    app.entry_mut("w11").unwrap().status.state = State::Running;
    act(&mut app, devices(DevicesAction::RunRecipeAgain));
    assert_eq!(app.jobs.whats(), ["recipe w11", "look"]);
}

#[test]
fn remove_asks_in_its_card_and_then_the_machine_leaves_the_library() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(TabId::Advanced));
    app.update(Message::Tick);
    assert!(app.jobs.whats().contains(&"devices facts w11".to_owned()), "{:?}", app.jobs.whats());
    run_jobs(&mut app);
    let card = area(&app, 0).machine.expect("the Machine card once the facts are read");
    // The test's disks are outside the machines' folders: only the entry can go.
    assert_eq!(note(&card, "remove").unwrap().title, "Remove From Library");
    act(&mut app, devices(DevicesAction::Remove));
    let card = area(&app, 0).machine.unwrap();
    assert!(card.rows.iter().any(|row| matches!(row, DevicesRow::Question(_))));
    act(&mut app, devices(DevicesAction::Answer(false)));
    assert!(area(&app, 0).machine.unwrap().rows.len() == 1);
    act(&mut app, devices(DevicesAction::Remove));
    act(&mut app, devices(DevicesAction::Answer(true)));
    // The look the tick ran also has the Storage area read the shown machine's disk.
    assert!(app.jobs.whats().contains(&"remove w11".to_owned()), "{:?}", app.jobs.whats());
    run_jobs(&mut app);
    assert!(app.entry("w11").is_none());
    assert!(load(&app.context, "w11").is_err());
}

#[test]
fn the_menu_s_delete_asks_in_the_machine_card_on_advanced() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(TabId::Network));
    act(&mut app, UiAction::ToggleMoreMenu);
    assert!(crate::view_model::build(&app).machines[0].can_delete);
    let model = act(&mut app, UiAction::AskDeleteMachine("w11".into()));
    assert!(model.active_tab == TabId::Advanced && !model.more_menu_open);
    // Asked once the machine's facts are read, and the page scrolled to the card.
    app.update(Message::Tick);
    run_jobs(&mut app);
    let card = area(&app, 0).machine.unwrap();
    assert!(card.rows.iter().any(|row| matches!(row, DevicesRow::Question(_))));
    assert_eq!(crate::view_model::build(&app).page_to_end, 1);
}

/// A device in a scratch `/sys/bus/usb/devices`, with one interface of `class`.
fn plug(root: &std::path::Path, name: &str, (bus, address): (u32, u32), product: &str, class: &str) {
    let folder = root.join(name);
    std::fs::create_dir_all(&folder).unwrap();
    for (field, value) in [
        ("busnum", bus.to_string()),
        ("devnum", address.to_string()),
        ("idVendor", "abcd".to_owned()),
        ("idProduct", "0001".to_owned()),
        ("product", product.to_owned()),
        ("bDeviceClass", "00".to_owned()),
    ] {
        std::fs::write(folder.join(field), value).unwrap();
    }
    let interface = root.join(format!("{name}:1.0"));
    std::fs::create_dir_all(&interface).unwrap();
    std::fs::write(interface.join("bInterfaceClass"), class).unwrap();
    std::fs::write(interface.join("bInterfaceProtocol"), "01").unwrap();
}

#[test]
fn usb_devices_are_read_on_the_devices_tab_and_attach_needs_a_running_machine() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut context = (*app.context).clone();
    context.usb_devices = scratch.path("usb");
    context.usb_nodes = scratch.path("nodes");
    plug(&context.usb_devices, "1-1", (1, 2), "Gadget", "ff");
    plug(&context.usb_devices, "1-2", (1, 3), "Keyboard", "03");
    app.context = std::sync::Arc::new(context);
    act(&mut app, UiAction::SelectTab(TabId::Hardware));
    app.update(Message::Tick);
    assert!(app.jobs.whats().contains(&"usb devices w11".to_owned()), "{:?}", app.jobs.whats());
    run_jobs(&mut app);
    let card = area(&app, 0).usb.unwrap();
    assert_eq!(card.note, "The VM must be running to attach one");
    let gadget = note(&card, "usb-usb-1-2").unwrap();
    assert_eq!(gadget.title, "Gadget");
    assert_eq!(gadget.subtitle, "abcd:0001");
    assert!(
        !gadget.buttons.iter().find(|b| b.label == "Attach").unwrap().enabled,
        "off, nothing can be attached"
    );
    let keyboard = note(&card, "usb-usb-1-3").unwrap();
    assert_eq!(keyboard.subtitle, "abcd:0001. This PC is using it: keyboard");
    // Running, a device this user can't open asks for the step as root, in the card.
    app.entry_mut("w11").unwrap().status.state = State::Running;
    act(&mut app, devices(DevicesAction::AttachUsb("usb-1-2".into())));
    let question = area(&app, 0).usb.unwrap().rows.into_iter().find_map(|row| match row {
        DevicesRow::Question(vm) => Some(vm),
        _ => None,
    });
    let question = question.expect("the step as root");
    assert_eq!(question.title, "One Step Needs Root");
    // It is the page's last row, so the page goes to it (issue 872: it landed under the window).
    assert_eq!(crate::view_model::build(&app).page_to_end, 1);
    assert!(question.block.unwrap().contains("udevadm"));
    assert!(question.confirm.is_none());
    act(&mut app, devices(DevicesAction::Answer(false)));
    assert!(area(&app, 0).usb.unwrap().rows.iter().all(|row| !matches!(row, DevicesRow::Question(_))));
}

fn profile_row(app: &App) -> ChoiceVm<DevicesChoice> {
    let card = area(app, 0).processor.unwrap();
    match &card.rows[0] {
        DevicesRow::Choice(vm) => vm.clone(),
        other => panic!("the profiles come first, not {other:?}"),
    }
}

#[test]
fn a_profile_writes_cores_memory_and_pinning_and_is_chosen_while_they_stay() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    assert!(area(&app, 0).processor.unwrap().rows.iter().all(|row| !matches!(row, DevicesRow::Choice(_))));
    // Sixteen cores, eight of them a set to pin to, and 64 GiB.
    let mut facts = DevicesFacts::unknown("w11");
    facts.pc.pin_cores = 8;
    app.areas.devices.facts = Some(facts);
    let row = profile_row(&app);
    assert_eq!(row.labels, ["Light", "Balanced", "Gaming"]);
    assert!(row.info.ends_with(
        "On this PC: Light: 4 cores, 8 GiB. Balanced: 8 cores, 16 GiB. Gaming: 8 cores, 32 GiB, pinned."
    ));
    act(&mut app, devices(DevicesAction::Choose(DevicesChoice::Profile, 2)));
    run_jobs(&mut app);
    let saved = load(&app.context, "w11").unwrap();
    assert_eq!((saved.cores, saved.ram_gib, saved.vcache_pin), (8, 32, true));
    let row = profile_row(&app);
    assert_eq!((row.chosen, row.subtitle.as_str()), (2, "8 cores, 32 GiB, pinned"));
    // Choosing what it has saves nothing.
    act(&mut app, devices(DevicesAction::Choose(DevicesChoice::Profile, 2)));
    assert!(app.jobs.whats().is_empty());
    // A step by hand, and it has a profile of its own.
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Ram, -1)));
    run_jobs(&mut app);
    let row = profile_row(&app);
    assert_eq!((row.chosen, row.subtitle.as_str()), (usize::MAX, "Custom: 8 cores, 31 GiB, pinned"));
    // A running machine keeps what it has.
    app.entry_mut("w11").unwrap().status.state = State::Running;
    assert!(!profile_row(&app).can_edit);
    act(&mut app, devices(DevicesAction::Choose(DevicesChoice::Profile, 0)));
    assert!(app.jobs.whats().is_empty(), "nothing is saved while it runs");
}

#[test]
fn an_icon_picked_on_its_card_is_saved_shown_in_the_library_and_reset_to_the_kind_s() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let windows = MachineIcon::default_for(GuestKind::Windows);
    let picker = area(&app, 0).icon.unwrap();
    assert_eq!((picker.current, picker.default), (windows, windows));
    assert_eq!(picker.reset_label, "Reset to the Windows Icon");
    assert_eq!(crate::view_model::build(&app).machines[1].icon, MachineIcon::default_for(GuestKind::Linux));
    // A running machine's icon changes too: it is only how the app shows it.
    app.entry_mut("w11").unwrap().status.state = State::Running;
    act(&mut app, devices(DevicesAction::IconGlyph(MachineGlyph::Gamepad)));
    act(&mut app, devices(DevicesAction::IconTint(MachineTint::Mauve)));
    run_jobs(&mut app);
    let machine = load(&app.context, "w11").unwrap();
    assert_eq!((machine.icon.as_deref(), machine.icon_color.as_deref()), (Some("gamepad"), Some("mauve")));
    let gamepad = MachineIcon { glyph: MachineGlyph::Gamepad, tint: MachineTint::Mauve };
    assert_eq!(crate::view_model::build(&app).machines[0].icon, gamepad);
    assert_eq!(area(&app, 0).icon.unwrap().current, gamepad);
    act(&mut app, devices(DevicesAction::ResetIcon));
    run_jobs(&mut app);
    let machine = load(&app.context, "w11").unwrap();
    assert_eq!((machine.icon, machine.icon_color), (None, None));
    assert_eq!(crate::view_model::build(&app).machines[0].icon, windows);
}

const WATCHER: &str = "api = 1\nid = \"watcher\"\nname = \"Watcher\"\nversion = \"1.0.0\"\nrun = \"external\"\n\
                       capabilities = [\"events\"]\n";

fn plugins_card(app: &App) -> CardVm<DevicesRow> {
    area(app, 0).plugins.expect("the Plugins card once the shelf is read")
}

fn question(card: &CardVm<DevicesRow>) -> Option<guesthouse_ui::areas::devices::QuestionVm> {
    card.rows.iter().find_map(|row| match row {
        DevicesRow::Question(vm) | DevicesRow::PluginReview { question: vm, .. } => Some(vm.clone()),
        _ => None,
    })
}

#[test]
fn a_plugin_is_added_from_a_folder_and_turned_on_only_once_the_user_says_yes() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(TabId::Plugins));
    app.update(Message::Tick);
    assert!(app.jobs.whats().contains(&"plugins w11".to_owned()), "{:?}", app.jobs.whats());
    run_jobs(&mut app);
    let card = plugins_card(&app);
    assert_eq!(card.rows.len(), 1, "only the row that adds one");
    act(&mut app, devices(DevicesAction::AddPlugin));
    let request = crate::view_model::build(&app).path_request.expect("a chooser");
    assert!(matches!(request.kind, guesthouse_ui::PathKind::Open { folders: true, .. }));
    let folder = scratch.write("download/watcher/plugin.toml", WATCHER).parent().unwrap().to_owned();
    let model = act(&mut app, UiAction::PathsChosen { id: request.id, paths: vec![folder] });
    assert!(model.path_request.is_none());
    run_jobs(&mut app);
    run_jobs(&mut app);
    let row = note(&plugins_card(&app), "plugin-watcher").expect("its row");
    assert_eq!((row.title.as_str(), row.subtitle.as_str()), ("Watcher 1.0.0", "Off for this machine."));
    assert_eq!(
        row.buttons.iter().map(|button| button.label.as_str()).collect::<Vec<_>>(),
        ["Turn On", "Log", "Remove"]
    );

    act(&mut app, devices(DevicesAction::PluginOn("watcher".into())));
    let asked = question(&plugins_card(&app)).expect("it asks first");
    assert_eq!(asked.title, "Turn On Watcher for Windows 11?");
    read_permission(&mut app);
    assert!(asked.body.contains("runs as you"), "{}", asked.body);
    assert!(app.jobs.whats().is_empty(), "nothing changes until the user says yes");
    act(&mut app, devices(DevicesAction::Answer(true)));
    run_jobs(&mut app);
    run_jobs(&mut app);
    let row = note(&plugins_card(&app), "plugin-watcher").unwrap();
    assert_eq!(row.subtitle, "On. It runs while the machine does.");
    assert_eq!(row.buttons[0].label, "Turn Off");

    act(&mut app, devices(DevicesAction::PluginOff("watcher".into())));
    run_jobs(&mut app);
    run_jobs(&mut app);
    act(&mut app, devices(DevicesAction::PluginOn("watcher".into())));
    assert!(question(&plugins_card(&app)).is_none(), "what was agreed to is kept");
    run_jobs(&mut app);
    run_jobs(&mut app);
    assert_eq!(note(&plugins_card(&app), "plugin-watcher").unwrap().buttons[0].label, "Turn Off");

    act(&mut app, devices(DevicesAction::RemovePlugin("watcher".into())));
    assert_eq!(question(&plugins_card(&app)).unwrap().title, "Remove Watcher?");
    act(&mut app, devices(DevicesAction::Answer(true)));
    run_jobs(&mut app);
    run_jobs(&mut app);
    assert!(note(&plugins_card(&app), "plugin-watcher").is_none());
}

const SETTINGS: &str = "[[setting]]\nkey = \"sound\"\nlabel = \"Sound\"\nkind = \"toggle\"\ndefault = true\n\
                        [[setting]]\nkey = \"look\"\nlabel = \"Look\"\nkind = \"choice\"\nchoices = [\"plain\", \"bold\"]\n\
                        default = \"plain\"\nscope = \"app\"\n\
                        [[setting]]\nkey = \"every\"\nlabel = \"Every\"\nkind = \"number\"\nmin = 1\nmax = 60\ndefault = 5\n";

#[test]
fn a_plugin_that_is_on_has_a_row_for_each_setting_which_sets_it() {
    use guesthouse_plugins_core::{AppPlugins, MachinePlugins, SettingValue};
    use guesthouse_ui::areas::devices::DevicesField;
    use guesthouse_ui::text_input::TextFieldId;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(TabId::Plugins));
    app.update(Message::Tick);
    run_jobs(&mut app);
    let folder = scratch.write("download/watcher/plugin.toml", format!("{WATCHER}{SETTINGS}"));
    guesthouse_app_core::plugins::install(&app.context, folder.parent().unwrap()).unwrap();
    app.areas.devices.plugins.facts = None;
    crate::actions::devices::plugins::read(&mut app);
    run_jobs(&mut app);
    let rows = |app: &App| plugins_card(app).rows.len();
    assert_eq!(rows(&app), 2, "one that is off has no setting rows");
    act(&mut app, devices(DevicesAction::PluginOn("watcher".into())));
    act(&mut app, devices(DevicesAction::Answer(true)));
    run_jobs(&mut app);
    run_jobs(&mut app);
    let collapsed = plugins_card(&app);
    assert!(note(&collapsed, "plugin-watcher").is_some());
    assert_eq!(switch(&collapsed, DevicesSwitch::PluginSetting(0)), None);
    let toggle = || devices(DevicesAction::TogglePluginSettings("watcher".to_owned()));
    act(&mut app, toggle());
    let card = plugins_card(&app);
    act(&mut app, toggle());
    assert_eq!(plugins_card(&app), collapsed);
    act(&mut app, toggle());
    assert_eq!(switch(&card, DevicesSwitch::PluginSetting(0)), Some((true, true)));
    let chips = card.rows.iter().find_map(|row| match row {
        DevicesRow::Choice(vm) if vm.key == DevicesChoice::PluginSetting(1) => Some(vm.clone()),
        _ => None,
    });
    assert_eq!(chips.map(|vm| (vm.labels, vm.chosen)), Some((vec!["plain".into(), "bold".into()], 0)));
    let field = |app: &App| {
        plugins_card(app).rows.iter().find_map(|row| match row {
            DevicesRow::Field(vm) if vm.field == DevicesField::PluginSetting(2) => Some(vm.value.clone()),
            _ => None,
        })
    };
    assert_eq!(field(&app).as_deref(), Some("5"));

    let machine = app.current().unwrap().machine.clone();
    let saved = |app: &App, key: &str| {
        MachinePlugins::read(&machine.folder(&app.context)).plugins["watcher"].settings.get(key).cloned()
    };
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::PluginSetting(0))));
    run_jobs(&mut app);
    run_jobs(&mut app);
    assert_eq!(saved(&app, "sound"), Some(SettingValue::Toggle(false)));
    assert_eq!(switch(&plugins_card(&app), DevicesSwitch::PluginSetting(0)), Some((false, true)));
    act(&mut app, devices(DevicesAction::Choose(DevicesChoice::PluginSetting(1), 1)));
    run_jobs(&mut app);
    run_jobs(&mut app);
    let app_file = AppPlugins::read(&app.context.paths.plugin_settings());
    assert_eq!(app_file.settings["watcher"]["look"], SettingValue::Text("bold".into()));
    let typed = TextFieldId::Devices(DevicesField::PluginSetting(2));
    act(&mut app, UiAction::TextChanged { field: typed, value: "12".into() });
    assert_eq!(field(&app).as_deref(), Some("12"), "what is typed shows until it is taken");
    act(&mut app, devices(DevicesAction::Take(DevicesField::PluginSetting(2))));
    run_jobs(&mut app);
    run_jobs(&mut app);
    assert_eq!(saved(&app, "every"), Some(SettingValue::Number(12)));
    assert_eq!(field(&app).as_deref(), Some("12"));
}

fn read_permission(app: &mut App) {
    use guesthouse_ui::areas::dialogs::DialogsSheet;
    let card = plugins_card(app);
    let Some(DevicesRow::PluginReview { permissions, .. }) = card.rows.first() else { panic!("review") };
    assert_eq!(permissions, &["Machine events"]);
    let view = act(app, devices(DevicesAction::PluginPermission(0)));
    let Some(DialogsSheet::PluginDetails(info)) = view.areas.dialogs.open else { panic!("details") };
    assert!(info.text.contains("starts, restarts and stops"));
    act(app, UiAction::CloseModal);
    assert_eq!(plugins_card(app), card);
    assert!(act(app, devices(DevicesAction::PluginPermission(1))).areas.dialogs.open.is_none());
}

fn read_license(app: &mut App, action: DevicesAction) {
    use guesthouse_ui::areas::dialogs::DialogsSheet;

    let card = plugins_card(app);
    let view = act(app, devices(action));
    let Some(DialogsSheet::PluginDetails(terms)) = view.areas.dialogs.open else {
        panic!("expected a separate license dialog");
    };
    assert_eq!(terms.title, "License and notices");
    assert_eq!(terms.name, "Watcher 1.0.0");
    assert_eq!(&*terms.text, "LICENSE\nTerms for Watcher\n\nNOTICE\nAcknowledgements");
    assert!(act(app, UiAction::CloseModal).areas.dialogs.open.is_none());
    assert_eq!(plugins_card(app), card, "closing the license leaves the same controls and consent");
}

#[test]
fn zip_install_reviews_first_and_enables_only_the_selected_machine() {
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(TabId::Plugins));
    app.update(Message::Tick);
    run_jobs(&mut app);
    for yes in [false, true] {
        let file = scratch.path("watcher.zip");
        let mut w = ZipWriter::new(std::fs::File::create(&file).unwrap());
        w.start_file("plugin.toml", SimpleFileOptions::default()).unwrap();
        w.write_all(WATCHER.as_bytes()).unwrap();
        w.start_file("LICENSE", SimpleFileOptions::default()).unwrap();
        w.write_all(b"Terms for Watcher").unwrap();
        w.start_file("NOTICE", SimpleFileOptions::default()).unwrap();
        w.write_all(b"Acknowledgements").unwrap();
        w.finish().unwrap();
        act(&mut app, devices(DevicesAction::AddPluginZip));
        let request = crate::view_model::build(&app).path_request.unwrap();
        assert!(matches!(request.kind, guesthouse_ui::PathKind::Open { folders: false, .. }));
        act(&mut app, UiAction::PathsChosen { id: request.id, paths: vec![file.clone()] });
        run_jobs(&mut app);
        let ask = question(&plugins_card(&app)).expect("review before import");
        assert!(ask.title.contains("Watcher") && ask.body.contains("runs as you"));
        assert!(guesthouse_app_core::plugins::listing(&app.context).find("watcher").is_none());
        std::fs::remove_file(file).unwrap();
        assert!(matches!(
            plugins_card(&app).rows.first(),
            Some(DevicesRow::PluginReview { license: Some(_), .. })
        ));
        assert!(ask.block.is_none());
        if !yes {
            read_permission(&mut app);
            read_license(&mut app, DevicesAction::PluginZipLicense);
        }
        // Installing directly requires no visit to the license or scroll to its end.
        act(&mut app, devices(DevicesAction::Answer(yes)));
        run_jobs(&mut app);
        run_jobs(&mut app);
        assert_eq!(guesthouse_app_core::plugins::listing(&app.context).find("watcher").is_some(), yes);
    }
    let row = note(&plugins_card(&app), "plugin-watcher").unwrap();
    assert_eq!(row.buttons[0].label, "Turn Off");
    assert!(row.block.is_none());
    let license = row.buttons.iter().find(|b| b.label == "License").unwrap();
    read_license(&mut app, license.action.clone());
    act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    act(&mut app, UiAction::SelectTab(TabId::Plugins));
    crate::actions::devices::plugins::read(&mut app);
    run_jobs(&mut app);
    assert_eq!(note(&area(&app, 1).plugins.unwrap(), "plugin-watcher").unwrap().buttons[0].label, "Turn On");
}

#[test]
fn a_zip_for_another_guest_cannot_replace_the_installed_copy() {
    use guesthouse_app_core::plugins;
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let folder = scratch.path("old");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("plugin.toml"), WATCHER).unwrap();
    let old = plugins::install(&app.context, &folder).unwrap();
    let path = scratch.path("upgrade.zip");
    let mut w = ZipWriter::new(std::fs::File::create(&path).unwrap());
    w.start_file("plugin.toml", SimpleFileOptions::default()).unwrap();
    writeln!(w, "{WATCHER}targets=['ubuntu']").unwrap();
    w.finish().unwrap();
    act(&mut app, UiAction::SelectTab(TabId::Plugins));
    app.update(Message::Tick);
    run_jobs(&mut app);
    let open = || guesthouse_plugins_core::archive::open(&path).map(Box::new).map_err(|e| e.0);
    use crate::actions::devices::plugins::{install_zip, review_zip};
    review_zip(&mut app, "ubuntu".into(), open());
    assert!(app.areas.devices.question.is_none());
    review_zip(&mut app, "w11".into(), open());
    assert!(app.areas.devices.question.is_none());
    assert_eq!(app.toast.as_ref().unwrap().text, "Requires Ubuntu.");
    let package = open().unwrap();
    let digest = package.sha256.clone();
    let machine = app.current().unwrap().machine.clone();
    act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    act(&mut app, UiAction::SelectTab(TabId::Plugins));
    review_zip(&mut app, "ubuntu".into(), Ok(package));
    assert!(app.areas.devices.question.take().is_some());
    // Even an approval delivered against a different guest must leave the shelf alone.
    install_zip(&mut app, &machine, &digest, false);
    run_jobs(&mut app);
    assert_eq!(std::fs::read_to_string(old.folder.join("plugin.toml")).unwrap(), WATCHER);
    assert_eq!(app.toast.as_ref().unwrap().text, "Requires Ubuntu.");
}

#[test]
fn entire_cpu_is_one_opt_in_and_only_its_mode_changes_live() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut facts = DevicesFacts::unknown("w11");
    facts.cpu_placement.threads = 32;
    facts.cpu_placement.cores = 16;
    app.areas.devices.facts = Some(facts);
    let before = load(&app.context, "w11").unwrap();
    let mode = |app: &App| {
        area(app, 0).processor.unwrap().rows.into_iter().find_map(|r| match r {
            DevicesRow::Choice(c) if c.key == DevicesChoice::CpuPlacement => Some(c),
            _ => None,
        })
    };
    let toggle = || devices(DevicesAction::Toggle(DevicesSwitch::EntireCpu));
    assert!(mode(&app).is_none());
    act(&mut app, toggle());
    run_jobs(&mut app);
    let choice = mode(&app).unwrap();
    assert_eq!(choice.labels, ["Standard", "Automatic"]);
    assert_eq!(choice.chosen, 0);
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Cores, 1)));
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::VcachePin)));
    app.entry_mut("w11").unwrap().status.state = State::Running;
    act(&mut app, toggle());
    assert!(app.jobs.whats().is_empty());
    act(&mut app, devices(DevicesAction::Choose(DevicesChoice::CpuPlacement, 1)));
    run_jobs(&mut app);
    assert_eq!(mode(&app).unwrap().chosen, 1);
    let mut expected = before;
    expected.cpu_placement.entire_cpu = true;
    expected.cpu_placement.automatic = true;
    assert_eq!(load(&app.context, "w11").unwrap(), expected);
    app.entry_mut("w11").unwrap().status.state = State::Off;
    act(&mut app, toggle());
    run_jobs(&mut app);
    assert!(mode(&app).is_none());
    expected.cpu_placement.entire_cpu = false;
    assert_eq!(load(&app.context, "w11").unwrap(), expected);
}

#[test]
fn a_capped_vcpu_count_says_so_beside_the_switch() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut facts = DevicesFacts::unknown("w11");
    facts.cpu_placement.threads = 128;
    facts.cpu_placement.cores = 64;
    app.areas.devices.facts = Some(facts.clone());
    app.entry_mut("w11").unwrap().machine.cpu_placement.entire_cpu = true;
    let said = |app: &App| {
        area(app, 0).processor.unwrap().rows.into_iter().find_map(|row| match row {
            DevicesRow::Switch(vm) if vm.key == DevicesSwitch::EntireCpu => Some(vm.subtitle),
            _ => None,
        })
    };
    assert_eq!(said(&app).unwrap(), "64 cores · 128 threads · Shared with Linux");
    facts.cpu_placement.cap = Some("Capped at 64 vCPUs, the most macOS runs".to_owned());
    app.areas.devices.facts = Some(facts);
    assert_eq!(
        said(&app).unwrap(),
        "64 cores · 128 threads · Shared with Linux · Capped at 64 vCPUs, the most macOS runs"
    );
}

#[test]
fn usb_functions_stay_in_one_row_with_the_existing_attach_button() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut context = (*app.context).clone();
    context.usb_devices = scratch.path("usb");
    plug(&context.usb_devices, "1-3", (1, 4), "Audio device", "01");
    let path = context.usb_devices.join("1-3:1.0");
    std::os::unix::fs::symlink("snd-usb-audio", path.join("driver")).unwrap();
    for name in ["pcmC8D1c", "pcmC8D0p"] {
        std::fs::create_dir_all(path.join("sound/card8").join(name)).unwrap();
    }
    let keys = context.usb_devices.join("1-3:1.1");
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::write(keys.join("bInterfaceClass"), "03").unwrap();
    std::fs::write(keys.join("bInterfaceProtocol"), "01").unwrap();
    app.context = std::sync::Arc::new(context);
    act(&mut app, UiAction::SelectTab(TabId::Hardware));
    app.update(Message::Tick);
    run_jobs(&mut app);
    let card = area(&app, 0).usb.unwrap();
    assert_eq!(card.rows.len(), 1);
    let audio = note(&card, "usb-usb-1-4").unwrap();
    assert_eq!(audio.subtitle, "abcd:0001 · Audio input · Playback · This PC is using it: keyboard");
    assert_eq!(audio.buttons[0].label, "Read only");
    assert_eq!(audio.buttons[1].label, "Attach");
    assert!(!audio.buttons[1].enabled);
}

#[test]
fn usb_alias_editor_saves_cancels_and_resets_without_attachment() {
    use guesthouse_ui::areas::devices::DevicesField;
    use guesthouse_ui::text_input::TextFieldId;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut ctx = (*app.context).clone();
    ctx.usb_devices = scratch.path("usb");
    ctx.paths.state = scratch.path("state");
    plug(&ctx.usb_devices, "1-2", (1, 3), "Sensor", "ff");
    scratch.write("usb/1-2/serial", "unit-437");
    app.context = std::sync::Arc::new(ctx);
    act(&mut app, UiAction::SelectTab(TabId::Hardware));
    app.update(Message::Tick);
    run_jobs(&mut app);
    let field = |app: &App| {
        area(app, 0).usb.unwrap().rows.into_iter().find_map(|row| match row {
            DevicesRow::Field(field) => Some(field),
            _ => None,
        })
    };
    let open = |app: &mut App| act(app, devices(DevicesAction::UsbInfo("usb-1-3".into())));
    open(&mut app);
    let edit = field(&app).unwrap();
    assert!(matches!(edit.field, DevicesField::UsbAlias(_)));
    let set = |app: &mut App, name: &str| {
        act(app, UiAction::TextChanged { field: TextFieldId::Devices(edit.field), value: name.into() })
    };
    set(&mut app, "Rear sensor");
    open(&mut app);
    assert!(field(&app).is_none());
    open(&mut app);
    assert!(field(&app).unwrap().value.is_empty());
    set(&mut app, "bad\nname");
    assert!(field(&app).unwrap().error.is_some());
    set(&mut app, "Desk sensor");
    assert!(field(&app).unwrap().button.enabled);
    act(&mut app, devices(DevicesAction::Take(edit.field)));
    run_jobs(&mut app);
    run_jobs(&mut app);
    let card = area(&app, 0).usb.unwrap();
    let row = note(&card, "usb-usb-1-3").unwrap();
    assert_eq!(row.title, "Desk sensor");
    // Even in a narrow row, the full VID:PID comes first beneath the alias.
    assert!(row.subtitle.starts_with("abcd:0001"));
    assert!(row.subtitle.contains("Sensor"));
    assert!(field(&app).is_none());
    let check_identity = |app: &App| {
        let row = note(&area(app, 0).usb.unwrap(), "usb-usb-1-3").unwrap();
        assert_eq!(row.title, "Desk sensor");
        assert!(row.subtitle.starts_with("abcd:0001"));
        assert!(row.subtitle.contains("Sensor"));
    };
    let attached = &mut app.areas.devices.usb.facts.as_mut().unwrap().attached;
    assert!(attached.is_empty());
    attached.insert("usb-1-3".into());
    check_identity(&app);
    app.areas.devices.usb.facts.as_mut().unwrap().attached.clear();
    open(&mut app);
    check_identity(&app);
    open(&mut app);
    check_identity(&app);
    open(&mut app);
    set(&mut app, "");
    assert_eq!(field(&app).unwrap().button.label, "Reset");
    act(&mut app, devices(DevicesAction::Take(edit.field)));
    run_jobs(&mut app);
    run_jobs(&mut app);
    assert_eq!(note(&area(&app, 0).usb.unwrap(), "usb-usb-1-3").unwrap().title, "Sensor");
}

#[test]
fn usb_temporary_alias_cannot_move_to_a_replacement_on_the_same_port() {
    use guesthouse_ui::areas::devices::DevicesField;
    use guesthouse_ui::text_input::TextFieldId;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut ctx = (*app.context).clone();
    ctx.usb_devices = scratch.path("usb");
    let root = ctx.usb_devices.clone();
    plug(&root, "1-2", (1, 3), "Sensor", "ff");
    app.context = std::sync::Arc::new(ctx);
    act(&mut app, UiAction::SelectTab(TabId::Hardware));
    app.update(Message::Tick);
    run_jobs(&mut app);
    act(&mut app, devices(DevicesAction::UsbInfo("usb-1-3".into())));
    let field = area(&app, 0)
        .usb
        .unwrap()
        .rows
        .into_iter()
        .find_map(|row| match row {
            DevicesRow::Field(field) => Some(field),
            _ => None,
        })
        .unwrap();
    assert_eq!(field.subtitle, "This connection only");
    assert!(matches!(field.field, DevicesField::UsbAlias(_)));
    act(
        &mut app,
        UiAction::TextChanged { field: TextFieldId::Devices(field.field), value: "Desk sensor".into() },
    );
    act(&mut app, devices(DevicesAction::Take(field.field)));
    run_jobs(&mut app);
    run_jobs(&mut app);
    assert_eq!(note(&area(&app, 0).usb.unwrap(), "usb-usb-1-3").unwrap().title, "Desk sensor");
    std::fs::rename(root.join("1-2"), scratch.path("retired")).unwrap();
    plug(&root, "1-2", (1, 3), "Sensor", "ff");
    act(&mut app, devices(DevicesAction::LookAtUsb));
    run_jobs(&mut app);
    assert_eq!(note(&area(&app, 0).usb.unwrap(), "usb-usb-1-3").unwrap().title, "Sensor");
}

#[test]
fn usb_group_keeps_separate_inputs_and_clears_together_on_replacement() {
    use std::os::unix::fs::symlink;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut ctx = (*app.context).clone();
    ctx.usb_devices = scratch.path("usb");
    for (n, name, class, driver, length) in
        [(1, "Desk camera", 14u8, "uvcvideo", 18u8), (2, "Headset", 1, "snd-usb-audio", 12)]
    {
        plug(&ctx.usb_devices, &format!("1-{n}"), (1, n), name, &format!("{class:02x}"));
        symlink(driver, ctx.usb_devices.join(format!("1-{n}:1.0/driver"))).unwrap();
        let mut bytes = vec![0; 18];
        bytes[0] = 18;
        bytes[1] = 1;
        bytes[17] = 1;
        bytes.extend([
            9,
            2,
            18 + length,
            0,
            1,
            1,
            0,
            128,
            50,
            9,
            4,
            0,
            0,
            0,
            class,
            1,
            0,
            0,
            length,
            36,
            2,
            1,
            1,
            2,
        ]);
        bytes.resize(36 + usize::from(length), 0);
        scratch.write(&format!("usb/1-{n}/descriptors"), bytes);
    }
    scratch.write("usb/1-1:1.0/video4linux/video7/index", "0");
    scratch.write("usb/1-2:1.0/sound/card7/pcmC7D0c", "0");
    app.context = std::sync::Arc::new(ctx);
    act(&mut app, UiAction::SelectTab(TabId::Hardware));
    app.update(Message::Tick);
    run_jobs(&mut app);
    for (id, role) in [("usb-1-1", "Camera"), ("usb-1-2", "Microphone")] {
        act(&mut app, devices(DevicesAction::UsbInfo(id.into())));
        let instance = app.areas.devices.usb.editing.as_ref().unwrap().device.instance.unwrap();
        act(&mut app, devices(DevicesAction::UsbGroupMember { id: id.into(), instance, role: role.into() }));
    }
    let card = area(&app, 0).usb.unwrap();
    assert_eq!(note(&card, "usb-group").unwrap().subtitle, "Camera · Desk camera + Microphone · Headset");
    assert!(app.areas.devices.usb.facts.as_ref().unwrap().attached.is_empty());
    std::fs::rename(scratch.path("usb/1-2"), scratch.path("gone")).unwrap();
    plug(&scratch.path("usb"), "1-2", (1, 2), "Headset", "01");
    app.update(Message::Tick);
    run_jobs(&mut app);
    assert!(app.areas.devices.usb.group.is_empty());
    let card = area(&app, 0).usb.unwrap();
    assert!(note(&card, "usb-usb-1-2").unwrap().subtitle.contains("Just connected"));
    assert!(note(&card, "usb-group").is_none());
}

#[test]
fn usb_provider_requires_the_exact_group_and_keeps_stop_visible_after_clear() {
    use crate::actions::devices::usb::Member;
    use guesthouse_app_core::plugins::provider::Offer;
    use guesthouse_app_core::usb::UsbFunction;
    use guesthouse_plugins_core::Manifest;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut ctx = (*app.context).clone();
    ctx.usb_devices = scratch.path("usb");
    plug(&ctx.usb_devices, "1-1", (1, 1), "Video", "0e");
    plug(&ctx.usb_devices, "1-2", (1, 2), "Audio", "01");
    app.context = std::sync::Arc::new(ctx);
    act(&mut app, UiAction::SelectTab(TabId::Hardware));
    app.update(Message::Tick);
    run_jobs(&mut app);
    app.entry_mut("w11").unwrap().status.state = State::Running;
    let state = &mut app.areas.devices.usb;
    let facts = state.facts.as_mut().unwrap();
    facts.running = true;
    let profiles = Manifest::parse(include_str!("../../../../plugins/usb-profile-example/plugin.toml"))
        .unwrap()
        .usb_profiles;
    let id = "usb-profile-example";
    facts.providers.insert(
        id.into(),
        Offer { generation: "one".into(), profiles, active: None, busy: vec![], ended: None },
    );
    let cam = UsbFunction::Camera;
    let mic = UsbFunction::Microphone;
    facts.devices[0].functions = vec![cam];
    facts.devices[1].functions = vec![mic];
    state.group.push(Member { device: facts.devices[0].clone(), function: Some(cam) });
    assert!(facts.choices(&state.group).is_empty());
    state.group.push(Member { device: facts.devices[1].clone(), function: Some(mic) });
    facts.checked = false;
    assert!(facts.choices(&state.group).is_empty());
    facts.checked = true;
    let card = area(&app, 0).usb.unwrap();
    assert_eq!(note(&card, "usb-provider-0").unwrap().buttons[0].label, "Share info");
    let offer = app.areas.devices.usb.facts.as_mut().unwrap().providers.get_mut(id).unwrap();
    offer.active = Some("calls".into());
    offer.busy = vec!["usb-1-1".into(), "usb-1-2".into()];
    act(&mut app, devices(DevicesAction::ClearUsbGroup));
    let card = area(&app, 0).usb.unwrap();
    assert_eq!(note(&card, "usb-provider-0").unwrap().buttons[0].label, "Stop sharing");
    assert!(!note(&card, "usb-usb-1-1").unwrap().buttons[1].enabled);
}

mod approval;
mod apps;
mod automatic_ram;
mod driver_setup;
mod microphone;
mod plugin_disclosure;
mod streams;
mod usb_editor;
mod usb_sharing;
