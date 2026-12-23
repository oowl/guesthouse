//! New Machine's second step: what the disc or system makes, the system and desktop to install, its
//! disc or image, the machine's sizes and where its disk goes, its card, the account, remote access,
//! lean Windows and the recipe.

use super::parts::{
    BAR, FIELD, Number, SHEET, field_row, foot_with, lead, number_row, progress, side_by_side, small,
    switch_row, waiting,
};
use super::{act, answer, button, with_monitor};
use crate::areas::PageCx;
use crate::areas::new_machine::{
    AccessVm, AccountVm, ChoiceVm, DetailsVm, NewMachineAction, NewMachineDialogVm, NewMachineField,
    NumberVm, RecipesVm, Secret, SourceRowVm, WindowsIsoVm,
};
use crate::areas::rows::{Explain, RowText, row};
use crate::components::{
    BtnKind, Section, clickable_btn, large_btn, section, setting_block, setting_row, toggle_switch,
};
use crate::sheet::{scroll, sheet};
use crate::text_input::TextFieldId;
use gpui::{AnyElement, App, ClickEvent, Div, IntoElement, ParentElement, Stateful, Styled, Window, div, px};

const DISK_STEP: i32 = 16;
/// A password's Show and Hide have one width, so that the field stays put as one turns to the other.
const SHOW: f32 = 58.0;
/// GTK's draft settings were applied once the machine was made, before its first start; here the
/// machine is made, not started, and its own settings are what the row opens.
const ALL_SETTINGS: &str = "Display, network, sharing and more. Open makes the machine without starting it.";

pub(super) fn page(dialog: &NewMachineDialogVm, details: &DetailsVm, cx: &PageCx) -> Stateful<Div> {
    let about = &details.verdict_text;
    let body = scroll("nm-details-scroll")
        .children((!about.is_empty()).then(|| lead(about, cx)))
        .child(made_from(details, !dialog.creating, cx))
        .child(waiting(details.ready, hardware(details, cx)))
        .children(details.account.as_ref().map(|account| account_section(account, cx)))
        .children(details.access.as_ref().map(|access| access_section(access, cx)))
        .children(windows_section(details, cx))
        .children(details.recipes.as_ref().map(|recipes| recipe_section(recipes, cx)))
        .children(details.show_all_settings.then(|| {
            let click = with_monitor(cx, NewMachineAction::AllSettings);
            let open =
                clickable_btn("nm-all-settings", "Open", BtnKind::Secondary, dialog.can_create, cx.p, click);
            section("", cx.p).child(setting_row("All Settings", ALL_SETTINGS, open.into_any_element(), cx.p))
        }));
    sheet("nm-details", &details.verdict_title, SHEET, cx).child(body).child(buttons(dialog, cx))
}

/// Back at the left, Cancel and Create at the right, and why Create waits.
fn buttons(dialog: &NewMachineDialogVm, cx: &PageCx) -> Div {
    let idle = !dialog.creating;
    let back = answer(cx, "nm-back", "Back", BtnKind::Secondary, idle, NewMachineAction::Back);
    let cancel = answer(cx, "nm-cancel", "Cancel", BtnKind::Secondary, idle, NewMachineAction::Cancel);
    let create = large_btn(
        "nm-create",
        if idle { "Create" } else { "Creating…" },
        BtnKind::Primary,
        dialog.can_create,
        cx.p,
        with_monitor(cx, NewMachineAction::Create),
    );
    let note = dialog.note.as_deref().map(|note| (note, cx.p.muted));
    foot_with(note, Some(back), [cancel, create.into_any_element()])
}

/// What it is installed from, and its name.
fn made_from(details: &DetailsVm, can_choose: bool, cx: &PageCx) -> Section {
    let system = details.system.as_ref().map(|choice| {
        choice_row("System", "nm-system", choice, can_choose, NewMachineAction::ChooseSystem, cx)
    });
    let desktop = details.desktop.as_ref().map(|choice| {
        choice_row("Desktop", "nm-desktop", choice, can_choose, NewMachineAction::ChooseDesktop, cx)
    });
    let disc = match (&details.disc, &details.windows_iso) {
        (Some(disc), Some(windows)) => Some(windows_iso(disc, windows, cx)),
        (Some(disc), None) => Some(source_row(
            "Disc",
            "nm-disc",
            disc,
            disc.can_download.then_some(NewMachineAction::DownloadDisc),
            NewMachineAction::ChooseDisc,
            cx,
        )),
        (None, _) => None,
    };
    let image = details.image.as_ref().map(|image| {
        let download = Some(NewMachineAction::DownloadImage);
        source_row("Image", "nm-image", image, download, NewMachineAction::ChooseImage, cx)
    });
    let name = field_row("Name", "", None, field(NewMachineField::Name, &details.name, cx), cx);
    section("", cx.p)
        .children(system)
        .children(desktop)
        .children(disc)
        .children(image)
        .children(details.play.map(|on| play_row(on, details, cx)))
        .child(name)
}

