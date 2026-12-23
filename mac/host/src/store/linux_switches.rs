// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux processor and memory switches applied at the next boot.

use super::{find, update_settings_json};
use std::path::Path;

/// Turns a Linux machine's x86 memory ordering (`tso`) on or off, or with `None` leaves it to the
/// default, which is off. Read when the machine starts, so it counts from the next start; a machine
/// of another kind has no such switch.
pub fn set_tso(machines: &Path, id: &str, on: Option<bool>) -> Result<(), String> {
    set_linux_switch(machines, id, "tso", on)
}

/// Turns a Linux machine's giving of its free memory back to the Mac (`memory_give_back`) on or
/// off. Read when the machine starts, so it counts from the next start; a machine of another kind
/// has no such switch.
pub fn set_memory_give_back(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    set_linux_switch(machines, id, "memory_give_back", Some(on))
}

/// Sets or clears a Linux machine's paravirtual host-swap size in MiB (`host_swap_mb`). `None` or
/// `Some(0)` removes the setting. Read when the machine starts, so it counts from the next start;
/// a machine of another kind has no such setting.
pub fn set_host_swap_mb(machines: &Path, id: &str, mb: Option<u64>) -> Result<(), String> {
    if find(machines, id)?.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has this setting.".into());
    }
    update_settings_json(machines, id, |settings| {
        match mb.filter(|&size| size > 0) {
            Some(size) => settings["host_swap_mb"] = size.into(),
            None => {
                if let Some(fields) = settings.as_object_mut() {
                    fields.remove("host_swap_mb");
                }
            }
        }
        Ok(())
    })
}

/// Switches a Linux machine's main boot disk (`bootindex=1`) between NVMe (default, `false`) and
/// `virtio-blk-pci` with a dedicated non-polling IOThread (`true`). Requires the machine to be
/// stopped and only applies to Linux machines.
pub fn set_system_disk_virtio(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    let machine = find(machines, id)?;
    if machine.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has this setting.".into());
    }
    crate::snapshots::refuse_unless_stopped(machines, &machine)?;
    update_settings_json(machines, id, |settings| {
        if on {
            settings["system_disk_virtio"] = true.into();
        } else if let Some(fields) = settings.as_object_mut() {
            fields.remove("system_disk_virtio");
        }
        Ok(())
    })
}

fn set_linux_switch(machines: &Path, id: &str, key: &str, on: Option<bool>) -> Result<(), String> {
    if find(machines, id)?.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has this setting.".into());
    }
    update_settings_json(machines, id, |settings| {
        if let Some(on) = on {
            settings[key] = on.into();
        } else if let Some(fields) = settings.as_object_mut() {
            fields.remove(key);
        }
        Ok(())
    })
}
