// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
#[test]
fn a_run_folder_and_the_one_above_it_are_this_users_only() {
    use std::os::unix::fs::PermissionsExt;
    let base = std::env::temp_dir().join(format!("gh-run-mode-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let run = base.join("Run").join("win");
    // As an older version left them: open to everyone.
    fs::create_dir_all(&run).unwrap();
    fs::set_permissions(base.join("Run"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    make_run_folder_private(&run).unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&run), RUN_FOLDER_MODE);
    assert_eq!(mode(&base.join("Run")), RUN_FOLDER_MODE);
    let _ = fs::remove_dir_all(base);
}

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

/// A fresh empty folder for one test, under the system's temporary folder, removed when the
/// test ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

fn scratch() -> Scratch {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name =
        format!("guesthouse-store-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let path = std::env::temp_dir().join(name);
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    Scratch(path)
}

fn add_machine(store: &Path, folder: &str, json: &str) {
    let path = store.join(folder);
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join(MACHINE_FILE), json).unwrap();
}

fn settings(name: &str) -> String {
    format!(
        r#"{{"name": "{name}", "kind": "windows", "cores": 4, "memory_mb": 8192, "disk": "/disks/{name}.img"}}"#
    )
}

#[test]
fn missing_folder_is_empty() {
    let store = scratch();
    assert_eq!(list(&store.join("not-there")).unwrap(), Listing::default());
}

#[test]
fn reads_a_machine_as_stopped() {
    let store = scratch();
    add_machine(&store, "win", &settings("Windows 11"));
    let listing = list(&store).unwrap();
    assert!(listing.skipped.is_empty());
    let machine = &listing.machines[0];
    assert_eq!(machine.name, "Windows 11");
    assert_eq!(machine.kind, "windows");
    assert_eq!(machine.cores, 4);
    assert_eq!(machine.memory_mb, 8192);
    assert_eq!(machine.disk, "/disks/Windows 11.img");
    assert_eq!(machine.state, State::Off);
    assert_eq!(machine.frames, None);
    assert_eq!(machine.qmp, None);
    assert_eq!(machine.clipboard, None, "a machine the agent does not start has no port");
    assert_eq!(machine.folder, store.join("win").display().to_string());
}

#[test]
fn reads_screen_and_input() {
    let store = scratch();
    add_machine(
        &store,
        "win",
        r#"{"name": "W", "kind": "windows", "cores": 4, "memory_mb": 8192, "disk": "/d.img",
            "frames": "rmhost.frames", "qmp": "/run/rmhost-qmp.sock"}"#,
    );
    let listing = list(&store).unwrap();
    let machine = &listing.machines[0];
    assert_eq!(machine.frames.as_deref(), Some("rmhost.frames"));
    assert_eq!(machine.qmp.as_deref(), Some("/run/rmhost-qmp.sock"));
    let json = serde_json::to_value(&listing).unwrap();
    assert_eq!(json["machines"][0]["frames"], "rmhost.frames");
    assert_eq!(json["machines"][0]["qmp"], "/run/rmhost-qmp.sock");
}

#[test]
fn missing_screen_and_input_cross_as_null() {
    let store = scratch();
    add_machine(&store, "win", &settings("Win"));
    let json = serde_json::to_value(list(&store).unwrap()).unwrap();
    assert!(json["machines"][0]["frames"].is_null());
    assert!(json["machines"][0]["qmp"].is_null());
}

#[test]
fn sorts_by_name() {
    let store = scratch();
    add_machine(&store, "a", &settings("Zed"));
    add_machine(&store, "b", &settings("Alpha"));
    let names: Vec<_> = list(&store).unwrap().machines.into_iter().map(|m| m.name).collect();
    assert_eq!(names, ["Alpha", "Zed"]);
}

#[test]
fn a_large_settings_file_is_skipped_without_hiding_other_machines() {
    let store = scratch();
    add_machine(&store, "good", &settings("Good"));
    add_machine(&store, "big", &settings("Big"));
    let file = store.join("big").join(MACHINE_FILE);
    fs::OpenOptions::new().write(true).open(&file).unwrap().set_len(MAX_SETTINGS_BYTES as u64 + 1).unwrap();
    let listing = list(&store).unwrap();
    assert_eq!(listing.machines.len(), 1);
    assert_eq!(listing.machines[0].name, "Good");
    assert!(listing.skipped[0].reason.contains("4 MiB"));
    assert!(find(&store, "big").unwrap_err().contains("4 MiB"));
    assert!(set_pause_on_sleep(&store, "big", true).is_err());
    assert_eq!(fs::metadata(file).unwrap().len(), MAX_SETTINGS_BYTES as u64 + 1);
}

#[test]
fn an_edit_that_would_make_settings_unreadable_preserves_the_original() {
    let store = scratch();
    add_machine(&store, "vm", &settings("Original"));
    let result = update_settings_json(&store, "vm", |settings| {
        settings["future"] = "x".repeat(MAX_SETTINGS_BYTES).into();
        Ok(())
    });
    assert!(result.unwrap_err().contains(MACHINE_FILE));
    assert_eq!(find(&store, "vm").unwrap().name, "Original");
}

#[test]
fn skips_broken_and_empty_folders_but_keeps_the_rest() {
    let store = scratch();
    add_machine(&store, "good", &settings("Good"));
    add_machine(&store, "broken", "{ not json");
    add_machine(&store, "short", r#"{"name": "Short"}"#);
    fs::create_dir_all(store.join("empty")).unwrap();
    let listing = list(&store).unwrap();
    assert_eq!(listing.machines.len(), 1);
    assert_eq!(listing.machines[0].name, "Good");
    let skipped: Vec<_> = listing.skipped.iter().map(|s| s.folder.clone()).collect();
    let expected: Vec<_> =
        ["broken", "empty", "short"].iter().map(|f| store.join(f).display().to_string()).collect();
    assert_eq!(skipped, expected);
    assert!(listing.skipped[1].reason.starts_with("cannot read"));
}

#[test]
fn ignores_plain_files() {
    let store = scratch();
    fs::write(store.join(".DS_Store"), b"").unwrap();
    assert_eq!(list(&store).unwrap(), Listing::default());
}

#[test]
fn listing_serialises_with_state_in_lowercase() {
    let store = scratch();
    add_machine(&store, "win", &settings("Win"));
    let json = serde_json::to_value(list(&store).unwrap()).unwrap();
    assert_eq!(json["machines"][0]["state"], "off");
    assert_eq!(json["skipped"], serde_json::json!([]));
}

#[test]
fn an_installer_kernel_is_read_only_with_both_its_files() {
    let store = scratch();
    let machines = store.join("Machines");
    let file = |extra: &str| {
        format!(
            r#"{{"name": "U", "kind": "linux", "cores": 4, "memory_mb": 3072, "disk": "disk.img",
                "firmware_code": "code.fd", "firmware_vars": "vars.fd"{extra}}}"#
        )
    };
    add_machine(
        &machines,
        "u",
        &file(
            r#", "installer_kernel": "boot/vmlinuz", "installer_initrd": "boot/initrd",
                "installer_command_line": "autoinstall ---""#,
        ),
    );
    add_machine(&machines, "v", &file(r#", "installer_kernel": "boot/vmlinuz""#));
    let listing = list(&machines).unwrap().machines;
    let boot = listing[0].launch.as_ref().unwrap().installer_boot.clone();
    assert_eq!(
        boot,
        Some(InstallerBoot {
            kernel: machines.join("u/boot/vmlinuz"),
            initrd: machines.join("u/boot/initrd"),
            command_line: "autoinstall ---".into(),
        })
    );
    assert_eq!(listing[1].launch.as_ref().unwrap().installer_boot, None);
}

#[test]
fn a_machine_with_firmware_files_can_be_started_and_gets_its_screen_and_input_names() {
    let store = scratch();
    add_machine(
        &store.join("Machines"),
        "win",
        r#"{"name": "W", "kind": "windows", "cores": 4, "memory_mb": 6144, "disk": "win.img",
            "firmware_code": "code.fd", "firmware_vars": "/abs/vars.fd",
            "stick": "stick.img", "option_rom": "pvgfb.rom", "modes": ["1024x768@60"]}"#,
    );
    let machines = store.join("Machines");
    let machine = list(&machines).unwrap().machines.remove(0);
    assert!(machine.startable);
    assert_eq!(machine.id, "win");
    let run = store.join("Run/win");
    assert_eq!(machine.frames.as_deref(), Some("guesthouse.win"));
    assert_eq!(machine.qmp, Some(run.join("input.sock").display().to_string()));
    assert_eq!(machine.modes, ["1024x768@60"]);
    // The app gives a Windows machine the clipboard's port, as it does a Linux one.
    assert_eq!(machine.clipboard, Some(run.join("clip.sock").display().to_string()));
    let launch = machine.launch.unwrap();
    // Relative names are inside the machine's folder, absolute ones stay as they are.
    assert_eq!(launch.disk, machines.join("win/win.img"));
    assert_eq!(launch.firmware_code, machines.join("win/code.fd"));
    assert_eq!(launch.firmware_vars, PathBuf::from("/abs/vars.fd"));
    assert_eq!(launch.stick, Some(machines.join("win/stick.img")));
    // An older version's option ROM is not used; Kosmodrom's is, when the folder has it.
    assert_eq!(launch.kosm_rom, None);
    fs::write(machines.join("win").join(crate::launch::KOSM_ROM_FILE), b"").unwrap();
    let launch = list(&machines).unwrap().machines.remove(0).launch.unwrap();
    assert_eq!(launch.kosm_rom, Some(machines.join("win").join(crate::launch::KOSM_ROM_FILE)));
    assert_eq!(launch.modes, ["1024x768@60"]);
    assert_eq!(launch.control_socket, run.join("qmp.sock"));
    assert_eq!(launch.cores, 4);
}

#[test]
fn explicit_modes_are_limited_before_the_machine_can_be_launched() {
    let machines = scratch();
    let load = |modes: Vec<&str>| {
        let settings = serde_json::json!({"name":"Example","kind":"linux","disk":"main.img",
            "cores":2,"memory_mb":2048,"firmware_code":"code","firmware_vars":"vars","modes":modes});
        add_machine(&machines, "m", &settings.to_string());
        find(&machines, "m")
    };
    assert!(load(vec!["5120x2880@240"; 16]).is_ok());
    for bad in [
        vec!["640x480@60"; 17],
        vec!["65535x65535@60"],
        vec!["1280x720@241"],
        vec!["1280x720@60,640x480@60"],
        vec!["000000000640x480@60"],
        vec![],
    ] {
        assert!(load(bad).unwrap_err().contains("modes"));
    }
}

#[test]
fn modes_default_to_run_sh_s_list_and_written_screen_names_win() {
    let store = scratch();
    let machines = store.join("Machines");
    add_machine(
        &machines,
        "win",
        r#"{"name": "W", "kind": "windows", "cores": 1, "memory_mb": 1, "disk": "d",
            "firmware_code": "c", "firmware_vars": "v", "frames": "mine.frames"}"#,
    );
    let machine = list(&machines).unwrap().machines.remove(0);
    assert_eq!(machine.frames.as_deref(), Some("mine.frames"));
    let modes = machine.launch.unwrap().modes;
    assert_eq!(modes, ["1920x1080@60", "1280x800@60", "1024x768@60", "640x480@60"]);
}