/// A few choices, and a line about the chosen one.
fn choice_row(
    title: &str,
    id: &str,
    choice: &ChoiceVm,
    enabled: bool,
    action: fn(usize) -> NewMachineAction,
    cx: &PageCx,
) -> Div {
    let choices = cx.choices(id, &choice.labels, choice.chosen, enabled, move |n| act(action(n)));
    setting_block(title, &choice.subtitle, div().flex().child(choices).into_any_element(), cx.p)
}

/// The disc or the image: what is chosen, and the ways to get one.
fn source_row(
    title: &str,
    id: &str,
    source: &SourceRowVm,
    download: Option<NewMachineAction>,
    choose: NewMachineAction,
    cx: &PageCx,
) -> Div {
    let get = download
        .map(|action| small(format!("{id}-download"), "Download", source.can_choose, act(action), cx));
    let choose = small(format!("{id}-choose"), "Choose", source.can_choose, act(choose), cx);
    let end = side_by_side(get.into_iter().chain([choose]).map(IntoElement::into_any_element));
    setting_row(title, &source.subtitle, end, cx.p)
}

/// Windows on a Mac: the ways to its installer, and how far it is checked.
fn windows_iso(disc: &SourceRowVm, windows: &WindowsIsoVm, cx: &PageCx) -> Div {
    let can = disc.can_choose;
    let ask = |id, label, action| button(cx, id, label, BtnKind::Secondary, can, action);
    let mut ways = Vec::new();
    // Once Microsoft's page is open, its link is what is waited for, so pasting it comes first.
    if windows.paste {
        let emit = (cx.emit)();
        let paste = move |_: &ClickEvent, window: &mut Window, app: &mut App| {
            let text = app.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
            emit(act(NewMachineAction::PasteWindowsLink(Secret(text))), window, app);
        };
        let label = "Paste Link and Download";
        ways.push(
            clickable_btn("nm-windows-paste", label, BtnKind::Primary, can, cx.p, paste).into_any_element(),
        );
    }
    ways.push(ask("nm-disc-download", "Get Windows 11 from Microsoft", NewMachineAction::DownloadDisc));
    ways.push(ask("nm-disc-choose", "Choose an ISO", NewMachineAction::ChooseDisc));
    if windows.confirm {
        ways.push(ask("nm-windows-own", "Use My Own ISO", NewMachineAction::TrustWindowsIso));
    }
    let below = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .children(windows.progress.map(|share| progress(share, cx.p)))
        .child(side_by_side(ways));
    setting_block("Windows Installer", &disc.subtitle, below.into_any_element(), cx.p)
}

/// Play services, with what microG does and doesn't behind the row's info button.
fn play_row(on: bool, details: &DetailsVm, cx: &PageCx) -> Div {
    let switch = toggle_switch("nm-switch-play", on, true, cx.p, cx.on(act(NewMachineAction::TogglePlay)));
    let open = details.play_open.then_some("nm-play");
    let explain = Explain { open, action: &|_| act(NewMachineAction::ExplainPlay) };
    let text = RowText {
        id: "nm-play",
        title: "Play Services",
        subtitle: "Through microG, open source",
        info: &details.play_note,
    };
    row(cx, text, &explain, Some(switch.into_any_element()), None)
}

/// The sizes, where the disk goes, the card and its driver, and what runs it.
fn hardware(details: &DetailsVm, cx: &PageCx) -> Section {
    let ready = details.ready;
    let number =
        |title, id, number: &NumberVm, unit: &str, step: i32, action: fn(i32) -> NewMachineAction| {
            let value = Number {
                id,
                title,
                about: &number.subtitle,
                value: format!("{}{unit}", number.value),
                can_less: ready && number.can_less,
                can_more: ready && number.can_more,
                less: act(action(-step)),
                more: act(action(step)),
            };
            number_row(value, cx)
        };
    let keep = details.can_keep_place.then(|| {
        let action = NewMachineAction::KeepPlace;
        button(cx, "nm-place-keep", "With the Machine", BtnKind::Secondary, ready, action)
    });
    let choose = act(NewMachineAction::ChoosePlace);
    let choose = small("nm-place-choose", "Choose", ready, choose, cx).into_any_element();
    let place = side_by_side(keep.into_iter().chain([choose]));
    let card = details.cards.as_ref().map(|(labels, chosen, note)| {
        let cards = cx.choices("nm-card", labels, *chosen, ready, |n| act(NewMachineAction::ChooseCard(n)));
        setting_block("Graphics Card", note, div().flex().child(cards).into_any_element(), cx.p)
    });
    let backend = details.backend.as_ref().map(|backend| {
        let labels = ["QEMU", "Native (Experimental)"].map(String::from);
        let can = ready && backend.can_choose;
        let choose = |n| act(NewMachineAction::ChooseNative(n == 1));
        let choices = cx.choices("nm-backend", &labels, usize::from(backend.native), can, choose);
        setting_block("Backend", &backend.note, div().flex().child(choices).into_any_element(), cx.p)
    });
    section("Hardware", cx.p)
        .child(number("Cores", "nm-cores", &details.cores, "", 1, NewMachineAction::Cores))
        .child(number("Memory", "nm-ram", &details.ram, " GiB", 1, NewMachineAction::Ram))
        .child(number("Disk", "nm-disk", &details.disk, " GiB", DISK_STEP, NewMachineAction::Disk))
        .child(setting_row("Disk Location", &details.place, place, cx.p))
        .children(card)
        .children(driver_row(details, cx))
        .children(backend)
}

