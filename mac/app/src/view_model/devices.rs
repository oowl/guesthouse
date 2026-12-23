// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Hardware (CPU/RAM/Sound/USB) & Advanced (Guest Tools/Security/Startup/Machine) view models.

use guesthouse_core::store::Machine;
use guesthouse_ui::areas::devices::{
    ButtonVm, CardVm, ChoiceVm, DevicesAction, DevicesArea, DevicesChoice, DevicesField, DevicesRow,
    DevicesStepper, DevicesSwitch, FieldVm, NoteVm, QuestionVm, StepperVm, SwitchVm,
};
use guesthouse_ui::{DialogKind, DialogVm};

use crate::actions::work;
use crate::app::{App, MachineEntry};

pub fn fill(app: &App, entry: &MachineEntry, area: &mut DevicesArea) {
    let m = &entry.machine;
    let off = !entry.is_busy();
    let running = entry.is_running();
    let st = &app.areas.devices;
    let working = work::of(app, &m.id);
    if app.tab == guesthouse_ui::TabId::Apps {
        area.apps = crate::actions::apps::page(app, entry);
    }
    area.explained = st.explained.clone();

    let (host_cores, host_mem_mb) = host_limits(app);
    let ram_gb = (m.memory_mb / 1024).max(1);
    let max_ram_gb = (host_mem_mb / 1024).saturating_sub(2).max(2);

    let mut processor = CardVm {
        title: "Processor & Memory".into(),
        note: if off { String::new() } else { "Shut the VM down to change cores or memory.".into() },
        rows: vec![
            DevicesRow::Stepper(StepperVm {
                key: DevicesStepper::Cores,
                title: "CPU Cores".into(),
                subtitle: format!("Host has {host_cores} cores"),
                info: "Virtual CPUs assigned to this machine.".into(),
                value: format!("{} cores", m.cores),
                can_less: off && m.cores > 1,
                can_more: off && m.cores < host_cores.max(2),
            }),
            DevicesRow::Stepper(StepperVm {
                key: DevicesStepper::Ram,
                title: "Memory".into(),
                subtitle: format!("Host limit ~{max_ram_gb} GB"),
                info: "Memory allocated to this VM while running.".into(),
                value: format!("{ram_gb} GB"),
                can_less: off && ram_gb > 1,
                can_more: off && ram_gb < max_ram_gb,
            }),
        ],
    };
    if m.kind == guesthouse_core::launch::LINUX {
        processor.rows.extend(linux_start_switches(entry));
    }
    area.processor = Some(processor);

    area.sound = Some(CardVm {
        title: "Sound".into(),
        note: String::new(),
        rows: vec![switch_row(
            DevicesSwitch::Sound,
            "Audio Output (CoreAudio)",
            "Play guest sound through this Mac's speakers/headphones",
            "",
            m.sound,
            off,
        )],
    });

    let mut usb_rows = Vec::new();
    if st.usb_devices.is_empty() {
        usb_rows.push(DevicesRow::Note(NoteVm {
            id: "usb-empty".into(),
            title: "No USB Devices Shown".into(),
            subtitle: "Click Look Again above to scan connected USB devices.".into(),
            info: String::new(),
            block: None,
            buttons: Vec::new(),
        }));
    }
    for dev in &st.usb_devices {
        let attached = dev.attached;
        usb_rows.push(DevicesRow::Note(NoteVm {
            id: format!("usb-{}", dev.id),
            title: dev.name.clone(),
            subtitle: format!("{}:{}", dev.vendor_hex, dev.product_hex),
            info: String::new(),
            block: None,
            buttons: vec![ButtonVm {
                label: if attached { "Detach".into() } else { "Attach".into() },
                action: if attached {
                    DevicesAction::DetachUsb(dev.id.clone())
                } else {
                    DevicesAction::AttachUsb(dev.id.clone())
                },
                enabled: running && working.is_none(),
                destructive: false,
            }],
        }));
    }
    area.usb = Some(CardVm {
        title: "USB Devices".into(),
        note: if let Some(kind) = working
            .filter(|k| matches!(k, work::Kind::LookAtUsb | work::Kind::AttachUsb | work::Kind::DetachUsb))
        {
            kind.doing().into()
        } else if running {
            "Attach or detach USB devices live.".into()
        } else {
            "Start the machine to hot-plug USB devices.".into()
        },
        rows: usb_rows,
    });

    let sec = app.security_cache.get(&m.id);
    area.security = Some(CardVm {
        title: "Security".into(),
        note: if off { String::new() } else { "Shut down the machine to change vTPM or Secure Boot.".into() },
        rows: vec![
            switch_row(
                DevicesSwitch::Tpm,
                "Virtual TPM 2.0",
                &sec.as_ref()
                    .and_then(|s| s.swtpm_path.clone())
                    .unwrap_or_else(|| "Requires bundled or Homebrew swtpm".into()),
                "Required by Windows 11 BitLocker / security checks.",
                m.tpm,
                off && sec.as_ref().is_none_or(|s| s.swtpm_available || m.tpm),
            ),
            switch_row(
                DevicesSwitch::SecureBoot,
                "Secure Boot",
                "UEFI Secure Boot firmware",
                &sec.as_ref().and_then(|s| s.windows_testsigning_warning.clone()).unwrap_or_default(),
                m.secure_boot,
                off,
            ),
        ],
    });

    area.startup = Some(CardVm {
        title: "Startup & Sleep".into(),
        note: working
            .filter(|k| matches!(k, work::Kind::PauseOnSleep | work::Kind::OnClose))
            .map(|k| k.doing().into())
            .unwrap_or_default(),
        rows: vec![
            switch_row(
                DevicesSwitch::StartWithPc,
                "Start With This Mac",
                "Automatically boot this machine when Guesthouse starts at login",
                "",
                m.start_with_pc,
                !matches!(working, Some(work::Kind::PauseOnSleep | work::Kind::OnClose)),
            ),
            switch_row(
                DevicesSwitch::PauseOnSleep,
                "Pause When This Mac Sleeps",
                "Resume automatically when the Mac wakes",
                "Applies the next time this Mac sleeps. The machine stays in memory. \
                 If you paused it yourself, it stays paused. Installations keep their current state.",
                m.pause_on_sleep,
                !entry.is_installing() && working.is_none(),
            ),
            DevicesRow::Choice(ChoiceVm {
                key: DevicesChoice::OnClose,
                title: "When Closing the Screen or Quitting".into(),
                subtitle: "Pause keeps memory in use. Choose Continue to resume.".into(),
                info: "Default keeps the machine running when its screen closes and uses the app setting on quit. Shut Down asks the guest to turn off. Installations and paused machines stay as they are.".into(),
                labels: ["Default", "Keep Running", "Pause", "Shut Down"].map(String::from).to_vec(),
                chosen: guesthouse_core::store::OnClose::ALL.iter().position(|a| *a == m.on_close).unwrap_or_default(),
                can_edit: !entry.is_installing() && working.is_none(),
            }),
        ],
    });

    if m.kind == "windows" {
        area.guest = Some(CardVm {
            title: "Guest Tools".into(),
            note: if running {
                String::new()
            } else {
                "The machine must be running for in-guest maintenance actions.".into()
            },
            rows: vec![
                DevicesRow::Note(NoteVm {
                    id: "lean-win".into(),
                    title: "Lean Windows".into(),
                    subtitle: "Remove bundled bloatware apps from guest accounts".into(),
                    info: String::new(),
                    block: None,
                    buttons: vec![ButtonVm {
                        label: "Run Lean Again".into(),
                        action: DevicesAction::RunLeanAgain,
                        enabled: running,
                        destructive: false,
                    }],
                }),
                DevicesRow::Note(NoteVm {
                    id: "defender-excl".into(),
                    title: "Defender Scan Exclusions".into(),
                    subtitle: "Skip heavy antivirus scanning on shared folders".into(),
                    info: String::new(),
                    block: None,
                    buttons: vec![ButtonVm {
                        label: "Apply Exclusions".into(),
                        action: DevicesAction::ScanAgain,
                        enabled: running,
                        destructive: false,
                    }],
                }),
            ],
        });
    }

    let mut machine_rows = vec![
        name_row(st, entry),
        DevicesRow::Note(NoteVm {
            id: "tech-details".into(),
            title: "Machine Folder".into(),
            subtitle: format!("{} (ID: {})", m.folder, m.id),
            info: String::new(),
            block: None,
            buttons: vec![ButtonVm {
                label: "Show in Finder".into(),
                action: DevicesAction::ShowInFinder,
                enabled: true,
                destructive: false,
            }],
        }),
        DevicesRow::Note(NoteVm {
            id: "start-over-row".into(),
            title: "Start Over".into(),
            subtitle: "Reinstall the guest OS from scratch, replacing this disk".into(),
            info: String::new(),
            block: None,
            buttons: vec![ButtonVm {
                label: "Start Over…".into(),
                action: DevicesAction::StartOver,
                enabled: off && working.is_none() && entry.install.is_some(),
                destructive: true,
            }],
        }),
        DevicesRow::Note(NoteVm {
            id: "remove-row".into(),
            title: "Delete Machine".into(),
            subtitle: "Move this machine folder and disk image to the Mac Trash".into(),
            info: String::new(),
            block: None,
            buttons: vec![ButtonVm {
                label: "Delete to Trash…".into(),
                action: DevicesAction::Remove,
                enabled: entry.is_off() && working.is_none(),
                destructive: true,
            }],
        }),
    ];
    if st.confirm_remove.as_deref() == Some(&m.id) {
        let DialogVm { title, body, confirm_label, destructive, .. } = remove_dialog(m);
        machine_rows.push(DevicesRow::Question(QuestionVm {
            id: "confirm-trash".into(),
            title,
            body,
            block: None,
            confirm: Some((confirm_label, destructive)),
        }));
    }
    area.machine = Some(CardVm { title: "Machine".into(), note: String::new(), rows: machine_rows });
}

