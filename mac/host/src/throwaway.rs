// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Throwaway machines and self-deleting copies.
//!
//! When `throwaway` is enabled, each start clones the machine's disk and NVRAM vars into
//! `run_dir/throwaway/` (instant and space-sharing on APFS) and launches QEMU against those clones
//! so the machine's saved files stay untouched. Once QEMU exits, those scratch clones are removed.
//! Copies marked with `delete-when-stopped` remove their machine folder too after a run stops.

use crate::create::{self, DISK_FILE, VARS_FILE};
use crate::launch::Launch;
use crate::snapshots::refuse_unless_stopped;
use crate::store;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

/// Marker file inside a machine's folder indicating it deletes itself once a run stops.
pub const DELETE_WHEN_STOPPED: &str = "delete-when-stopped";

/// Subdirectory inside the run folder holding ephemeral APFS clones for a throwaway start.
pub const RUN_COPY_DIR: &str = "throwaway";

/// Enables or disables throwaway mode in machine `id`'s `machine.json`. Refuses if running. A copy
/// that is no throwaway any more is to be kept, so it does not delete itself either, and one that was
/// none until now may hold work of that time, whatever an older version left in its folder.
pub fn set_enabled(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    let machine = store::find(machines, id)?;
    refuse_unless_stopped(machines, &machine)?;
    if !(on && machine.throwaway)
        && let Err(error) = fs::remove_file(Path::new(&machine.folder).join(DELETE_WHEN_STOPPED))
        && error.kind() != ErrorKind::NotFound
    {
        return Err(format!("Cannot keep {} from deleting itself: {error}", machine.name));
    }
    store::update_settings_json(machines, id, |settings| {
        settings["throwaway"] = on.into();
        Ok(())
    })
}

