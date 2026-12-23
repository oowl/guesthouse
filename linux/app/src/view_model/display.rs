//! What the Display area shows for one machine, in the GTK app's words and on its pages: the Display
//! and Viewer cards on the Display tab (`settings/display.rs`), the GPU card on the Overview
//! (`windows_card.rs`, `gpu_preview.rs`, `linux_gpu.rs`, `gpu_choice.rs`, `macos.rs`, `android.rs`),
//! and the Graphics card on the Advanced tab (`display.rs`' expert switches, `nvapi_wrapper.rs`,
//! `stream_clocks.rs`). What only files say comes from the area's facts (`actions/display/facts.rs`);
//! a row that needs them waits for them. Its actions are `actions/display.rs`; the window's side is
//! `shared/ui/src/areas/display.rs`.

use crate::actions::display::facts::{
    DisplayFacts, LINUX_NVIDIA, MACOS_NVIDIA, amd_choices, android_choices,
};
use crate::actions::display::{custom_range, driver_note};
use crate::app::{App, Entry};
use guesthouse_app_core::android_setup::PLAY_NOTE;
use guesthouse_app_core::card_choice::machines_choice;
use guesthouse_app_core::display::Driver;
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::machine::{Kind, Machine, REFRESH_RATES, SCREENS, macos_rates};
use guesthouse_app_core::screen::keys::{FULLSCREEN_KEYS, OVERLAY_KEYS};
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_ui::areas::display::{
    ButtonVm, CardVm, ChoiceVm, DisplayAction, DisplayArea, DisplayChoice, DisplayRow, DisplaySwitch, NoteVm,
    RateVm, ScreenSizeVm, SwitchVm,
};

const RATE_NOTE: &str = "Set at each start";
const BASIC_NOTE: &str = "Windows is on its basic display, which has one rate";
const RATE_INFO: &str = "Windows gets the rate each time the machine starts, or at once if it runs on the display \
                         driver. Its basic display has only one.";
const HDR_NOTE: &str = "At the next start, or at once if it's running";
const WINDOW_SPEED_NOTE: &str = "Windows copies every frame of a program that draws in a window, unless it counts \
                                 the program as a game. On, no program outside the Windows folder is held back \
                                 that way, which can double its frame rate. On NVIDIA it also has Vulkan and \
                                 OpenGL present through DXGI, without their copy of every frame. Turn it off if a \
                                 program's window flickers or stays blank. Takes effect when the machine starts.";
const DRIVER_NOTE: &str = "Guesthouse's display driver is signed on each machine with a certificate made for it, \
                           which Windows trusts as a root. Its private key is deleted before the install.";
const DIRECT_NOTE: &str = "Hands the guest's frames to your desktop as they are, so they can reach the display \
                           sooner, and HDR can where the desktop shows it. Turn it off if the picture goes wrong.";
const OVERLAY_NOTE: &str = "Shows frames a second and the host GPU's load over the screen.";
const BAR_NOTE: &str =
    "The bar over the screen hides, and comes back when the pointer rests at the top edge of the window.";
const MATCH_NOTE: &str =
    "Windows' screen takes the size of the viewer's window. The screen size above is what it starts with.";
const CARD_NOTE: &str = "Windows here was installed for this card's maker. It can move to another card of the same \
                         maker while it's off. For another maker's card, make a new machine.";
const AMD_NOTE: &str = "An AMD card gives the guest a virtio GPU on it. The guest builds its Mesa for it once, and \
                        again when its distro updates Mesa. If that fails, it goes on with Venus, which needs no \
                        build. An Intel card on the xe driver goes the same way, as an experiment.";
const PREVIEW_NOTE: &str = "This is a preview, and it has only run on my PC. If it can't start, or with it off, \
                            Ubuntu boots with a plain screen and says why.";
const LINUX_GPU_NOTE: &str = "For a Linux you installed here yourself, on Fedora, Debian, Ubuntu, Arch or openSUSE. \
                              The VM gets the driver image and runs in the GPU's jail. The desktop stays on this \
                              screen, and the GPU is for programs. A preview: so far it has only run on my PC.";
const SETUP_BODY: &str = "Run these once as root in the guest, then reboot it. nvfwd-check says what works.";
const SETUP: &str = "mount -o ro LABEL=NVFWD_DRIVER /mnt\nbash /mnt/setup/setup-own.sh";
const MACOS_NOTE: &str = "macOS draws through reims-vgpu on this PC's GPU, and its screen and input come through \
                          this window. A preview: so far it has only run on my PC, on an NVIDIA card.";
const MACOS_CARD_NOTE: &str = "The card macOS draws on. An AMD card has not been tried yet.";
const ANDROID_NOTE: &str = "Android draws through QEMU's virtio GPU on this PC's card: OpenGL ES through virgl and \
                            Vulkan through Venus. Its screen and input come through this window. A preview.";