#[test]
fn a_linux_machine_starts_largest_first_and_then_at_its_window_s_last_mode() {
    let store = scratch();
    let machines = store.join("Machines");
    add_machine(
        &machines,
        "deb",
        r#"{"name": "D", "kind": "linux", "cores": 1, "memory_mb": 1, "disk": "d",
            "firmware_code": "c", "firmware_vars": "v"}"#,
    );
    let modes = |machines: &Path| list(machines).unwrap().machines.remove(0).launch.unwrap().modes;
    assert_eq!(modes(&machines), ["1920x1080@60", "1280x800@60", "1024x768@60", "640x480@60"]);
    let folder = machines.join("deb");
    remember_screen_mode(&folder, "linux", "2560x1416@60").unwrap();
    assert_eq!(
        modes(&machines),
        ["2560x1416@60", "1920x1080@60", "1280x800@60", "1024x768@60", "640x480@60"]
    );
    // Behind a smaller one only what is no larger, once: the guest may take the largest.
    remember_screen_mode(&folder, "linux", "1280x800@60").unwrap();
    assert_eq!(modes(&machines), ["1280x800@60", "1024x768@60", "640x480@60"]);
    remember_screen_mode(&folder, "linux", "1600x700@60").unwrap();
    assert_eq!(modes(&machines), ["1600x700@60", "640x480@60"]);
    // What is no mode is neither written nor read.
    remember_screen_mode(&folder, "linux", "banana").unwrap();
    assert_eq!(modes(&machines)[0], "1600x700@60");
    fs::write(folder.join(SCREEN_MODE_FILE), "99999x1@60\n").unwrap();
    assert_eq!(modes(&machines)[0], "1920x1080@60");
}