/// If `machine.throwaway` is enabled, clones disk and NVRAM vars into `launch.run_dir/throwaway`
/// and redirects `launch` to those ephemeral copies so the originals are never modified. With `again`
/// (the guest restarts) the run goes on with the copies it has.
pub fn prepare_run(machine: &store::Machine, launch: &mut Launch, again: bool) -> Result<(), String> {
    if !machine.throwaway {
        return Ok(());
    }
    let scratch = launch.run_dir.join(RUN_COPY_DIR);
    if !again {
        let _ = fs::remove_dir_all(&scratch);
    }
    fs::create_dir_all(&scratch).map_err(|e| format!("Cannot make {}: {e}", scratch.display()))?;
    let copy = |from: &Path, to: &Path| if to.exists() { Ok(()) } else { create::clone_or_copy(from, to) };

    let result = (|| -> Result<(), String> {
        let scratch_disk = scratch.join(DISK_FILE);
        copy(&launch.disk, &scratch_disk).map_err(|e| format!("Cannot prepare throwaway disk: {e}"))?;
        let scratch_vars = scratch.join(VARS_FILE);
        copy(&launch.firmware_vars, &scratch_vars)
            .map_err(|e| format!("Cannot prepare throwaway firmware settings: {e}"))?;
        launch.disk = scratch_disk;
        launch.firmware_vars = scratch_vars;
        for (idx, disk) in launch.extra_disks.iter_mut().enumerate() {
            let scratch_extra = scratch.join(format!("extra-{}.img", idx + 1));
            copy(&disk.path, &scratch_extra)
                .map_err(|e| format!("Cannot prepare throwaway extra disk {}: {e}", idx + 1))?;
            disk.path = scratch_extra;
        }
        if let Some(tpm_src) = &launch.tpm_state {
            let scratch_tpm = scratch.join(crate::security::TPM_DIR);
            if !scratch_tpm.exists() {
                crate::security::copy_tpm_state(tpm_src, &scratch_tpm)?;
            }
            fs::create_dir_all(&scratch_tpm).map_err(|e| format!("Cannot make throwaway TPM folder: {e}"))?;
            launch.tpm_state = Some(scratch_tpm);
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&scratch);
    }
    result
}

/// Removes ephemeral throwaway clones from `run_dir`, and if `delete_if_marked` is true and the
/// machine has the `delete-when-stopped` marker, removes the machine folder and run folder.
pub fn cleanup_after_stop(machines: &Path, id: &str, run_dir: &Path, delete_if_marked: bool) {
    let _ = fs::remove_dir_all(run_dir.join(RUN_COPY_DIR));
    if !delete_if_marked || id.is_empty() || id.contains('/') || id.starts_with('.') {
        return;
    }
    let folder = machines.join(id);
    if folder.join(DELETE_WHEN_STOPPED).is_file() {
        if let Err(error) = fs::remove_dir_all(&folder) {
            eprintln!("guesthouse-agent: {id}: cannot remove throwaway copy {}: {error}", folder.display());
        }
        let _ = fs::remove_dir_all(run_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::DEFAULT_SCALE;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("gh-throwaway-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn make_machine(machines: &Path, id: &str, throwaway: bool) {
        let dir = machines.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(DISK_FILE), b"original disk bytes").unwrap();
        fs::write(dir.join("code.fd"), b"code").unwrap();
        fs::write(dir.join(VARS_FILE), b"original vars").unwrap();
        let json = serde_json::json!({
            "name": id,
            "kind": "windows",
            "cores": 2,
            "memory_mb": 2048,
            "disk": DISK_FILE,
            "firmware_code": "code.fd",
            "firmware_vars": VARS_FILE,
            "throwaway": throwaway,
        });
        fs::write(dir.join(store::MACHINE_FILE), json.to_string()).unwrap();
    }

    #[test]
    fn throwaway_run_writes_go_to_ephemeral_clones_keeping_original_intact() {
        let root = scratch();
        let machines = root.0.join("Machines");
        make_machine(&machines, "demo", false);
        set_enabled(&machines, "demo", true).unwrap();

        let machine = store::find(&machines, "demo").unwrap();
        assert!(machine.throwaway);
        let mut launch = Launch {
            kind: "windows".into(),
            scale: DEFAULT_SCALE,
            keyboard: None,
            sound: false,
            sound_on: true,
            tso: false,
            large_mtu: false,
            memory_give_back: false,
            host_swap_mb: 0,
            kosm_input: false,
            kosm_bus: false,
            kosm_bus_services: Default::default(),
            kosm_fs_bin: None,
            kosm_rom: None,
            hostmem_mb: 0,
            cores: 2,
            memory_mb: 2048,
            disk: machines.join("demo").join(DISK_FILE),
            disk_flush: Default::default(),
            system_disk_virtio: false,
            firmware_code: machines.join("demo").join("code.fd"),
            firmware_vars: machines.join("demo").join(VARS_FILE),
            stick: None,
            installer: None,
            disc: None,
            manual_linux: false,
            disk_first: false,
            answer_disc: None,
            installer_boot: None,
            modes: vec![],
            frame_name: "guesthouse.demo".into(),
            run_dir: store::run_folder(&machines, "demo"),
            control_socket: PathBuf::from("/tmp/qmp.sock"),
            input_socket: PathBuf::from("/tmp/in.sock"),
            remote_socket: PathBuf::from("/tmp/rem.sock"),
            clipboard_socket: PathBuf::from("/tmp/clip.sock"),
            app_windows_socket: None,
            guest_agent_socket: PathBuf::from("/tmp/agent.sock"),
            host_socket: PathBuf::from("/tmp/host.sock"),
            host_control: PathBuf::from("/tmp/hc.sock"),
            shared_folder: None,
            extra_disks: vec![],
            network: Default::default(),
            tpm_state: None,
            tpm_socket: None,
            secure_boot: false,
            vmm: Default::default(),
        };

        prepare_run(&machine, &mut launch, false).unwrap();
        assert_ne!(launch.disk, machines.join("demo").join(DISK_FILE));
        assert_ne!(launch.firmware_vars, machines.join("demo").join(VARS_FILE));

        fs::write(&launch.disk, b"mutated in run").unwrap();
        fs::write(&launch.firmware_vars, b"mutated vars").unwrap();
        assert_eq!(fs::read(machines.join("demo").join(DISK_FILE)).unwrap(), b"original disk bytes");
        assert_eq!(fs::read(machines.join("demo").join(VARS_FILE)).unwrap(), b"original vars");

        // The guest restarts: its machine file names the originals again, and the run goes on.
        let mut next = launch.clone();
        next.disk = machines.join("demo").join(DISK_FILE);
        next.firmware_vars = machines.join("demo").join(VARS_FILE);
        prepare_run(&machine, &mut next, true).unwrap();
        assert_eq!(next.disk, launch.disk);
        assert_eq!(fs::read(&next.disk).unwrap(), b"mutated in run");
        assert_eq!(fs::read(&next.firmware_vars).unwrap(), b"mutated vars");
        // A new run starts from the originals.
        next.disk = machines.join("demo").join(DISK_FILE);
        next.firmware_vars = machines.join("demo").join(VARS_FILE);
        prepare_run(&machine, &mut next, false).unwrap();
        assert_eq!(fs::read(&next.disk).unwrap(), b"original disk bytes");

        cleanup_after_stop(&machines, "demo", &launch.run_dir, true);
        assert!(!launch.run_dir.join(RUN_COPY_DIR).exists());
        assert!(machines.join("demo").is_dir(), "regular throwaway stays after stop");
    }

    #[test]
    fn a_copy_whose_throwaway_is_turned_off_stays() {
        let root = scratch();
        let machines = root.0.join("Machines");
        make_machine(&machines, "temp", true);
        fs::write(machines.join("temp").join(DELETE_WHEN_STOPPED), b"waiting\n").unwrap();
        set_enabled(&machines, "temp", true).unwrap();
        assert!(machines.join("temp").join(DELETE_WHEN_STOPPED).exists());
        set_enabled(&machines, "temp", false).unwrap();
        cleanup_after_stop(&machines, "temp", &store::run_folder(&machines, "temp"), true);
        assert!(machines.join("temp").is_dir());
    }

    #[test]
    fn a_mark_from_before_throwaway_was_turned_on_again_goes() {
        let root = scratch();
        let machines = root.0.join("Machines");
        // As an older version left it: turned off, with the mark still there.
        make_machine(&machines, "temp", false);
        fs::write(machines.join("temp").join(DELETE_WHEN_STOPPED), b"waiting\n").unwrap();
        set_enabled(&machines, "temp", true).unwrap();
        cleanup_after_stop(&machines, "temp", &store::run_folder(&machines, "temp"), true);
        assert!(machines.join("temp").is_dir());
    }

    #[test]
    fn self_deleting_copy_removes_machine_folder_after_stop() {
        let root = scratch();
        let machines = root.0.join("Machines");
        make_machine(&machines, "temp", true);
        fs::write(machines.join("temp").join(DELETE_WHEN_STOPPED), b"waiting\n").unwrap();
        let run_dir = store::run_folder(&machines, "temp");
        fs::create_dir_all(run_dir.join(RUN_COPY_DIR)).unwrap();

        cleanup_after_stop(&machines, "temp", &run_dir, false);
        assert!(machines.join("temp").is_dir(), "failed start must not delete machine");

        cleanup_after_stop(&machines, "temp", &run_dir, true);
        assert!(!machines.join("temp").exists());
        assert!(!run_dir.exists());
    }
}