const ANDROID_CARD_NOTE: &str = "The card Android draws on. An Intel card has not been tried yet.";
const DLSS_NOTE: &str = "NVIDIA's NVAPI won't tell DLSS which card it's on in a virtual machine, so Guesthouse puts \
                         its own NVAPI in Windows' place for it. It isn't signed, and some games' anti-cheat refuses \
                         to start with it. Turn this off for those games, and NVIDIA's goes back. Takes effect when \
                         the machine starts.";
const CLOCKS_NOTE: &str = "While another device views this machine's screen, the card's memory clock is held at its \
                           highest, so each change on the desktop is sent in a few milliseconds instead of tens. \
                           The card then draws about as much as under load even when idle, 100 W rather than 17 W \
                           on an RTX 3080 Ti, until half a minute after the device has gone. Turned off, the card \
                           clocks itself. Takes effect at once.";
const VM_MUST_BE_OFF: &str = "The VM must be off to change this.";

pub fn fill(app: &App, entry: &Entry, area: &mut DisplayArea) {
    let (machine, status) = (&entry.machine, &entry.status);
    let state = &app.areas.display;
    let facts = state.facts.as_ref().filter(|facts| facts.machine == machine.id);
    area.explained = state.explained.clone();
    if machine.kind == Kind::Windows {
        area.screen = Some(ScreenSizeVm {
            sizes: SCREENS.iter().map(|size| (*size).to_owned()).collect(),
            chosen: SCREENS.iter().position(|size| *size == machine.screen).unwrap_or(0),
            can_edit: !status.busy,
        });
        let custom = state.custom.as_ref().filter(|(on, _)| *on == machine.id).map(|(_, text)| text.clone());
        let refused = state.refused.as_ref().filter(|(on, _)| *on == machine.id).map(|(_, why)| why.clone());
        area.rate = Some(rate(machine, status, custom, refused));
        area.display_rows = display_rows(machine, status, facts);
    }
    if machine.macos() && facts.is_some_and(|facts| facts.macos_display_modes) {
        area.screen = Some(ScreenSizeVm {
            sizes: SCREENS
                .iter()
                .map(|size| {
                    let rates = macos_rates(size);
                    if let [only] = rates {
                        format!("{size} · {only} Hz")
                    } else {
                        format!("{size} · up to {} Hz", rates[rates.len() - 1])
                    }
                })
                .collect(),
            chosen: SCREENS.iter().position(|size| *size == machine.screen).unwrap_or(0),
            can_edit: is_off(status),
        });
        area.rate = Some(macos_rate(machine, status));
    }
    area.viewer = Some(viewer(machine));
    area.gpu = gpu(machine, status, facts);
    area.graphics = Some(graphics(machine));
}

fn switch(key: DisplaySwitch, title: &str, subtitle: &str, info: &str, on: bool) -> DisplayRow {
    DisplayRow::Switch(SwitchVm {
        key,
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        info: info.to_owned(),
        on,
        can_edit: true,
    })
}

fn locked(row: DisplayRow, can_edit: bool) -> DisplayRow {
    match row {
        DisplayRow::Switch(vm) => DisplayRow::Switch(SwitchVm { can_edit, ..vm }),
        DisplayRow::Choice(vm) => DisplayRow::Choice(ChoiceVm { can_edit, ..vm }),
        other => other,
    }
}

fn note(id: &str, title: &str, subtitle: &str, info: &str) -> NoteVm<DisplayAction> {
    NoteVm {
        id: id.to_owned(),
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        info: info.to_owned(),
        block: None,
        buttons: Vec::new(),
    }
}

fn choice(
    key: DisplayChoice,
    title: &str,
    info: &str,
    choices: &[(String, String)],
    chosen: usize,
) -> DisplayRow {
    DisplayRow::Choice(ChoiceVm {
        key,
        title: title.to_owned(),
        subtitle: String::new(),
        info: info.to_owned(),
        labels: choices.iter().map(|(_, label)| label.clone()).collect(),
        chosen,
        can_edit: true,
    })
}

/// Whether the VM is off, with nothing going on.
fn is_off(status: &Status) -> bool {
    status.state == State::Off && !status.busy
}

fn macos_rate(machine: &Machine, status: &Status) -> RateVm {
    let rates = macos_rates(&machine.screen);
    let hz = machine.screen_refresh_hz();
    RateVm {
        chosen: rates.iter().position(|&rate| rate == hz).unwrap_or(0),
        labels: rates.iter().map(|rate| format!("{rate} Hz")).collect(),
        subtitle: if is_off(status) {
            "The virtual display changes at the next start.".to_owned()
        } else {
            VM_MUST_BE_OFF.to_owned()
        },
        info:
            "Changing the screen size can lower the refresh rate. The guest and viewer may draw fewer frames."
                .to_owned(),
        can_edit: is_off(status) && rates.len() > 1,
        note: None,
        note_is_error: false,
        custom: None,
    }
}

