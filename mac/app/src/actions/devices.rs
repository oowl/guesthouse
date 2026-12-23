// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Hardware & Advanced actions: CPU/RAM, Sound, USB, vTPM/Secure Boot, Guest Tools, Startup, Delete.

use std::thread;

use guesthouse_core::protocol::Op;
use guesthouse_core::usb::UsbDevice;
use guesthouse_core::{create, lean, scan_exclusions, security, sound, startup, store, usb};
use guesthouse_ui::areas::devices::{
    DevicesAction, DevicesChoice, DevicesField, DevicesStepper, DevicesSwitch,
};

use super::work::{self, Key, Kind};
use crate::app::message::AppMsg;
use crate::app::{App, MachineEntry};
use crate::view_model::devices::{host_limits, remove_dialog};
use crate::view_model::library::shows_install_page;

#[derive(Default)]
pub struct DevicesState {
    pub explained: Option<String>,
    pub usb_devices: Vec<UsbDevice>,
    pub confirm_remove: Option<String>,
    /// The name typed on the Machine card, by the machine it is for, until it is taken.
    pub rename: Option<(String, String)>,
    /// Why the name typed for a machine was not taken, by that machine.
    pub rename_error: Option<(String, String)>,
}

/// Keeps what is typed in a field of the area's cards.
pub fn set_field(app: &mut App, field: DevicesField, value: String) {
    let Some(id) = app.current_id() else {
        return;
    };
    match field {
        DevicesField::Name => {
            app.areas.devices.rename_error = None;
            app.areas.devices.rename = Some((id, value));
        }
        // The Linux app's plugin settings; this app shows no Plugins card.
        DevicesField::PluginSetting(_) => {}
    }
}

/// Gives the current machine the name typed for it, with the core's rules (not empty, at most 60
/// characters, no other machine's). Only `name` in its `machine.json` changes: its id, folder,
/// run folder, snapshots and the app's settings for it are by id and stay. A running machine can
/// be renamed; while the agent installs it, its steps write the same file, so not then.
fn rename(app: &mut App, entry: &MachineEntry) {
    let id = entry.machine.id.clone();
    let Some(typed) = app.areas.devices.rename.as_ref().filter(|(of, _)| *of == id).map(|(_, t)| t.clone())
    else {
        return;
    };
    if typed.trim() == entry.machine.name {
        app.areas.devices.rename = None;
        return;
    }
    if entry.is_installing() {
        app.areas.devices.rename_error = Some((id, "Wait until the install has finished.".into()));
        return;
    }
    match create::rename(&app.machines_dir(), &id, &typed) {
        Ok(()) => {
            app.areas.devices.rename = None;
            app.areas.devices.rename_error = None;
            app.set_toast(format!("Renamed to {}", typed.trim()), false);
            app.reload_machines();
        }
        Err(problem) => app.areas.devices.rename_error = Some((id, problem)),
    }
}

/// Shows the USB list asked for machine `id`, unless another machine is shown by now: the list
/// marks what is attached to the machine it was asked for.
fn show_usb(app: &mut App, id: &str, list: Vec<UsbDevice>) {
    if app.current_id().as_deref() == Some(id) {
        app.areas.devices.usb_devices = list;
    }
}