#[test]
fn only_a_linux_machine_whose_file_says_tso_true_asks_for_x86_ordering() {
    let store = scratch();
    let machines = store.join("Machines");
    for (id, kind, tso) in [
        ("on", "linux", r#", "tso": true"#),
        ("off", "linux", r#", "tso": false"#),
        ("none", "linux", ""),
        ("win", "windows", r#", "tso": true"#),
    ] {
        add_machine(
            &machines,
            id,
            &format!(
                r#"{{"name": "{id}", "kind": "{kind}", "cores": 1, "memory_mb": 1, "disk": "d",
                    "firmware_code": "c", "firmware_vars": "v"{tso}}}"#
            ),
        );
    }
    let tso = |id: &str| find(&machines, id).unwrap().launch.unwrap().tso;
    assert!(tso("on"));
    assert!(!tso("off"));
    assert!(!tso("none"));
    assert!(!tso("win"));
}

#[test]
fn only_a_linux_machine_whose_file_says_memory_give_back_true_gets_the_balloon() {
    let store = scratch();
    let machines = store.join("Machines");
    for (id, kind, key) in [
        ("on", "linux", r#", "memory_give_back": true"#),
        ("off", "linux", r#", "memory_give_back": false"#),
        ("none", "linux", ""),
        ("win", "windows", r#", "memory_give_back": true"#),
    ] {
        add_machine(
            &machines,
            id,
            &format!(
                r#"{{"name": "{id}", "kind": "{kind}", "cores": 1, "memory_mb": 1, "disk": "d",
                    "firmware_code": "c", "firmware_vars": "v"{key}}}"#
            ),
        );
    }
    let both = |id: &str| {
        let machine = find(&machines, id).unwrap();
        (machine.memory_give_back, machine.launch.unwrap().memory_give_back)
    };
    assert_eq!(both("on"), (true, true));
    assert_eq!(both("off"), (false, false));
    assert_eq!(both("none"), (false, false));
    assert_eq!(both("win"), (false, false));
}

#[test]
fn the_two_linux_switches_are_written_read_back_and_refused_for_windows() {
    let store = scratch();
    let machines = store.join("Machines");
    for (id, kind) in [("lin", "linux"), ("win", "windows")] {
        add_machine(
            &machines,
            id,
            &format!(
                r#"{{"name": "{id}", "kind": "{kind}", "cores": 1, "memory_mb": 1, "disk": "d",
                    "firmware_code": "c", "firmware_vars": "v", "sound": false}}"#
            ),
        );
    }
    let both = |id: &str| {
        let machine = find(&machines, id).unwrap();
        let launch = machine.launch.unwrap();
        ((machine.tso, launch.tso), (machine.memory_give_back, launch.memory_give_back))
    };
    assert_eq!(both("lin"), ((false, false), (false, false)), "off without the keys");
    set_tso(&machines, "lin", Some(true)).unwrap();
    assert_eq!(both("lin"), ((true, true), (false, false)));
    set_memory_give_back(&machines, "lin", true).unwrap();
    assert_eq!(both("lin"), ((true, true), (true, true)));
    set_tso(&machines, "lin", Some(false)).unwrap();
    assert_eq!(both("lin"), ((false, false), (true, true)));
    let file: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(machines.join("lin").join(MACHINE_FILE)).unwrap()).unwrap();
    assert_eq!((file["tso"].as_bool(), file["memory_give_back"].as_bool()), (Some(false), Some(true)));
    assert_eq!(file["sound"], false, "every other setting stays");
    assert!(set_tso(&machines, "win", Some(true)).unwrap_err().contains("Linux"));
    assert!(set_memory_give_back(&machines, "win", true).is_err());
    let win = fs::read_to_string(machines.join("win").join(MACHINE_FILE)).unwrap();
    assert!(!win.contains("tso") && !win.contains("memory_give_back"), "nothing written for Windows");
    assert!(set_tso(&machines, "nobody", Some(true)).is_err());
}

