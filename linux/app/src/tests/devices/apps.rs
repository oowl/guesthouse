//! The Apps tab: what it lists and says as its switch and the machine change.

use super::{area, devices};
use crate::app::Message;
use crate::tests::{act, app_with, machines, run_jobs};
use guesthouse_app_core::tasks::State;
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::areas::devices::{DevicesAction, DevicesSwitch};
use guesthouse_ui::{TabId, UiAction};

#[test]
fn the_apps_tab_follows_the_switch_and_the_machine() {
    use guesthouse_app_core::app_windows::page;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    assert!(area(&app, 1).apps.is_none(), "only a Windows machine has app windows");
    act(&mut app, UiAction::SelectTab(TabId::Apps));
    let apps = area(&app, 0).apps.unwrap();
    assert!(!apps.switch.can_edit, "the switch waits for its file to be read");
    app.update(Message::Tick);
    assert!(app.jobs.whats().contains(&"apps w11".to_owned()), "{:?}", app.jobs.whats());
    run_jobs(&mut app);
    let apps = area(&app, 0).apps.unwrap();
    assert!(!apps.switch.on && apps.switch.can_edit);
    assert_eq!(apps.message.as_deref(), Some(page::SWITCH_OFF_BODY));
    assert_eq!(apps.count, None);
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::AppWindows)));
    assert!(!area(&app, 0).apps.unwrap().switch.can_edit, "greyed while it is written");
    run_jobs(&mut app);
    app.update(Message::Tick);
    run_jobs(&mut app);
    let apps = area(&app, 0).apps.unwrap();
    assert!(apps.switch.on);
    assert_eq!(apps.heading, page::HEADING_LAUNCHER);
    assert_eq!(apps.message, Some(page::off_and_none("Windows 11")));
    assert_eq!(apps.count, Some(page::launcher_count_text(0)));
    // Running, the guest is asked; with no guest there, the page says why and offers Try Again.
    app.entry_mut("w11").unwrap().status.state = State::Running;
    app.update(Message::Tick);
    run_jobs(&mut app);
    let apps = area(&app, 0).apps.unwrap();
    assert_eq!(apps.heading, page::HEADING_FOUND);
    assert!(apps.try_again, "{:?}", apps.message);
    // As the GTK page, a problem goes to the log once.
    assert_eq!(app.jobs.whats(), ["log apps page"]);
    act(&mut app, devices(DevicesAction::LookAtApps));
    assert!(area(&app, 0).apps.unwrap().looking);
    // Started before the switch was on, it has no way in, which is no reason to say it has no programs.
    app.areas.devices.apps.shown.as_mut().unwrap().forward = Some(false);
    assert_eq!(area(&app, 0).apps.unwrap().message, Some(page::restart_and_none("Windows 11")));
}

#[test]
fn a_program_s_icon_from_the_launcher_shows_and_one_with_none_has_the_letter() {
    use crate::actions::devices::apps::solid_png;
    use guesthouse_app_core::app_windows::Launch;
    use guesthouse_app_core::app_windows::launcher::{self, Program};
    use guesthouse_app_core::app_windows::set_on;
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let machine = app.entry("w11").unwrap().machine.clone();
    set_on(&app.context, &machine, true).unwrap();
    let program = |name: &str, icon: Option<Vec<u8>>| Program {
        name: name.into(),
        exe: format!("{name}.exe"),
        launch: Launch::App(format!("{name}.exe")),
        icon,
    };
    launcher::add(&app.context, &machine, &program("Steam", Some(solid_png(32, [9, 9, 9, 255])))).unwrap();
    launcher::add(&app.context, &machine, &program("Notepad", None)).unwrap();
    act(&mut app, UiAction::SelectTab(TabId::Apps));
    app.update(Message::Tick);
    run_jobs(&mut app);
    let apps = area(&app, 0).apps.unwrap();
    let icon = |name: &str| {
        apps.programs.iter().find(|row| row.name.starts_with(name)).map(|row| row.icon.is_some())
    };
    assert_eq!(icon("Steam"), Some(true), "{:?}", apps.programs);
    assert_eq!(icon("Notepad"), Some(false));
}