pub fn act(app: &mut App, action: DevicesAction) {
    let Some(entry) = app.current().cloned() else {
        return;
    };
    let id = entry.machine.id.clone();
    let dir = app.machines_dir();
    let off = !entry.is_busy();
    let running = entry.is_running();

    match action {
        DevicesAction::Toggle(DevicesSwitch::AppWindows) => super::apps::toggle(app, &entry),
        DevicesAction::OpenApp(key) => super::apps::open(app, &entry, key),
        DevicesAction::MacShortcut(machine, key, add) => {
            super::apps::shortcuts::change(app, &entry, machine, key, add)
        }
        DevicesAction::LookAtApps => super::apps::look(app),
        DevicesAction::Launcher(key, on) => super::apps::pin(app, &entry, key, on),
        DevicesAction::ShowAllApps => super::apps::show_all(app, id),
        DevicesAction::Explain(row) => {
            app.areas.devices.explained =
                if app.areas.devices.explained.as_deref() == Some(&row) { None } else { Some(row) };
        }
        DevicesAction::Step(stepper, by) if off => {
            let (host_cores, host_mem_mb) = host_limits(app);
            let (mut cores, mut mem_mb) = (entry.machine.cores, entry.machine.memory_mb);
            match stepper {
                DevicesStepper::Cores => {
                    cores = cores.saturating_add_signed(by).clamp(1, host_cores.max(2));
                }
                DevicesStepper::Ram => {
                    let gb = ((mem_mb / 1024) as i64 + i64::from(by))
                        .clamp(1, (host_mem_mb / 1024).saturating_sub(2).max(2) as i64)
                        as u64;
                    mem_mb = gb * 1024;
                }
                DevicesStepper::Vram => return,
            }
            match create::set_hardware(&dir, &id, cores, mem_mb, host_cores, host_mem_mb) {
                Ok(()) => app.reload_machines(),
                Err(errs) => app.set_toast(errs.join("; "), true),
            }
        }
        DevicesAction::Choose(DevicesChoice::OnClose, index)
            if !entry.is_installing() && work::of(app, &id).is_none() =>
        {
            let Some(&action) = store::OnClose::ALL.get(index) else { return };
            work::run(
                app,
                Key::Machine(id.clone()),
                Kind::OnClose,
                move || store::set_on_close(&dir, &id, action),
                |app, result| match result {
                    Ok(()) => app.reload_machines(),
                    Err(error) => app.set_toast(error, true),
                },
            );
        }
        DevicesAction::Toggle(sw) => match sw {
            DevicesSwitch::Sound if off => match sound::set_enabled(&dir, &id, !entry.machine.sound) {
                Ok(()) => app.reload_machines(),
                Err(e) => app.set_toast(e, true),
            },
            DevicesSwitch::PauseOnSleep if !entry.is_installing() && work::of(app, &id).is_none() => {
                let on = !entry.machine.pause_on_sleep;
                work::run(
                    app,
                    Key::Machine(id.clone()),
                    Kind::PauseOnSleep,
                    move || store::set_pause_on_sleep(&dir, &id, on),
                    |app, result| match result {
                        Ok(()) => app.reload_machines(),
                        Err(error) => app.set_toast(error, true),
                    },
                );
            }
            DevicesSwitch::StartWithPc
                if !matches!(work::of(app, &id), Some(Kind::PauseOnSleep | Kind::OnClose)) =>
            {
                match startup::set_start_with_pc(&dir, &id, !entry.machine.start_with_pc) {
                    Ok(()) => app.reload_machines(),
                    Err(e) => app.set_toast(e, true),
                }
            }
            DevicesSwitch::Tso | DevicesSwitch::MemoryGiveBack if !entry.is_installing() => {
                let set = if sw == DevicesSwitch::Tso {
                    store::set_tso(&dir, &id, Some(!entry.machine.tso))
                } else {
                    store::set_memory_give_back(&dir, &id, !entry.machine.memory_give_back)
                };
                match set {
                    Ok(()) => app.reload_machines(),
                    Err(e) => app.set_toast(e, true),
                }
            }
            DevicesSwitch::Tpm if off => {
                match security::set_security(&dir, &id, !entry.machine.tpm, entry.machine.secure_boot) {
                    Ok(()) => app.reload_machines(),
                    Err(e) => app.set_toast(e, true),
                }
            }
            DevicesSwitch::SecureBoot if off => {
                match security::set_security(&dir, &id, entry.machine.tpm, !entry.machine.secure_boot) {
                    Ok(()) => app.reload_machines(),
                    Err(e) => app.set_toast(e, true),
                }
            }
            _ => {}
        },
        // `system_profiler` takes 0.1 to 0.3 s, and QMP waits up to 2 s a line for a busy QEMU.
        DevicesAction::LookAtUsb => {
            work::run(
                app,
                Key::Machine(id.clone()),
                Kind::LookAtUsb,
                move || usb::list_for_machine(&dir, &id),
                move |app, res| match res {
                    Ok(list) => show_usb(app, &entry.machine.id, list),
                    Err(e) => app.set_toast(e, true),
                },
            );
        }
        DevicesAction::AttachUsb(dev_id) if running => {
            if let Some(dev) = app.areas.devices.usb_devices.iter().find(|d| d.id == dev_id).cloned() {
                work::run(
                    app,
                    Key::Machine(id.clone()),
                    Kind::AttachUsb,
                    move || {
                        usb::attach(&dir, &id, dev.vendor_id, dev.product_id, &dev.id)
                            .map(|()| (dev.name, usb::list_for_machine(&dir, &id).ok()))
                    },
                    move |app, res| match res {
                        Ok((name, list)) => {
                            app.set_toast(format!("Attached {name}"), false);
                            list.into_iter().for_each(|list| show_usb(app, &entry.machine.id, list));
                        }
                        Err(e) => app.set_toast(e, true),
                    },
                );
            }
        }
        DevicesAction::DetachUsb(dev_id) if running => {
            work::run(
                app,
                Key::Machine(id.clone()),
                Kind::DetachUsb,
                move || usb::detach(&dir, &id, &dev_id).map(|()| usb::list_for_machine(&dir, &id).ok()),
                move |app, res| match res {
                    Ok(list) => {
                        app.set_toast("Detached USB device", false);
                        list.into_iter().for_each(|list| show_usb(app, &entry.machine.id, list));
                    }
                    Err(e) => app.set_toast(e, true),
                },
            );
        }
        DevicesAction::RunLeanAgain if running => {
            let tx = app.tx.clone();
            thread::Builder::new()
                .name("lean-apply".into())
                .spawn(move || {
                    let res = lean::apply_now(&dir, &id).map(|s| s.outcome_text);
                    let _ = tx.send(AppMsg::JobFinished {
                        label: "Lean Windows".into(),
                        machine: None,
                        install_info: None,
                        result: res,
                    });
                })
                .ok();
        }
        DevicesAction::ScanAgain if running => {
            let tx = app.tx.clone();
            thread::Builder::new()
                .name("defender-excl".into())
                .spawn(move || {
                    let res = scan_exclusions::read(&dir, &id)
                        .and_then(|s| scan_exclusions::set(&dir, &id, s.folders))
                        .map(Some);
                    let _ = tx.send(AppMsg::JobFinished {
                        label: "Defender Exclusions".into(),
                        machine: None,
                        install_info: None,
                        result: res,
                    });
                })
                .ok();
        }
        DevicesAction::Rename => rename(app, &entry),
        DevicesAction::ShowInFinder => {
            app.shell.show_in_finder(&entry.machine.folder);
        }
        DevicesAction::StartOver if off && !work::refuse(app, &id) => {
            let pvg_host = app.resolved_tool(guesthouse_core::tools::Tool::PvgHost);
            app.agent.send(Op::StartOver {
                keep_windows_auto_logon: false,
                machine: id,
                guest: Some(entry.machine.kind.clone()),
                file: None,
                qemu: None,
                pvg_host,
                driver_dir: None,
                cores: Some(entry.machine.cores),
                memory_mb: Some(entry.machine.memory_mb),
                disk_gb: None,
                desktop: None,
                account: None,
                password: None,
                remote_desktop: entry.machine.remote_desktop,
                ssh: entry.machine.ssh,
                lean: None,
            });
        }
        DevicesAction::Remove if entry.is_off() && !work::refuse(app, &id) => {
            if shows_install_page(app, &entry) {
                app.dialog = Some(remove_dialog(&entry.machine));
            } else {
                app.page_to_end += 1;
            }
            app.areas.devices.confirm_remove = Some(id);
        }
        DevicesAction::Answer(yes) => {
            let target = app.areas.devices.confirm_remove.take();
            if yes
                && let Some(mid) = target
                && let Some(e) = app.entry(&mid).cloned()
                && !work::refuse(app, &mid)
            {
                // It can have started since it was asked, and a disk in use never goes to the Trash.
                if !app.is_off(&mid) {
                    app.set_toast("Shut down the machine before moving it to the Trash.", true);
                    return;
                }
                let cleanup = super::apps::shortcuts::cleanup(app, &mid);
                if app.shell.move_to_trash(&e.machine.folder) {
                    app.set_toast(format!("Moved '{}' to Trash", e.machine.name), false);
                    cleanup(app);
                    super::apps::cancel(app, &mid);
                    app.selected = None;
                    app.reload_machines();
                } else {
                    app.set_toast("Failed to move machine to Trash", true);
                }
            }
        }
        _ => {}
    }
}
