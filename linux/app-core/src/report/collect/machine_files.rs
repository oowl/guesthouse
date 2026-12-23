//! The machine a report is about: which one that is, and the files the app keeps in its folder.
//!
//! Only the files the app writes there go in, never the disk, its thumbnail, the agent's token or
//! the guest's password. `machine.json` loses the fields that are the user's own before it goes.

use super::Collection;
use crate::context::Context;
use crate::machine::{Machine, load_all};
use crate::slots;
use crate::tasks::read_task;
use crate::vm_host::MACHINE_NOTE;
use crate::{display, gpu_identity, intel_desktop, linux};
use guesthouse_daemon::slot::Slot;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

const MACHINE_FILE: &str = "machine.json";
/// Fields that are the user's own and say nothing about a bug: names they chose, the guest account,
/// the network card's address, the host's drives by serial number, folders and files of theirs, and
/// the network they put the machine on.
const PRIVATE_FIELDS: [&str; 15] = [
    "name",
    "user",
    "mac",
    "drives",
    "system_drive",
    "share",
    "disk",
    "disk_folder",
    "iso",
    "opencore",
    "android_data",
    "forwards",
    "bridge",
    "only_through",
    "dns",
];
const LEFT_OUT: &str = "(left out)";

/// The machine with this name or id.
pub fn chosen_machine(context: &Context, wanted: &str) -> Option<Machine> {
    let (machines, _) = load_all(context);
    machines.into_iter().find(|machine| machine.id == wanted || machine.name == wanted)
}

/// The machine that ran last, going by the newest run folder that names one.
pub fn latest_machine(context: &Context) -> Option<Machine> {
    let (machines, _) = load_all(context);
    let newest = slots::all()
        .filter_map(|slot| {
            let folder = context.run_folder(Some(slot));
            let id = machine_of_folder(context, &folder, slot)?;
            Some((last_change(&folder)?, id))
        })
        .max()
        .map(|(_, id)| id)?;
    machines.into_iter().find(|machine| machine.id == newest)
}

/// Which machine a run folder's logs are from: its note, or else, for a folder from before there
/// was a note, the machine its last task was for.
pub fn machine_of_folder(context: &Context, folder: &Path, slot: Slot) -> Option<String> {
    let noted = fs::read_to_string(crate::paths::notes_beside(folder).join(MACHINE_NOTE))
        .ok()
        .map(|text| text.trim().to_owned());
    noted.filter(|id| !id.is_empty()).or_else(|| {
        let task = read_task(context, Some(slot));
        (!task.machine.is_empty()).then_some(task.machine)
    })
}

/// When anything in a folder last changed.
fn last_change(folder: &Path) -> Option<SystemTime> {
    let entries = fs::read_dir(folder).ok()?;
    entries.flatten().filter_map(|entry| entry.metadata().ok()?.modified().ok()).max()
}

pub fn collect(context: &Context, machine: &Machine, found: &mut Collection) {
    let folder = machine.folder(context);
    collect_plugins(&folder, found);
    match fs::read_to_string(folder.join(MACHINE_FILE)) {
        Ok(text) => found.add("machine/machine.json", without_private_fields(&text)),
        Err(error) => found.miss("machine/machine.json", &format!("it could not be read: {error}"), None),
    }
    found.add_file_if_there("machine/display.json", &display::state_file(context, machine));
    found.add_file_if_there("machine/app-windows.json", &folder.join(crate::app_windows::SWITCH_FILE));
    found.add_file_if_there("machine/gpu-identity.json", &gpu_identity::state_file(context, machine));
    found.add_file_if_there("machine/amd-fallback", &linux::amd::fallback_file(context, machine));
    found
        .add_file_if_there("machine/intel-software-desktop", &intel_desktop::fallback_file(context, machine));
    found.add_file_if_there("machine/intel-device-off", &intel_desktop::device_off_file(context, machine));
    found.add_file_if_there(
        "machine/intel-hardware-desktop-daemon.out",
        &intel_desktop::hardware_log_file(context, machine),
    );
}

/// Report enabled configuration even if the VM is off or a plugin is waiting for consent again.
fn collect_plugins(folder: &Path, found: &mut Collection) {
    use guesthouse_plugins_core::{MACHINE_FILE, MachinePlugins};
    use guesthouse_report_core::summary::ENABLED_PLUGINS;
    const ITEM: &str = "machine/enabled-plugins.txt";
    let records = match super::read_bounded(&folder.join(MACHINE_FILE)) {
        Ok(text) => serde_json::from_str::<MachinePlugins>(&text).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(MachinePlugins::default()),
        Err(_) => None,
    };
    let Some(records) = records else {
        found.miss(ITEM, "The machine's enabled plugins could not be read.", None);
        return;
    };
    let enabled: Vec<_> = records.enabled_versions().map(|(id, version)| format!("{id} {version}")).collect();
    found.summary.set(ENABLED_PLUGINS, &enabled.len().to_string());
    if !enabled.is_empty() {
        found.add(ITEM, enabled.join("\n") + "\n");
    }
}