fn rate(machine: &Machine, status: &Status, custom: Option<String>, refused: Option<String>) -> RateVm {
    let mut labels: Vec<String> = REFRESH_RATES.iter().map(|hz| format!("{hz} Hz")).collect();
    labels.push("Custom".to_owned());
    let named = REFRESH_RATES.iter().position(|hz| *hz == machine.refresh_hz);
    let custom = match (custom, named) {
        (Some(typed), _) => Some(typed),
        (None, None) => Some(machine.refresh_hz.to_string()),
        (None, Some(_)) => None,
    };
    let subtitle = if status.busy {
        status.step.clone()
    } else if !status.screen.is_empty() {
        format!("Now {}.", status.screen)
    } else if status.state == State::Running {
        BASIC_NOTE.to_owned()
    } else {
        RATE_NOTE.to_owned()
    };
    RateVm {
        chosen: if custom.is_some() { REFRESH_RATES.len() } else { named.unwrap_or(REFRESH_RATES.len()) },
        labels,
        subtitle,
        info: RATE_INFO.to_owned(),
        can_edit: !status.busy,
        note: refused.clone().or_else(|| custom.is_some().then(custom_range)),
        note_is_error: refused.is_some(),
        custom,
    }
}

/// HDR, with the reason Windows stays in SDR on this desktop, and the display driver.
fn display_rows(machine: &Machine, status: &Status, facts: Option<&DisplayFacts>) -> Vec<DisplayRow> {
    let hdr_note = facts.and_then(|facts| facts.hdr.sdr_reason(machine.direct_frames())).unwrap_or(HDR_NOTE);
    let mut rows = vec![locked(switch(DisplaySwitch::Hdr, "HDR", hdr_note, "", machine.hdr), !status.busy)];
    if let Some(facts) = facts {
        let mut driver = note("display-driver", "Display Driver", &driver_note(facts), DRIVER_NOTE);
        let missing = facts.driver.driver != Driver::Installed && facts.package;
        // On a drive, nothing puts a driver in the PC's own Windows.
        if missing && !machine.starts_from_drive() && status.state == State::Running && !status.busy {
            driver.buttons.push(ButtonVm {
                label: "Install Driver".to_owned(),
                action: DisplayAction::InstallDriver,
                enabled: true,
                destructive: false,
            });
        }
        rows.push(DisplayRow::Note(driver));
    }
    rows
}

fn viewer(machine: &Machine) -> CardVm<DisplayRow> {
    let mut rows = vec![
        switch(
            DisplaySwitch::Overlay,
            "Performance Overlay",
            &format!("{OVERLAY_KEYS} turns it on and off"),
            OVERLAY_NOTE,
            machine.overlay,
        ),
        switch(
            DisplaySwitch::HideBar,
            "Hide the Bar",
            "It comes back at the window's top edge",
            BAR_NOTE,
            machine.bar_hides(),
        ),
        switch(
            DisplaySwitch::Fullscreen,
            "Open in Fullscreen",
            &format!("{FULLSCREEN_KEYS} leaves it"),
            "",
            machine.opens_fullscreen,
        ),
    ];
    if machine.has_gpu() {
        rows.push(switch(
            DisplaySwitch::MatchWindow,
            "Match the Window",
            "Windows' screen follows the window's size",
            MATCH_NOTE,
            machine.sizes_to_window(),
        ));
    }
    CardVm { title: "Viewer".to_owned(), note: String::new(), rows }
}

/// The Advanced tab's Graphics card.
fn graphics(machine: &Machine) -> CardVm<DisplayRow> {
    let mut rows = Vec::new();
    // On a drive, Windows' own settings are left as the PC has them.
    if machine.kind == Kind::Windows && !machine.starts_from_drive() {
        rows.push(switch(
            DisplaySwitch::WindowSpeed,
            "Faster Programs in a Window",
            "Off if a program's window flickers",
            WINDOW_SPEED_NOTE,
            machine.window_speed(),
        ));
    }
    rows.push(switch(
        DisplaySwitch::DirectFrames,
        "Direct Frames",
        "Off if the picture goes wrong",
        DIRECT_NOTE,
        machine.direct_frames(),
    ));
    if machine.windows_maker() == Some(GpuMaker::Nvidia) {
        if !machine.starts_from_drive() {
            rows.push(switch(
                DisplaySwitch::Dlss,
                "DLSS",
                "Off for games whose anti-cheat refuses it",
                DLSS_NOTE,
                machine.nvapi_wrapper(),
            ));
        }
        rows.push(switch(
            DisplaySwitch::StreamClocks,
            "Full Memory Clock While Viewed",
            "Faster pictures on other devices, at the card's idle power",
            CLOCKS_NOTE,
            machine.stream_clocks(),
        ));
    }
    CardVm { title: "Graphics".to_owned(), note: String::new(), rows }
}