/// AMD's or Intel's driver, taken out of the maker's installer.
fn driver_row(details: &DetailsVm, cx: &PageCx) -> Option<Div> {
    let driver = details.driver.as_ref()?;
    let end = match driver.progress {
        Some(share) => div().w(px(BAR)).child(progress(share, cx.p)).into_any_element(),
        None => {
            let choose = act(NewMachineAction::ChooseDriver);
            small("nm-driver-choose", "Choose", driver.can_choose, choose, cx).into_any_element()
        }
    };
    // Two texts, neither of which knows how the other ends, so each has a line of its own.
    let about = format!("{}\n{}", driver.subtitle, driver.more);
    Some(setting_row(&driver.title, about.trim(), end, cx.p))
}

fn field(which: NewMachineField, value: &str, cx: &PageCx) -> AnyElement {
    let id = match which {
        NewMachineField::Name => "nm-name",
        NewMachineField::User => "nm-user",
        NewMachineField::Password => "nm-password",
    };
    cx.text_field(id, TextFieldId::NewMachine(which), value, "").into_any_element()
}

fn account_section(account: &AccountVm, cx: &PageCx) -> Section {
    // The password shows dots, and Show or Hide beside them.
    let label = if account.revealed { "Hide" } else { "Show" };
    let show = small("nm-password-show", label, true, act(NewMachineAction::TogglePassword), cx);
    let password = div()
        .w(px(FIELD))
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(div().flex_1().min_w_0().child(field(NewMachineField::Password, &account.password.0, cx)))
        .child(show.w(px(SHOW)));
    let user = field(NewMachineField::User, &account.user, cx);
    section("Account", cx.p)
        .note(&account.note)
        .child(field_row("User Name", "", account.user_problem.as_deref(), user, cx))
        .child(field_row(
            "Password",
            "",
            account.password_problem.as_deref(),
            password.into_any_element(),
            cx,
        ))
}

fn access_section(access: &AccessVm, cx: &PageCx) -> Section {
    section("Remote Access", cx.p)
        .note(&access.note)
        .child(switch_row(
            "nm-switch-Remote Desktop",
            ("Remote Desktop", &access.remote_desktop_note),
            (access.remote_desktop, true),
            act(NewMachineAction::ToggleRemoteDesktop),
            None,
            cx,
        ))
        .child(switch_row(
            "nm-switch-SSH",
            ("SSH", &access.ssh_note),
            (access.ssh, access.can_ssh),
            act(NewMachineAction::ToggleSsh),
            None,
            cx,
        ))
}

/// What only Windows has: lean, and folders its virus scanning leaves out. Show says all of each.
fn windows_section(details: &DetailsVm, cx: &PageCx) -> Option<Section> {
    let show = |id, action| Some(small(id, "Show", true, act(action), cx).into_any_element());
    let lean = details.lean.as_ref().map(|(on, about)| {
        let title = "Lean Windows";
        let show = show("nm-show-Lean Windows", NewMachineAction::ShowLean);
        let toggle = act(NewMachineAction::ToggleLean);
        switch_row("nm-switch-Lean Windows", (title, about), (*on, true), toggle, show, cx)
    });
    let scanning = details.skip_scanning.as_ref().map(|(on, about)| {
        let title = "Leave Folders Out of Virus Scanning";
        let show = show("nm-show-Leave Folders Out of Virus Scanning", NewMachineAction::ShowSkipScanning);
        let toggle = act(NewMachineAction::ToggleSkipScanning);
        switch_row(
            "nm-switch-Leave Folders Out of Virus Scanning",
            (title, about),
            (*on, true),
            toggle,
            show,
            cx,
        )
    });
    (lean.is_some() || scanning.is_some()).then(|| section("Windows", cx.p).children(lean).children(scanning))
}

fn recipe_section(recipes: &RecipesVm, cx: &PageCx) -> Section {
    let choices = cx.choices("nm-recipe", &recipes.labels, recipes.chosen, true, |n| {
        act(NewMachineAction::ChooseRecipe(n))
    });
    let show = act(NewMachineAction::ShowRecipe);
    let show = small("nm-recipe-show", "Show", recipes.can_show, show, cx);
    let line = div()
        .w_full()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(12.0))
        .child(div().flex_1().min_w_0().flex().child(choices))
        .child(show);
    section("Recipe", cx.p).note(&recipes.note).child(setting_block(
        "Set Up For",
        &recipes.subtitle,
        line.into_any_element(),
        cx.p,
    ))
}