/// The settings with each private field marked as left out, so it's still clear whether it was set.
fn without_private_fields(text: &str) -> String {
    let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(text) else {
        return "(machine.json could not be read as JSON, so it was left out)\n".to_owned();
    };
    for name in PRIVATE_FIELDS {
        if let Some(value) = fields.get_mut(name) {
            *value = match value {
                Value::Array(list) => Value::String(format!("{LEFT_OUT}: {} of them", list.len())),
                Value::String(text) if text.is_empty() => continue,
                _ => Value::String(LEFT_OUT.to_owned()),
            };
        }
    }
    guesthouse_basics::json_text::pretty(&Value::Object(fields)) + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_plugins_are_reported_without_private_settings() {
        use guesthouse_plugins_core::{Agreed, MACHINE_FILE, MachinePlugins};
        use guesthouse_report_core::summary::ENABLED_PLUGINS;

        let scratch = crate::testing::Scratch::new();
        let context = crate::testing::scratch_context(&scratch);
        let machine = Machine::new("test", "Test", "/m/disk.qcow2", "");
        let folder = machine.folder(&context);
        fs::create_dir_all(&folder).unwrap();
        let mut before = Collection::default();
        collect_plugins(&folder, &mut before);
        assert_eq!(before.summary.get(ENABLED_PLUGINS), Some("0"));

        let on = Agreed {
            enabled: true,
            version: "1.2.3".into(),
            folder_sha256: "private digest".into(),
            granted: vec!["events".into()],
            settings: [("path".into(), guesthouse_plugins_core::SettingValue::Text("private path".into()))]
                .into(),
        };
        let mut records = MachinePlugins::default();
        records.plugins.insert("on-plugin".into(), on.clone());
        records.plugins.insert("off-plugin".into(), Agreed { enabled: false, ..on });
        records.write(&folder).unwrap();
        let mut found = Collection::default();
        collect(&context, &machine, &mut found);
        assert_eq!(found.summary.get(ENABLED_PLUGINS), Some("1"));
        let item = found.items.iter().find(|item| item.name == "machine/enabled-plugins.txt").unwrap();
        assert_eq!(item.text, "on-plugin 1.2.3\n");
        let issue = crate::report::issue_link::issue_link("0123456789", &found.summary, "", &[]);
        assert!(issue.contains("enabled_plugins%3A%201"));

        fs::write(folder.join(MACHINE_FILE), "{").unwrap();
        let mut broken = Collection::default();
        collect_plugins(&folder, &mut broken);
        assert_eq!(broken.summary.get(ENABLED_PLUGINS), None);
        assert_eq!(broken.missing.len(), 1);
    }

    #[test]
    fn an_intel_machines_fallback_and_its_failed_hardware_desktops_log_go_in() {
        let scratch = crate::testing::Scratch::new();
        let context = crate::testing::scratch_context(&scratch);
        let machine = Machine::new("arc", "Arc", "/m/disk.qcow2", "");
        fs::create_dir_all(machine.folder(&context)).unwrap();
        intel_desktop::fall_back(&context, &machine, "no ring for the display driver").unwrap();
        fs::write(intel_desktop::hardware_log_file(&context, &machine), "WARN  [    7.814] intel work\n")
            .unwrap();
        let mut found = Collection::default();
        collect(&context, &machine, &mut found);
        let names: Vec<&str> = found.names().collect();
        assert!(names.contains(&"machine/intel-software-desktop"), "{names:?}");
        assert!(names.contains(&"machine/intel-hardware-desktop-daemon.out"), "{names:?}");
    }

    #[test]
    fn the_users_own_fields_are_left_out() {
        let text = r#"{"name": "Quillon's Games", "disk": "/d", "user": "quill", "mac": "52:54:00:aa:bb:cc",
                       "drives": [{"id": "ata-DISK_SERIAL1"}, {"id": "ata-DISK_SERIAL2"}], "share": "",
                       "system_drive": {"id": "nvme-DISK_SERIAL3", "table": "11"},
                       "cores": 8}"#;
        let cleaned: Value = serde_json::from_str(&without_private_fields(text)).unwrap();
        assert_eq!(cleaned["name"], LEFT_OUT);
        assert_eq!(cleaned["user"], LEFT_OUT);
        assert_eq!(cleaned["mac"], LEFT_OUT);
        assert_eq!(cleaned["drives"], "(left out): 2 of them");
        assert!(!cleaned["system_drive"].to_string().contains("DISK_SERIAL3"), "{cleaned}");
        assert_eq!(cleaned["share"], "", "an empty field still says it isn't set");
        assert_eq!(cleaned["cores"], 8);
        assert_eq!(cleaned["disk"], LEFT_OUT);
    }

    #[test]
    fn the_places_and_the_network_the_user_chose_are_left_out() {
        let text = r#"{"disk": "/mnt/Work Drive/vm.qcow2", "disk_folder": "/mnt/Work Drive", "iso": "/home/a/win.iso",
                       "bridge": "br0", "only_through": "wg-home", "dns": ["192.168.1.53"], "forwards": [],
                       "opencore": "", "cores": 4}"#;
        let cleaned: Value = serde_json::from_str(&without_private_fields(text)).unwrap();
        for field in ["disk", "disk_folder", "iso", "bridge", "only_through"] {
            assert_eq!(cleaned[field], LEFT_OUT, "{field}");
        }
        assert_eq!(cleaned["dns"], "(left out): 1 of them");
        assert_eq!(cleaned["opencore"], "", "an empty field still says it isn't set");
        assert_eq!(cleaned["cores"], 4);
    }

    #[test]
    fn app_windows_switch_file_is_included_only_when_present() {
        let scratch = crate::testing::Scratch::new();
        let context = crate::testing::scratch_context(&scratch);
        let machine = Machine::new("win", "Win", "/m/disk.qcow2", "");
        fs::create_dir_all(machine.folder(&context)).unwrap();

        let mut without = Collection::default();
        collect(&context, &machine, &mut without);
        assert!(!without.names().any(|name| name == "machine/app-windows.json"));

        crate::app_windows::set_on(&context, &machine, true).unwrap();
        let mut with_file = Collection::default();
        collect(&context, &machine, &mut with_file);
        assert!(with_file.names().any(|name| name == "machine/app-windows.json"));
    }
}
