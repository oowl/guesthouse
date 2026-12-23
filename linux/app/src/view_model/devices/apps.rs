//! The Apps tab's view-model: the GTK app's `settings/apps.rs` drawing, in its words, which are
//! `guesthouse_app_core::app_windows::page`'s.

use crate::actions::devices::apps::AppsState;
use guesthouse_app_core::app_windows::page::{self, Body};
use guesthouse_app_core::machine::Machine;
use guesthouse_ui::areas::devices::{AppsVm, DevicesSwitch, ProgramVm, SwitchVm};

pub fn apps(machine: &Machine, state: &AppsState) -> AppsVm {
    let shown = state.shown.as_ref().filter(|shown| shown.machine == machine.id);
    let mut vm = AppsVm {
        switch: SwitchVm {
            key: DevicesSwitch::AppWindows,
            title: page::SWITCH_TITLE.to_owned(),
            subtitle: page::SWITCH_SUBTITLE.to_owned(),
            info: page::SWITCH_INFO.to_owned(),
            on: shown.is_some_and(|shown| shown.on),
            can_edit: shown.is_some() && !state.switching,
        },
        heading: page::HEADING_FOUND.to_owned(),
        footnote: page::FOOTNOTE.to_owned(),
        ..AppsVm::default()
    };
    // Until the first read the switch's file isn't known: the page says it is looking.
    let Some(shown) = shown else {
        vm.message = Some(page::LOOKING.to_owned());
        vm.looking = true;
        return vm;
    };
    let name = &machine.name;
    let body = shown.body();
    vm.note = page::start_note(&shown.situation()).map(str::to_owned);
    if matches!(body, Body::MachineOff | Body::Paused | Body::NeedsRestart) {
        vm.heading = page::HEADING_LAUNCHER.to_owned();
    }
    if !matches!(body, Body::SwitchedOff | Body::Waiting(_)) {
        vm.count = Some(page::launcher_count_text(shown.entries));
    }
    if let Some(text) = page::placeholder(body, name) {
        vm.message = Some(text);
        return vm;
    }
    if body == Body::Ask && shown.found.is_none() {
        match &state.problem {
            // A look that tries again by itself keeps the button: it asks at once.
            Some((text, _)) if !state.looking => {
                vm.message = Some(text.clone());
                vm.try_again = true;
            }
            _ => {
                vm.message = Some(page::LOOKING.to_owned());
                vm.looking = true;
            }
        }
        return vm;
    }
    match body {
        Body::MachineOff => vm.message = Some(page::off_note(name)),
        Body::Paused => vm.message = Some(page::paused_note(name)),
        _ => {}
    }
    // The GTK app said it in each Open's tooltip.
    if body == Body::NeedsRestart {
        vm.message = Some(page::OPEN_WAITS.to_owned());
    }
    if shown.rows.is_empty() {
        vm.message = Some(match body {
            Body::MachineOff => page::off_and_none(name),
            Body::Paused => page::paused_and_none(name),
            Body::NeedsRestart => page::restart_and_none(name),
            _ => page::nothing_found(name),
        });
        return vm;
    }
    let otherwise = match body {
        Body::NeedsRestart => page::AFTER_RESTART,
        Body::Paused => page::CONTINUES_MACHINE,
        _ => page::STARTS_MACHINE,
    };
    let (kept, left_out) = page::shown(&shown.rows, state.show_all);
    vm.programs = kept
        .into_iter()
        .map(|row| ProgramVm {
            id: row.app_id.clone(),
            name: row.name.clone(),
            subtitle: page::open_text(row.open, otherwise),
            icon: shown.images.get(&row.app_id).cloned(),
            can_open: body != Body::NeedsRestart,
            opening: state.opening.contains(&row.app_id),
            in_launcher: row.in_launcher,
        })
        .collect();
    vm.more = (left_out > 0).then(|| page::more_text(left_out));
    vm
}