/// What is asked before machine `m` goes to the Trash: on Advanced, or over an install's page.
pub fn remove_dialog(m: &Machine) -> DialogVm {
    DialogVm {
        title: format!("Move \"{}\" to the Trash?", m.name),
        body: "Its folder, virtual disk, and snapshots will be moved to Trash.".into(),
        confirm_label: "Move to Trash".into(),
        cancel_label: "Cancel".into(),
        destructive: true,
        confirm_enabled: true,
        kind: DialogKind::DeleteMachine(m.id.clone()),
    }
}

/// A Linux machine's two switches that its VMM is started with (`machine.json`'s `tso` and
/// `memory_give_back`). The file can be written while the machine runs, as the agent reads it only
/// when it starts one, so the rows say the change waits for the next start; not while the agent
/// installs, as its steps write the same file.
fn linux_start_switches(entry: &MachineEntry) -> [DevicesRow; 2] {
    let m = &entry.machine;
    let can_edit = !entry.is_installing();
    let when = |text: &str| {
        if entry.is_busy() { format!("{text}. Takes effect at the next start.") } else { text.to_string() }
    };
    [
        switch_row(
            DevicesSwitch::Tso,
            "x86 Memory Ordering (TSO)",
            &when("x86 programs under FEX run faster"),
            "The Mac runs this machine's processors in x86's order of memory accesses (total store \
             order) and tells the guest so when it starts. Guesthouse's Linux driver package then turns \
             off the ordering FEX adds to every x86 program, which costs it time. Arm programs run as \
             before. On a Mac that refuses the mode, the machine doesn't start until this is off again.",
            m.tso,
            can_edit,
        ),
        switch_row(
            DevicesSwitch::MemoryGiveBack,
            "Give Free Memory Back",
            &when("Memory the guest does not use goes back to the Mac"),
            "The machine gets a memory balloon with free page reporting: Linux reports the memory it \
             has free and the Mac takes it back, so the machine holds less of the Mac's memory than its \
             size. When the guest needs memory again it takes it back first, up to its size.",
            m.memory_give_back,
            can_edit,
        ),
    ]
}