/// The Overview's GPU card, by the kind of machine. Its card rows wait for the facts.
fn gpu(machine: &Machine, status: &Status, facts: Option<&DisplayFacts>) -> Option<CardVm<DisplayRow>> {
    let off = is_off(status);
    let mut rows = Vec::new();
    let mut gated = false;
    let amd = |nvidia: &str, info: &str| {
        let choices = facts.map(|facts| amd_choices(facts, &machine.amd_gpu, nvidia)).unwrap_or_default();
        let at = choices.iter().position(|(pci, _)| *pci == machine.amd_gpu).unwrap_or(0);
        (!choices.is_empty()).then(|| choice(DisplayChoice::AmdCard, "Card", info, &choices, at))
    };
    match machine.kind {
        Kind::Windows => rows.extend(facts.and_then(|facts| windows_card(machine, facts, off))),
        Kind::Linux => {
            rows.push(switch(
                DisplaySwitch::GpuPreview,
                "GPU",
                "A preview",
                PREVIEW_NOTE,
                machine.gpu_preview,
            ));
            rows.extend(amd(LINUX_NVIDIA, AMD_NOTE));
        }
        Kind::Plain if machine.macos() => {
            gated = true;
            let row = note("macos-gpu", "GPU Acceleration", "A preview, on this PC's GPU", MACOS_NOTE);
            rows.push(DisplayRow::Note(row));
            rows.extend(amd(MACOS_NVIDIA, MACOS_CARD_NOTE).map(|row| locked(row, off)));
        }
        Kind::Plain if machine.android() => {
            gated = true;
            let row = note("android-gpu", "GPU Acceleration", "A preview, on this PC's GPU", ANDROID_NOTE);
            rows.push(DisplayRow::Note(row));
            if let Some(facts) = facts {
                let choices = android_choices(facts, &machine.android_gpu);
                let at = choices.iter().position(|(pci, _)| *pci == machine.android_gpu).unwrap_or(0);
                rows.push(locked(
                    choice(DisplayChoice::AndroidCard, "Card", ANDROID_CARD_NOTE, &choices, at),
                    off,
                ));
            }
            let play = switch(
                DisplaySwitch::AndroidPlay,
                "Play Services",
                "Through microG, from the next start",
                PLAY_NOTE,
                machine.android_play,
            );
            rows.push(locked(play, off));
        }
        Kind::Plain => {
            gated = true;
            let gpu = switch(
                DisplaySwitch::LinuxGpu,
                "GPU",
                "A preview, for programs",
                LINUX_GPU_NOTE,
                machine.linux_gpu,
            );
            rows.push(locked(gpu, off));
            rows.extend(amd(LINUX_NVIDIA, AMD_NOTE).map(|row| locked(row, off)));
            let mut setup =
                note("linux-gpu-setup", "Set Up the Guest", "Once, as root in the guest", SETUP_BODY);
            setup.block = Some(SETUP.to_owned());
            setup.buttons.push(ButtonVm {
                label: "Show".to_owned(),
                action: DisplayAction::Explain(setup.id.clone()),
                enabled: true,
                destructive: false,
            });
            rows.push(DisplayRow::Note(setup));
        }
    }
    let note = if gated && !off { VM_MUST_BE_OFF.to_owned() } else { String::new() };
    (!rows.is_empty()).then(|| CardVm { title: "GPU".to_owned(), note, rows })
}

/// A Windows machine's card: a choice of its maker's cards while it's off, or just which card it is
/// on a PC with one card to run on.
fn windows_card(machine: &Machine, facts: &DisplayFacts, off: bool) -> Option<DisplayRow> {
    let cards = facts.windows.as_ref()?;
    let at = machines_choice(&cards.choices, machine);
    if cards.offered < 2 && cards.own_card_here {
        let label = cards.choices.get(at).map(|card| card.label.clone()).unwrap_or_default();
        return Some(DisplayRow::Note(note("windows-card", "Card", &label, CARD_NOTE)));
    }
    let choices: Vec<(String, String)> =
        cards.choices.iter().map(|card| (card.pci.clone(), card.label.clone())).collect();
    Some(locked(choice(DisplayChoice::WindowsCard, "Card", CARD_NOTE, &choices, at), off))
}