#[test]
fn host_swap_mb_is_linux_only_persisted_and_clearable() {
    let store = scratch();
    let machines = store.join("Machines");
    for (id, kind, extra) in [
        ("lin", "linux", ""),
        ("preset", "linux", r#", "host_swap_mb": 4096"#),
        ("zero", "linux", r#", "host_swap_mb": 0"#),
        ("win", "windows", r#", "host_swap_mb": 2048"#),
    ] {
        add_machine(
            &machines,
            id,
            &format!(
                r#"{{"name": "{id}", "kind": "{kind}", "cores": 2, "memory_mb": 2048, "disk": "d",
                    "firmware_code": "c", "firmware_vars": "v"{extra}}}"#
            ),
        );
    }
    let read_pair = |id: &str| {
        let m = find(&machines, id).unwrap();
        (m.host_swap_mb, m.launch.unwrap().host_swap_mb)
    };
    assert_eq!(read_pair("lin"), (None, 0));
    assert_eq!(read_pair("preset"), (Some(4096), 4096));
    assert_eq!(read_pair("zero"), (None, 0));
    assert_eq!(read_pair("win"), (None, 0));

    set_host_swap_mb(&machines, "lin", Some(2048)).unwrap();
    assert_eq!(read_pair("lin"), (Some(2048), 2048));
    set_host_swap_mb(&machines, "lin", Some(0)).unwrap();
    assert_eq!(read_pair("lin"), (None, 0));
    set_host_swap_mb(&machines, "lin", Some(1024)).unwrap();
    set_host_swap_mb(&machines, "lin", None).unwrap();
    assert_eq!(read_pair("lin"), (None, 0));
    let raw = fs::read_to_string(machines.join("lin").join(MACHINE_FILE)).unwrap();
    assert!(!raw.contains("host_swap_mb"));

    assert!(set_host_swap_mb(&machines, "win", Some(2048)).unwrap_err().contains("Linux"));
    assert!(set_host_swap_mb(&machines, "nobody", Some(2048)).is_err());

    let preset = find(&machines, "preset").unwrap();
    let budget = preset.memory_budget(true, Some(crate::launch::COMPACT_HOST_RAM_MB));
    assert_eq!(budget.guest_ram_mb, 2048);
    assert_eq!(budget.host_swap_mb, 4096);
    assert_eq!(budget.hostmem_bar2_mb, 1024);
    assert_eq!(budget.total_committed_mb, 7168);
    assert!(budget.hostmem_scaled);
    assert!(!budget.overcommitted);
}

#[test]
fn a_windows_machine_starts_largest_first_and_remembers_screen_mode_without_duplicate_size() {
    let store = scratch();
    let folder = store.join("win");
    fs::create_dir_all(&folder).unwrap();
    assert_eq!(default_modes(&folder), ["1920x1080@60", "1280x800@60", "1024x768@60", "640x480@60"]);
    remember_screen_mode(&folder, "windows", "1920x1080@240").unwrap();
    assert!(folder.join(SCREEN_MODE_FILE).exists());
    // The smaller sizes have the window's rate: a game in one is held to it.
    assert_eq!(default_modes(&folder), ["1920x1080@240", "1280x800@240", "1024x768@240", "640x480@240"]);
    remember_screen_mode(&folder, "windows", "2560x1416@240").unwrap();
    assert_eq!(
        default_modes(&folder),
        ["2560x1416@240", "1920x1080@240", "1280x800@240", "1024x768@240", "640x480@240"]
    );
}

#[test]
fn a_window_is_offered_what_a_start_at_its_size_is_unless_the_file_names_the_modes() {
    let machines = scratch();
    let folder = machines.join("win");
    let write = |modes: serde_json::Value| {
        let settings = serde_json::json!({"name": "W", "kind": "windows", "cores": 1, "memory_mb": 1,
            "disk": "d", "firmware_code": "c", "firmware_vars": "v", "modes": modes});
        add_machine(&machines, "win", &settings.to_string());
    };
    write(serde_json::Value::Null);
    remember_screen_mode(&folder, "windows", "1280x760@240").unwrap();
    assert_eq!(default_modes(&folder), ["1280x760@240", "640x480@240"]);
    for mode in
        ["2560x1520@120", "1920x1080@60", "1600x700@60", "1280x760@240", "640x400@60", "5120x2880@240"]
    {
        let offered = modes_for_window(&folder, mode);
        remember_screen_mode(&folder, "windows", mode).unwrap();
        assert_eq!(offered, default_modes(&folder));
        assert_eq!(offered[0], mode);
        let (width, height) = mode_size(mode).unwrap();
        let mut sizes: Vec<_> = offered.iter().map(|mode| mode_size(mode).unwrap()).collect();
        assert!(sizes.iter().all(|&(w, h)| w <= width && h <= height), "{offered:?}");
        sizes.sort();
        sizes.dedup();
        assert_eq!(sizes.len(), offered.len(), "{offered:?}");
    }
    // The graphics process says what is wrong with a size that is no mode.
    assert_eq!(modes_for_window(&folder, "96x80@60"), ["96x80@60"]);
    write(serde_json::json!(["1920x1080@60", "1280x800@60"]));
    assert_eq!(modes_for_window(&folder, "2560x1520@120"), ["2560x1520@120"]);
}

#[test]
fn a_machine_with_only_one_firmware_file_is_not_startable() {
    let store = scratch();
    add_machine(
        &store,
        "half",
        r#"{"name": "H", "kind": "windows", "cores": 1, "memory_mb": 1, "disk": "d", "firmware_code": "c"}"#,
    );
    let machine = list(&store).unwrap().machines.remove(0);
    assert!(!machine.startable && machine.launch.is_none() && machine.frames.is_none());
}

#[test]
fn find_takes_a_folder_name_and_nothing_that_climbs_out() {
    let store = scratch();
    add_machine(&store, "win", &settings("Win"));
    assert_eq!(find(&store, "win").unwrap().name, "Win");
    assert!(find(&store, "nobody").is_err());
    assert!(find(&store, "../win").is_err());
    assert!(find(&store, "").is_err());
    assert!(find(&store, ".hidden").is_err());
}

#[test]
fn virtiofs_defaults_to_read_only_without_a_matching_explicit_grant() {
    let root = scratch();
    let machines = root.join("Support/Machines");
    let folder = root.join("Shared");
    fs::create_dir_all(&folder).unwrap();
    let mut settings = serde_json::json!({
        "name": "lin", "kind": "linux", "cores": 2, "memory_mb": 2048, "disk": "disk.img",
        "shared_folder": folder, "shared_folder_virtiofs": true,
    });
    let read = || find(&machines, "lin").unwrap();
    add_machine(&machines, "lin", &settings.to_string());
    assert!(read().shared_folder_read_only);
    settings["shared_folder_read_only"] = false.into();
    add_machine(&machines, "lin", &settings.to_string());
    assert!(read().shared_folder_read_only);

    set_share_read_only(&machines, &read(), false).unwrap();
    assert!(!read().shared_folder_read_only);
    update_settings_json(&machines, "lin", |json| {
        json.as_object_mut().unwrap().remove("shared_folder_virtiofs");
        Ok(())
    })
    .unwrap();
    assert!(read().shared_folder_read_only);
    update_settings_json(&machines, "lin", |json| {
        json["shared_folder_virtiofs"] = true.into();
        json.as_object_mut().unwrap().remove("shared_folder_read_only");
        Ok(())
    })
    .unwrap();
    assert!(read().shared_folder_read_only);
    set_share_read_only(&machines, &read(), false).unwrap();
    assert!(!read().shared_folder_project_files);
    set_share_project_files(&machines, &read(), true).unwrap();
    assert!(read().shared_folder_project_files);
    let original = read();
    fs::rename(&folder, root.join("Original")).unwrap();
    fs::create_dir(&folder).unwrap();
    assert!(read().shared_folder_read_only);
    assert!(!read().shared_folder_project_files);
    assert!(original.virtiofs_path(folder.to_str().unwrap()).is_err());
    assert!(set_share_read_only(&machines, &original, false).is_err());
    assert!(set_share_project_files(&machines, &original, true).is_err());
}

#[test]
fn virtiofs_project_files_do_not_follow_a_retargeted_symlink() {
    use std::os::unix::fs::symlink;
    let root = scratch();
    let machines = root.join("Support/Machines");
    let link = root.join("Shared");
    let first = root.join("First");
    let second = root.join("Second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    symlink(&first, &link).unwrap();
    let settings = serde_json::json!({
        "name": "lin", "kind": "linux", "cores": 2, "memory_mb": 2048, "disk": "disk.img",
        "shared_folder": link, "shared_folder_virtiofs": true, "shared_folder_read_only": true,
    });
    add_machine(&machines, "lin", &settings.to_string());
    let read = || find(&machines, "lin").unwrap();
    set_share_project_files(&machines, &read(), true).unwrap();
    let original = read();
    assert!(original.shared_folder_project_files && original.shared_folder_read_only);
    fs::remove_file(&link).unwrap();
    symlink(&second, &link).unwrap();
    assert!(!read().shared_folder_project_files);
    assert!(original.virtiofs_path(link.to_str().unwrap()).is_err());
    assert!(set_share_project_files(&machines, &original, true).is_err());
    set_shared_folder(&machines, "lin", first.to_str(), true).unwrap();
    assert!(!read().shared_folder_project_files);
}

#[test]
fn shared_folder_round_trips_and_creates_key_for_windows() {
    let root = scratch();
    let machines = root.join("Support/Machines");
    let shared = root.join("Shared");
    fs::create_dir_all(&shared).unwrap();
    add_machine(&machines, "win", &settings("Win"));
    set_shared_folder(&machines, "win", Some(&shared.display().to_string()), true).unwrap();
    let updated = find(&machines, "win").unwrap();
    assert_eq!(updated.shared_folder.as_deref(), Some(shared.to_string_lossy().as_ref()));
    assert!(updated.shared_folder_read_only);
    assert!(updated.share_address.as_deref().is_some_and(|a| a.starts_with("http://10.0.2.4/")));
    assert!(!updated.share_quarantine);
    crate::share::set_quarantine(&machines, "win", true).unwrap();
    set_share_read_only(&machines, &updated, false).unwrap();
    assert!(find(&machines, "win").unwrap().share_quarantine);

    set_shared_folder(&machines, "win", None, false).unwrap();
    let cleared = find(&machines, "win").unwrap();
    assert!(!cleared.share_quarantine);
    assert_eq!(cleared.shared_folder, None);
    assert!(!cleared.shared_folder_read_only);
    assert_eq!(cleared.share_address, None);
}

#[test]
fn vmm_preference_defaults_to_auto_and_round_trips_in_machine_json() {
    use crate::vmm::VmmPreference;

    let store = scratch();
    let machines = store.join("Machines");
    for (id, extra) in [
        ("defaulted", ""),
        ("auto", r#", "vmm": "auto""#),
        ("qemu", r#", "vmm": "qemu""#),
        ("native", r#", "vmm": "guesthouse-vmm""#),
    ] {
        add_machine(
            &machines,
            id,
            &format!(
                r#"{{"name": "{id}", "kind": "linux", "cores": 2, "memory_mb": 2048, "disk": "d",
                    "firmware_code": "c", "firmware_vars": "v"{extra}}}"#
            ),
        );
    }

    assert_eq!(vmm_preference(&machines, "defaulted").unwrap(), VmmPreference::Auto);
    assert_eq!(find(&machines, "defaulted").unwrap().launch.unwrap().vmm, VmmPreference::Auto);
    assert_eq!(vmm_preference(&machines, "auto").unwrap(), VmmPreference::Auto);
    assert_eq!(vmm_preference(&machines, "qemu").unwrap(), VmmPreference::Auto);
    assert_eq!(find(&machines, "qemu").unwrap().launch.unwrap().vmm, VmmPreference::Auto);
    assert_eq!(vmm_preference(&machines, "native").unwrap(), VmmPreference::GuesthouseVmm);
    assert_eq!(find(&machines, "native").unwrap().launch.unwrap().vmm, VmmPreference::GuesthouseVmm);

    set_vmm(&machines, "defaulted", VmmPreference::GuesthouseVmm).unwrap();
    assert_eq!(vmm_preference(&machines, "defaulted").unwrap(), VmmPreference::GuesthouseVmm);
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(machines.join("defaulted").join(MACHINE_FILE)).unwrap())
            .unwrap();
    assert_eq!(raw["vmm"], "guesthouse-vmm");

    add_machine(
        &machines,
        "invalid",
        r#"{"name": "bad", "kind": "linux", "cores": 2, "memory_mb": 2048, "disk": "d", "vmm": "bogus"}"#,
    );
    assert!(find(&machines, "invalid").is_err());
}
