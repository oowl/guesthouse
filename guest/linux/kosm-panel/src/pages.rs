//! The window's pages, in the shared window's pieces: Status (what the guest is), Monitor (how a
//! running 3D program draws: `monitor::page`), Programs (graphics.conf's lines) and x86-64 programs
//! (FEX's rule, Plasma's Steam switch, FEX's Vulkan thunk for single programs). The line along the
//! bottom says how the last thing went, beside the page's buttons.

use crate::conf::Route;
use crate::fex::{self, Rule};
use crate::guest::Kosmodrom;
use crate::tabs;
use crate::view::{Input, Panel, Tab};
use gpui::{
    AnyElement, Context, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use guesthouse_ui::Palette;
use guesthouse_ui::components::{BtnKind, clickable_btn, pill_badge, toggle_switch};
use guesthouse_ui::setup::{NoticeKind, button, caption, card, notice_banner, plain_row};

type Parts = Vec<AnyElement>;

/// The page the window is on, under its tabs.
pub fn build(panel: &Panel, p: &Palette, parts: &mut Parts, footer: &mut Parts, cx: &mut Context<Panel>) {
    // How the last thing went, on the left of the page's buttons.
    // Two of its lines are as high as a button, so a longer line doesn't move the buttons.
    footer.push(
        div()
            .flex_1()
            .min_w_0()
            .text_size(px(12.0))
            .line_height(px(16.0))
            .text_color(p.subtext)
            .child(panel.message.clone())
            .into_any_element(),
    );
    match panel.tab {
        Tab::Status => status(panel, p, parts),
        Tab::Monitor => parts.push(panel.monitor.clone().into_any_element()),
        Tab::Programs => programs(panel, p, parts, footer, cx),
        Tab::X86 => x86(panel, p, parts, cx),
    }
    if panel.tab != Tab::Programs {
        footer.push(button(
            "look-again",
            "Look again",
            false,
            true,
            p,
            cx.listener(|panel, _, _, cx| panel.refresh(cx)),
        ));
    }
}

/// The pages' names in a strip, as the app's window has its tabs.
pub fn tabs(panel: &Panel, p: &Palette, cx: &mut Context<Panel>) -> AnyElement {
    let names = Tab::ALL.map(|tab| (tab.label(), panel.tab == tab));
    tabs::strip("Kosmodrom settings", &names, p, |at| {
        let tab = Tab::ALL[at];
        cx.listener(move |panel, _, _, cx| panel.show(tab, cx))
    })
}

/// What the guest is: each row's name, what is the case on its right (Kosmodrom's state in a pill),
/// and under the name what that means, where it needs saying.
fn status(panel: &Panel, p: &Palette, parts: &mut Parts) {
    let (word, fg, bg) = match panel.seen.kosmodrom {
        Kosmodrom::Up => ("Up", p.green, p.green_bg),
        Kosmodrom::Gone => ("Gone", p.amber, p.amber_bg),
        Kosmodrom::Off => ("Off", p.subtext, p.surface1),
        Kosmodrom::NoDriver => ("Not there", p.red, p.red_bg),
    };
    let mut pill = Some(pill_badge(word, fg, bg, true).into_any_element());
    let rows = panel
        .seen
        .status(panel.file_default)
        .into_iter()
        .map(|fact| {
            let value = pill.take().unwrap_or_else(|| {
                div().text_size(px(12.0)).text_color(p.subtext).child(fact.value.clone()).into_any_element()
            });
            plain_row(fact.name, fact.detail.as_deref(), Some(value), p)
        })
        .collect();
    parts.push(card(rows, p));
}

/// Kosmodrom or Software, the chosen one marked, as the app's rows of choices.
fn route_chips(
    id: &str,
    chosen: Route,
    long: bool,
    p: &Palette,
    cx: &mut Context<Panel>,
    choose: impl Fn(&mut Panel, Route, &mut Context<Panel>) + Copy + 'static,
) -> Div {
    let mut row = div().flex_shrink_0().flex().items_center().gap(px(6.0));
    for route in Route::ALL {
        let active = route == chosen;
        let label = if long { route.label() } else { route.short_label() };
        let mut chip = div()
            .id(SharedString::from(format!("{id}-{}", route.word())))
            .role(gpui::Role::RadioButton)
            .aria_label(label)
            .aria_toggled(if active { gpui::Toggled::True } else { gpui::Toggled::False })
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .border_1()
            .whitespace_nowrap()
            .text_size(px(12.0))
            .child(label);
        chip = if active {
            chip.bg(p.accent_bg).border_color(p.accent).text_color(p.text)
        } else {
            chip.bg(p.surface0)
                .border_color(p.border)
                .text_color(p.subtext)
                .cursor(CursorStyle::PointingHand)
                .on_click(cx.listener(move |panel, _, _, cx| choose(panel, route, cx)))
        };
        row = row.child(chip);
    }
    row
}

/// A row of a card with controls of its own: a text field that takes the room, then the rest.
fn field_row(field: impl IntoElement) -> Div {
    div()
        .px(px(14.0))
        .py(px(9.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(div().flex_1().min_w_0().child(field))
}

fn programs(panel: &Panel, p: &Palette, parts: &mut Parts, footer: &mut Parts, cx: &mut Context<Panel>) {
    parts.push(caption(
        "Which way each program's Vulkan, and its OpenGL, goes. Kosmodrom draws on the Mac's GPU; Software \
         gives a program no GPU, so that it draws on the processors. A program started after saving follows \
         the change at once, the desktop itself from the next sign-in.",
        p,
    ));
    let default = route_chips("default", panel.conf.default.route, true, p, cx, |panel, route, cx| {
        panel.set_default(route, cx);
    });
    parts.push(card(
        vec![plain_row(
            "Every program not named below",
            Some(
                "The Mac app may set this line again at each start of the machine, from its own Graphics \
                 setting.",
            ),
            Some(default.into_any_element()),
            p,
        )],
        p,
    ));

    let mut rows: Vec<Div> = Vec::new();
    for (index, rule) in panel.conf.rules.iter().enumerate() {
        let name = panel.field(Input::Rule(index), format!("rule-{index}"), "", true, p, cx);
        let route =
            route_chips(&format!("rule-{index}"), rule.route, false, p, cx, move |panel, route, cx| {
                panel.set_route(index, route, cx);
            });
        let remove = clickable_btn(
            format!("rule-{index}-remove"),
            "Remove",
            BtnKind::Secondary,
            true,
            p,
            cx.listener(move |panel, _, _, cx| panel.remove_rule(index, cx)),
        );
        rows.push(field_row(name).child(route).child(remove));
    }
    let new_name = panel.field(
        Input::NewRule,
        "new-rule",
        "Name, e.g. vkcube, or a path such as /home/*/tools/*",
        true,
        p,
        cx,
    );
    let new_route = route_chips("new-rule", panel.new_route, false, p, cx, |panel, route, cx| {
        panel.set_new_route(route, cx);
    });
    let add = clickable_btn(
        "new-rule-add",
        "Add",
        BtnKind::Secondary,
        true,
        p,
        cx.listener(|panel, _, _, cx| panel.add_rule(cx)),
    );
    rows.push(field_row(new_name).child(new_route).child(add));
    parts.push(card(rows, p));
    parts.push(caption(
        "A name is a program's file name, a path starts with /; shell patterns such as * work. The first \
         line that names a program wins. An x86-64 program under FEX counts by its own name.",
        p,
    ));

    footer.push(button(
        "undo",
        "Undo changes",
        false,
        panel.dirty && !panel.busy,
        p,
        cx.listener(|panel, _, _, cx| panel.undo(cx)),
    ));
    footer.push(button(
        "save",
        "Save…",
        true,
        panel.dirty && !panel.busy,
        p,
        cx.listener(|panel, _, _, cx| panel.save(cx)),
    ));
}

fn x86(panel: &Panel, p: &Palette, parts: &mut Parts, cx: &mut Context<Panel>) {
    let seen = &panel.seen;
    let mut notes: Vec<String> = Vec::new();
    if seen.fex.is_none() {
        notes.push("FEX is not installed, so no x86-64 program runs here.".to_owned());
    }
    if !seen.fex_script {
        notes.push("kosm-mesa is not installed.".to_owned());
    } else if !seen.x86_driver {
        notes.push(
            "This package has no Kosmodrom driver for x86-64 programs (Debian and Ubuntu have none yet): \
             they find no GPU."
                .to_owned(),
        );
    }
    if seen.rule == Rule::Own {
        if seen.x86_driver {
            notes.push(format!(
                "{} is a file of its own, not kosm-mesa's; it is left as it is. To have the rule, add \
                 \"Env\": \"VK_DRIVER_FILES={}\" to its Config.",
                fex::CONFIG,
                fex::ICD
            ));
        } else {
            notes
                .push(format!("{} is a file of its own, not kosm-mesa's; it is left as it is.", fex::CONFIG));
        }
    }
    if !notes.is_empty() {
        parts.push(notice_banner(NoticeKind::Info, None, &notes.join(" "), p));
    }

    let rule_on = seen.rule == Rule::On;
    let can_switch =
        seen.fex.is_some() && seen.x86_driver && seen.fex_script && seen.rule != Rule::Own && !panel.busy;
    let rule = toggle_switch(
        "fex-rule",
        rule_on,
        can_switch,
        p,
        cx.listener(move |panel, _, _, cx| panel.set_rule(!rule_on, cx)),
    );
    let mut rows = vec![plain_row(
        "x86-64 programs draw on Kosmodrom",
        Some("FEX's rule for every x86-64 program it starts, Steam and its games too."),
        Some(rule.into_any_element()),
        p,
    )];
    if let Some(quiet) = seen.steam_quiet {
        let switch = toggle_switch(
            "steam-quiet",
            quiet,
            true,
            p,
            cx.listener(move |panel, _, _, cx| panel.set_steam_quiet(!quiet, cx)),
        );
        rows.push(plain_row(
            "Steam steps aside while a game runs",
            Some(
                "Under Plasma: Steam's windows are minimized while a game's window is open, so its web view \
                 stops drawing.",
            ),
            Some(switch.into_any_element()),
            p,
        ));
    }
    parts.push(card(rows, p));
    parts.push(advanced(panel, p, cx));
}

/// FEX's Vulkan thunk for single programs, folded until it is asked for.
fn advanced(panel: &Panel, p: &Palette, cx: &mut Context<Panel>) -> AnyElement {
    let seen = &panel.seen;
    let toggle = div()
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.accent)
        .child(if panel.advanced { "Hide" } else { "Show" })
        .into_any_element();
    let header = div().child(
        div()
            .id("advanced")
            .cursor(CursorStyle::PointingHand)
            .on_click(cx.listener(|panel, _, _, cx| panel.toggle_advanced(cx)))
            .child(plain_row("Advanced: FEX's Vulkan thunk for single programs", None, Some(toggle), p)),
    );
    let mut rows: Vec<Div> = vec![header];
    if !panel.advanced {
        return card(rows, p);
    }
    rows.push(div().px(px(14.0)).py(px(11.0)).child(notice_banner(
        NoticeKind::Warning,
        Some("Only for one game at a time"),
        "With the thunk an x86-64 program's Vulkan calls go straight to the machine's own Kosmodrom driver \
         instead of the x86-64 one. Some games run faster that way. It is not the rule because with it many \
         programs on Wayland fail at once, Steam's window among them: use it only for one game at a time, and \
         take it away if the program no longer starts. It is this account's setting (~/.fex-emu/AppConfig).",
        p,
    )));
    if seen.thunks.is_empty() {
        rows.push(
            div()
                .px(px(14.0))
                .py(px(11.0))
                .text_size(px(12.0))
                .text_color(p.subtext)
                .child("No program has the thunk."),
        );
    }
    for thunk in &seen.thunks {
        let right = if thunk.ours {
            let name = thunk.name.clone();
            clickable_btn(
                format!("thunk-{}-remove", thunk.name),
                "Take it away",
                BtnKind::Secondary,
                true,
                p,
                cx.listener(move |panel, _, _, cx| panel.remove_thunk(&name, cx)),
            )
            .into_any_element()
        } else {
            div()
                .text_size(px(12.0))
                .text_color(p.muted)
                .child("its own file, not changed here")
                .into_any_element()
        };
        rows.push(plain_row(&thunk.name, None, Some(right), p));
    }
    let usable = seen.fex.is_some() && seen.host_thunks && seen.arm_driver;
    let placeholder = if seen.fex.is_some() && !seen.host_thunks {
        "FEX's thunks are not installed"
    } else {
        "The program's file name, e.g. cs2"
    };
    let name = panel.field(Input::Thunk, "thunk-name", placeholder, usable, p, cx);
    let add = clickable_btn(
        "thunk-add",
        "Use the thunk",
        BtnKind::Secondary,
        usable,
        p,
        cx.listener(|panel, _, _, cx| panel.add_thunk(cx)),
    );
    rows.push(field_row(name).child(add));
    card(rows, p)
}