/// The Name row: the name typed for this machine, else its own, and Rename while they differ.
fn name_row(st: &crate::actions::devices::DevicesState, entry: &MachineEntry) -> DevicesRow {
    let m = &entry.machine;
    let typed = st.rename.as_ref().filter(|(of, _)| *of == m.id).map(|(_, typed)| typed.clone());
    let changed = typed.as_ref().is_some_and(|typed| typed.trim() != m.name);
    DevicesRow::Field(FieldVm {
        field: DevicesField::Name,
        title: "Name".into(),
        subtitle: "As the library, the menu bar and the screen's window show it".into(),
        info: "Only the name changes. The machine keeps its folder and its ID, so its disk, snapshots \
               and settings stay as they are. A window already open shows the new name when it opens \
               again."
            .into(),
        value: typed.unwrap_or_else(|| m.name.clone()),
        placeholder: m.name.clone(),
        button: ButtonVm {
            label: "Rename".into(),
            action: DevicesAction::Rename,
            enabled: changed && !entry.is_installing(),
            destructive: false,
        },
        error: st.rename_error.as_ref().filter(|(of, _)| *of == m.id).map(|(_, error)| error.clone()),
    })
}

fn switch_row(
    key: DevicesSwitch,
    title: &str,
    subtitle: &str,
    info: &str,
    on: bool,
    can_edit: bool,
) -> DevicesRow {
    DevicesRow::Switch(SwitchVm {
        key,
        title: title.into(),
        subtitle: subtitle.into(),
        info: info.into(),
        on,
        can_edit,
    })
}

pub fn host_limits(app: &App) -> (u32, u64) {
    if let Some(t) = &app.telemetry {
        (t.host_cpu_count.max(2), (t.host_total_memory_bytes / (1024 * 1024)).max(4096))
    } else {
        (8, 16384)
    }
}
