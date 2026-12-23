//! Tests for making, importing and removing machines.

use super::*;
use crate::machine::load;
use crate::made_for_native::is_made_for_native;
use crate::monitor::stand_in::RecordingMonitor;
use crate::processes::stand_in::fake_process;
use crate::remote_access::read_access;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use serde_json::json;
use std::os::unix::fs::{MetadataExt, symlink};
use std::sync::Arc;

fn plain(scratch: &Scratch, name: &str, iso: Option<&str>) -> NewMachine {
    let iso = iso.map_or_else(|| scratch.write("linux.iso", "disc").display().to_string(), str::to_owned);
    NewMachine {
        name: name.into(),
        iso,
        kind: Kind::Plain,
        windows_disc: false,
        cores: 1,
        ram_gib: 1,
        disk_gib: 2,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    }
}

fn import(scratch: &Scratch, context: &Context) -> Machine {
    scratch.write("home/.local/share/guesthouse/disk/win.qcow2", "user data");
    scratch.write("home/.local/share/guesthouse/disk/vars.fd", "user data");
    import_existing(context).unwrap().unwrap()
}

/// Makes the running VM use this machine's disk.
fn run(context: &Context, machine: &Machine) {
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slots::first()).display());
    let drive = format!("file={},format=qcow2", machine.disk);
    fake_process(context, 60, &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
}

#[test]
fn a_chosen_account_is_kept_for_the_install_and_a_bad_one_refused() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let iso = scratch.write("ubuntu.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "Ubuntu".into(),
        iso,
        kind: Kind::Linux,
        windows_disc: false,
        cores: 2,
        ram_gib: 2,
        disk_gib: 20,
        refresh_hz: None,
        user: "ana".into(),
        password: "chosen".into(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    };
    let made = create(&context, &new).unwrap();
    assert_eq!(made.account(), "ana");
    let file = made.password_file(&context);
    assert_eq!(fs::read_to_string(&file).unwrap(), "chosen\n");
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600, "the password is this user's alone");
    let refused = create(&context, &NewMachine { name: "Two".into(), user: "Ana".into(), ..new.clone() });
    assert!(refused.unwrap_err().0.contains("user name"));
    let refused =
        create(&context, &NewMachine { name: "Two".into(), password: "a\nb".into(), ..new.clone() });
    assert!(refused.unwrap_err().0.contains("password"));
    assert!(!context.paths.machines.join("two").exists(), "a refused machine leaves nothing");
    let random =
        create(&context, &NewMachine { name: "Three".into(), password: String::new(), ..new }).unwrap();
    assert!(!random.password_file(&context).exists(), "the install makes a random one later");
}

#[test]
fn the_import_takes_the_scripts_values_and_leaves_the_files_alone() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    assert_eq!(import_existing(&context).unwrap(), None, "no disk, so nothing to import");
    let mut made = import(&scratch, &context);
    let disk = context.paths.store.join("disk/win.qcow2");
    assert_eq!((made.cores, made.ram_gib, made.refresh_hz, made.vcache_pin), (8, 16, 144, false));
    assert_eq!(made.disk, disk.display().to_string());
    assert_eq!(fs::read(&disk).unwrap(), b"user data");
    made.cores = 12;
    made.save(&context).unwrap();
    assert_eq!(import_existing(&context).unwrap(), None, "a second run must not import again");
    assert_eq!(load(&context, EXISTING_ID).unwrap().cores, 12);
}

#[test]
fn a_machine_starts_at_its_monitor_s_refresh_rate() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let made =
        create(&context, &NewMachine { refresh_hz: Some(60), ..plain(&scratch, "Sixty", None) }).unwrap();
    assert_eq!(made.refresh_hz, 60);
    let made =
        create(&context, &NewMachine { refresh_hz: Some(500), ..plain(&scratch, "Fast", None) }).unwrap();
    assert_eq!(made.refresh_hz, 144, "a rate past what the guest can run keeps the usual one");
}

#[test]
fn a_broken_file_is_never_replaced_by_the_import() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    import(&scratch, &context);
    fs::write(context.paths.machines.join("windows-11/machine.json"), "{").unwrap();
    assert_eq!(import_existing(&context).unwrap(), None);
}

#[test]
fn a_plain_machine_from_a_windows_disc_gets_a_tpm_and_secure_boot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let new = NewMachine { windows_disc: true, ..plain(&scratch, "By Hand", None) };
    let made = create(&context, &new).unwrap();
    assert!(made.kind == Kind::Plain && made.tpm && !made.installing && !made.has_gpu());
    assert!(!made.nvme, "what a plain machine boots may have no NVMe driver");
    assert_eq!(fs::read_to_string(&made.vars).unwrap(), "firmware settings with keys");
}

#[test]
fn a_plain_machine_gets_a_folder_disk_and_firmware() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let made = create(&context, &plain(&scratch, " Tiny, Linux! ", None)).unwrap();
    assert_eq!((made.id.as_str(), made.name.as_str()), ("tiny-linux", "Tiny, Linux!"));
    assert!(made.owns_files(&context) && !made.installing && !made.has_gpu() && !made.tpm);
    assert_eq!(fs::read_to_string(&made.vars).unwrap(), "blank firmware settings");
    assert_eq!(load(&context, "tiny-linux").unwrap(), made);
    assert_eq!(read_access(&context, &made), Access::default(), "Remote Desktop and SSH are Windows'");
    let second = create(&context, &plain(&scratch, "Tiny Linux", None)).unwrap();
    assert_eq!(second.id, "tiny-linux-2", "a second machine with this name gets its own folder");
    assert_eq!(new_id(&context, "???"), "machine");
}

#[test]
fn an_install_that_wouldnt_fit_offers_a_number_that_would() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.install_room = Some(0);
    context.ram_limit = Some(6);
    fs::create_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let iso = scratch.write("win.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "Win".into(),
        iso,
        kind: Kind::Windows,
        windows_disc: true,
        cores: 8,
        ram_gib: 16,
        disk_gib: 80,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    };
    assert!(create(&context, &new).unwrap_err().0.contains("room for 6 GiB"));
}

#[test]
fn with_no_firmware_it_says_what_to_install() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.paths.firmware.vars = scratch.path("not-installed");
    let iso = scratch.write("disc.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "VM".into(),
        iso,
        kind: Kind::Plain,
        windows_disc: false,
        cores: 2,
        ram_gib: 2,
        disk_gib: 4,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    };
    assert_eq!(create(&context, &new).unwrap_err().0, NO_FIRMWARE);
}

#[test]
fn a_new_windows_machine_installs_with_a_tpm_on_nvme() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.install_room = Some(0);
    fs::create_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let iso = scratch.write("win.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "Win".into(),
        iso,
        kind: Kind::Windows,
        windows_disc: true,
        cores: 2,
        ram_gib: 4,
        disk_gib: 64,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    };
    let made = create(&context, &new).unwrap();
    assert!(made.installing && made.tpm && made.nvme && !made.has_gpu());
    assert_eq!(fs::read_to_string(&made.vars).unwrap(), "firmware settings with keys");
    assert_eq!(read_access(&context, &made), Access::NEW);
    let with_ssh = Access { ssh: Some(true), ..Access::NEW };
    for (change, text) in [
        (NewMachine { access: with_ssh, ..new.clone() }, "OpenSSH"),
        (NewMachine { cores: 1, ..new.clone() }, "Cores"),
        (NewMachine { ram_gib: 3, ..new.clone() }, "RAM"),
        (NewMachine { disk_gib: MIN_WINDOWS_DISK_GIB - 1, ..new.clone() }, "disk"),
        (NewMachine { name: " ".into(), ..new.clone() }, "name"),
        (NewMachine { iso: scratch.path("gone.iso").display().to_string(), ..new.clone() }, "ISO"),
    ] {
        let before = sorted_names(&context.paths.machines);
        assert!(create(&context, &change).unwrap_err().0.contains(text));
        assert_eq!(sorted_names(&context.paths.machines), before, "a refused machine leaves nothing");
    }
}

#[test]
fn ubuntu_installs_with_no_firmware_file_and_no_windows_driver() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let iso = scratch.write("server.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "Ubuntu".into(),
        iso,
        kind: Kind::Linux,
        windows_disc: false,
        cores: 8,
        ram_gib: 8,
        disk_gib: 2,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    };
    let made = create(&context, &new).unwrap();
    assert!(made.installing && !made.tpm && made.vars.is_empty() && !made.nvme);
    assert!(made.owns_files(&context));
}

#[test]
fn windows_needs_the_drivers_files() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.install_room = Some(0);
    let iso = scratch.write("win.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "Win".into(),
        iso,
        kind: Kind::Windows,
        windows_disc: true,
        cores: 2,
        ram_gib: 4,
        disk_gib: 64,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    };
    assert_eq!(create(&context, &new).unwrap_err().0, NO_DRIVER_FILES);
}

#[test]
fn a_windows_machine_made_on_the_second_nvidia_card_keeps_it_and_its_memory() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.install_room = Some(0);
    context.card_memories = || "00000000:01:00.0, 16376\n00000000:02:00.0, 6144\n".to_owned();
    std::fs::create_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let card = serde_json::json!({"card": {"device": 0x2704, "pci": "0000:01:00.0"}});
    crate::settings::write_setup(&context, card.as_object().cloned().unwrap()).unwrap();
    let iso = scratch.write("win.iso", "disc").display().to_string();
    let new = NewMachine {
        name: "Win".into(),
        iso,
        kind: Kind::Windows,
        windows_disc: true,
        cores: 2,
        ram_gib: 4,
        disk_gib: 64,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: Some("0000:02:00.0".into()),
        disk_place: String::new(),
        gpu_maker: Some(GpuMaker::Nvidia),
        access: Access::NEW,
    };
    let made = create(&context, &new).unwrap();
    let read = crate::machine::load(&context, &made.id).unwrap();
    assert_eq!((read.amd_gpu.as_str(), read.windows_maker()), ("0000:02:00.0", Some(GpuMaker::Nvidia)));
    let setup = crate::settings::read_setup(&context);
    assert_eq!(setup[crate::settings::CARD_MEMORIES_FIELD]["0000:02:00.0"], 6144, "learnt for the cap");
    assert_eq!(crate::settings::max_vram_gib_for(&context, &read), 4);
    let on_setups =
        create(&context, &NewMachine { name: "Old".into(), amd_gpu: Some(String::new()), ..new }).unwrap();
    assert_eq!((on_setups.amd_gpu.as_str(), on_setups.gpu_maker), ("", None), "written as before");
}

#[test]
fn a_disk_that_cannot_be_made_says_why() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { kind: Kind::Plain, ..Machine::new("x", "x", "/nowhere/d", "/nowhere/v") };
    assert!(make_disk(&context, &machine, 1).unwrap_err().0.contains("could not be made"));
}

#[test]
fn an_imported_disk_is_never_deleted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let imported = import(&scratch, &context);
    let disk = fs::metadata(&imported.disk).unwrap().ino();
    assert!(!imported.owns_files(&context));
    assert!(delete(&context, &imported).unwrap_err().0.contains("only its entry"));
    remove_entry(&context, &imported).unwrap();
    assert!(!imported.folder(&context).exists());
    assert_eq!(fs::metadata(&imported.disk).unwrap().ino(), disk);
    assert_eq!(import_existing(&context).unwrap(), None, "a removed entry does not come back by itself");
}

#[test]
fn a_disk_in_the_folder_only_through_a_link_is_not_the_machines() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let outside = scratch.write("outside.qcow2", "user data");
    let folder = context.paths.machines.join("linked");
    let disk = folder.join("disk.qcow2");
    let linked = Machine::new("linked", "Linked", &disk.to_string_lossy(), &outside.to_string_lossy());
    linked.save(&context).unwrap();
    symlink(&outside, &disk).unwrap();
    assert!(!linked.owns_files(&context));
    assert!(delete(&context, &linked).unwrap_err().0.contains("only its entry"));
    remove_entry(&context, &linked).unwrap();
    assert!(disk.is_symlink(), "what it does not own stays");
}

#[test]
fn a_folder_that_is_a_link_is_left_alone() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    fs::create_dir_all(&context.paths.machines).unwrap();
    let outside = scratch.path("outside");
    fs::create_dir_all(&outside).unwrap();
    let folder = context.paths.machines.join("moved");
    symlink(&outside, &folder).unwrap();
    let (disk, firmware) = (folder.join("disk.qcow2"), folder.join("vars.fd"));
    fs::write(&disk, "data").unwrap();
    fs::write(&firmware, "data").unwrap();
    let moved = Machine::new("moved", "Moved", &disk.to_string_lossy(), &firmware.to_string_lossy());
    assert!(delete(&context, &moved).unwrap_err().0.contains("left alone"));
    assert_eq!(sorted_names(&outside), ["disk.qcow2", "vars.fd"]);
}

#[test]
fn deleting_a_machine_takes_its_launcher_entries_and_no_other_machines() {
    use crate::app_windows::launcher::{self, Program};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let made = create(&context, &plain(&scratch, "Gone", None)).unwrap();
    let kept = create(&context, &plain(&scratch, "Kept", None)).unwrap();
    let program = Program {
        name: "Notepad".into(),
        exe: "notepad.exe".into(),
        launch: crate::app_windows::Launch::Path { path: "notepad.exe".into(), args: String::new() },
        icon: None,
    };
    launcher::add(&context, &made, &program).unwrap();
    launcher::add(&context, &kept, &program).unwrap();
    delete(&context, &made).unwrap();
    assert!(launcher::list_all(&context, &made).is_empty());
    assert_eq!(launcher::list_all(&context, &kept).len(), 1);
}

#[test]
fn a_running_machine_keeps_its_files() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let made = create(&context, &plain(&scratch, "Busy", None)).unwrap();
    run(&context, &made);
    assert!(delete(&context, &made).unwrap_err().0.contains("Shut the VM down"));
    assert!(remove_entry(&context, &made).unwrap_err().0.contains("Shut the VM down"));
    assert!(Path::new(&made.disk).exists(), "a refused delete takes nothing");
    fs::remove_dir_all(context.processes.join("60")).unwrap();
    fs::create_dir_all(kept_logs::kept_folder(&context, &made.id)).unwrap();
    delete(&context, &made).unwrap();
    assert!(!made.folder(&context).exists());
    assert!(!kept_logs::kept_folder(&context, &made.id).exists(), "its kept logs go with it");
}

#[test]
fn a_disk_on_another_drive_gets_a_folder_there_and_goes_with_the_machine() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let other = scratch.path("other-drive");
    fs::create_dir_all(&other).unwrap();
    let elsewhere = NewMachine { disk_place: other.display().to_string(), ..plain(&scratch, "Far", None) };
    let made = create(&context, &elsewhere).unwrap();
    assert_eq!(Path::new(&made.disk), other.join("far/disk.qcow2"));
    assert!(Path::new(&made.disk).exists() && Path::new(&made.vars).starts_with(made.folder(&context)));
    assert!(made.owns_files(&context));
    assert_eq!(load(&context, "far").unwrap(), made);
    let again = create(&context, &NewMachine { name: "Far 2".into(), ..elsewhere.clone() }).unwrap();
    fs::write(other.join("far-2/notes.txt"), "the user's").unwrap();
    delete(&context, &made).unwrap();
    assert!(!other.join("far").exists() && !made.folder(&context).exists());
    delete(&context, &again).unwrap();
    assert!(!Path::new(&again.disk).exists());
    assert!(other.join("far-2/notes.txt").exists(), "what the user put beside the disk stays");
}

#[test]
fn a_machine_whose_other_drive_is_gone_can_be_forgotten_whole() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let other = scratch.path("other-drive");
    fs::create_dir_all(&other).unwrap();
    let elsewhere = NewMachine { disk_place: other.display().to_string(), ..plain(&scratch, "Far", None) };
    let made = create(&context, &elsewhere).unwrap();
    fs::remove_dir_all(&other).unwrap();
    assert!(!made.owns_files(&context));
    assert!(delete(&context, &made).unwrap_err().0.contains("only its entry"));
    remove_entry(&context, &made).unwrap();
    assert!(!made.folder(&context).exists(), "nothing is left to block the name");
    assert!(load_all(&context).1.is_empty());
}

#[test]
fn a_machine_whose_other_drive_is_gone_keeps_its_folder_while_a_vm_has_a_raw_disk_in_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let other = scratch.path("other-drive");
    fs::create_dir_all(&other).unwrap();
    let elsewhere = NewMachine { disk_place: other.display().to_string(), ..plain(&scratch, "Far", None) };
    let made = create(&context, &elsewhere).unwrap();
    let folder = made.folder(&context);
    let extra = folder.join("data.raw");
    fs::write(&extra, vec![0x33; 1 << 16]).unwrap();
    let made = Machine {
        disk: other.join("far/disk.raw").display().to_string(),
        extra_disks: vec![crate::machine::ExtraDisk::attached(extra.display().to_string())],
        vmm_backend: crate::vmm_backend::VmmBackend::Native,
        ..made
    };
    made.save(&context).unwrap();
    fs::remove_dir_all(&other).unwrap();
    let before = sorted_names(&folder);
    let vm = crate::disk_image::hold::tests::RawDiskUser::of(&extra);
    assert_eq!(remove_entry(&context, &made).unwrap_err().0, crate::duplicate::DISK_IN_USE);
    assert_eq!(sorted_names(&folder), before);
    drop(vm);
    assert!(will_stay_text(&context, &made, false).contains("data.raw"));
    remove_entry(&context, &made).unwrap();
    assert!(fs::read(&extra).unwrap() == [0x33; 1 << 16], "it stays, as was said");
    assert!(left_behind(&context, &made).unwrap().contains("data.raw"));
    assert!(!folder.join("machine.json").exists());
}

#[test]
fn a_disk_place_that_is_taken_or_no_folder_is_refused() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let other = scratch.path("other-drive");
    fs::create_dir_all(other.join("far")).unwrap();
    let taken = NewMachine { disk_place: other.display().to_string(), ..plain(&scratch, "Far", None) };
    assert!(create(&context, &taken).unwrap_err().0.contains("is already there"));
    let missing = NewMachine { disk_place: scratch.path("nowhere").display().to_string(), ..taken };
    assert!(create(&context, &missing).unwrap_err().0.contains("is not a folder"));
    let relative = NewMachine { disk_place: "big".into(), ..missing };
    assert!(create(&context, &relative).unwrap_err().0.contains("full path"));
    assert!(sorted_names(&context.paths.machines).is_empty(), "a refusal makes nothing");
}

#[test]
fn eject_reaches_a_running_vm_and_a_refusal_changes_nothing() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let monitor = Arc::new(RecordingMonitor::answering(Some(json!({"return": {}}))));
    context.monitor = monitor.clone();
    let iso = plain(&scratch, "Eject", None).iso.clone();
    let mut machine = create(&context, &plain(&scratch, "Eject", None)).unwrap();
    eject(&context, &mut machine).unwrap();
    assert!(monitor.asked().is_empty(), "with the VM off, this is only the setting");
    assert_eq!(load(&context, &machine.id).unwrap().iso, "");
    machine.iso = iso.clone();
    run(&context, &machine);
    eject(&context, &mut machine).unwrap();
    assert_eq!(monitor.asked()[0].name, "eject");
    machine.iso = iso.clone();
    machine.save(&context).unwrap();
    monitor.set_answer(Some(json!({"error": {"desc": "locked"}})));
    assert!(eject(&context, &mut machine).unwrap_err().0.contains("would not eject"));
    assert_eq!(load(&context, &machine.id).unwrap().iso, iso, "a failed eject changes nothing");
}

#[test]
fn a_macs_installer_is_taken_out_as_a_setting_and_its_copy_goes() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let monitor = Arc::new(RecordingMonitor::answering(Some(json!({"return": {}}))));
    context.monitor = monitor.clone();
    let mut mac = create(&context, &plain(&scratch, "Mac", None)).unwrap();
    let installer = mac.folder(&context).join("installer.img");
    fs::write(&installer, "apple's").unwrap();
    mac.opencore = mac.folder(&context).join("opencore.qcow2").to_string_lossy().into_owned();
    mac.iso = installer.to_string_lossy().into_owned();
    run(&context, &mac);
    eject(&context, &mut mac).unwrap();
    assert!(monitor.asked().is_empty(), "a disk can't leave a running VM");
    assert_eq!(load(&context, &mac.id).unwrap().iso, "");
    assert!(!installer.exists());
}

#[test]
fn a_thumbnail_is_for_this_user_only() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let imported = import(&scratch, &context);
    save_thumbnail(&context, &imported, b"png one").unwrap();
    save_thumbnail(&context, &imported, b"png two").unwrap();
    let path = imported.thumbnail(&context);
    assert_eq!(fs::read(&path).unwrap(), b"png two");
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert!(!with_suffix(&path, ".new").exists());
    remove_entry(&context, &imported).unwrap();
    assert!(!imported.folder(&context).exists(), "it goes with the entry");
}

fn a_recipe(guest: &str) -> crate::recipe::Chosen {
    let text =
        format!("name = \"R\"\ndescription = \"D.\"\nguest = \"{guest}\"\n[steps]\npackages = [\"git\"]\n");
    crate::recipe::Chosen {
        source: crate::recipe::Source::App,
        file: String::new(),
        recipe: crate::recipe::Recipe::parse(&text).unwrap(),
    }
}

#[test]
fn a_machine_made_for_a_recipe_keeps_it_and_one_made_for_none_has_no_file() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let new = NewMachine { kind: Kind::Linux, ..plain(&scratch, "Ub", None) };
    let none = create(&context, &new).unwrap();
    assert!(crate::recipe::read_chosen(&context, &none).is_none());
    assert!(!none.folder(&context).join("recipe.json").exists());
    let extras = Extras { vram_gib: 0, recipe: Some(a_recipe("ubuntu")), ..Extras::default() };
    let made = create_with(&context, &NewMachine { name: "Ub2".into(), ..new }, &extras).unwrap();
    assert_eq!(crate::recipe::read_chosen(&context, &made), extras.recipe);
}

#[test]
fn a_recipe_for_another_kind_makes_nothing() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let extras = Extras { vram_gib: 0, recipe: Some(a_recipe("windows")), ..Extras::default() };
    let said = create_with(&context, &plain(&scratch, "Plain", None), &extras).unwrap_err().0;
    assert!(said.contains("is for Windows"), "{said}");
    assert!(load_all(&context).0.is_empty(), "no machine was left behind");
}

#[test]
fn a_cap_a_recipe_asks_is_held_to_the_cards_limit() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.install_room = Some(0);
    fs::create_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let new = NewMachine {
        kind: Kind::Windows,
        windows_disc: true,
        cores: 2,
        ram_gib: 4,
        disk_gib: 64,
        ..plain(&scratch, "Win", Some(&scratch.write("win.iso", "disc").display().to_string()))
    };
    let said = create_with(&context, &new, &Extras { vram_gib: 999, ..Extras::default() }).unwrap_err().0;
    assert!(said.contains("video memory cap"), "{said}");
    let made = create_with(&context, &new, &Extras::default()).unwrap();
    assert_eq!(made.vram_gib, 0);
}

#[test]
fn only_windows_is_made_lean_and_the_machine_keeps_the_choice() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.install_room = Some(0);
    fs::create_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let lean = Extras { lean: true, ..Extras::default() };
    let said = create_with(&context, &plain(&scratch, "Plain", None), &lean).unwrap_err().0;
    assert!(said.contains("Only a Windows machine"), "{said}");
    let new = NewMachine {
        kind: Kind::Windows,
        windows_disc: true,
        cores: 2,
        ram_gib: 4,
        disk_gib: 64,
        ..plain(&scratch, "Win", Some(&scratch.write("win.iso", "disc").display().to_string()))
    };
    let made = create_with(&context, &new, &lean).unwrap();
    assert!(crate::lean::is_lean(&context, &made));
    let usual =
        create_with(&context, &NewMachine { name: "Win2".into(), ..new }, &Extras::default()).unwrap();
    assert!(!usual.folder(&context).join(crate::lean::LEAN_FILE).exists());
}

/// Its setup needs QEMU, and so does the first start after it.
#[test]
fn windows_for_the_native_backend_is_made_on_qemu_and_keeps_the_choice() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.install_room = Some(0);
    fs::create_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let extras = Extras { backend: Some(VmmBackend::Native), ..Extras::default() };
    let new = NewMachine {
        kind: Kind::Windows,
        windows_disc: true,
        cores: 2,
        ram_gib: 4,
        disk_gib: 64,
        ..plain(&scratch, "Win", None)
    };
    let refused = create_with(&context, &new, &extras).unwrap_err().0;
    assert!(refused.contains("guesthouse-vmm was not found"), "{refused}");
    assert!(sorted_names(&context.paths.machines).is_empty(), "a refusal makes nothing");
    crate::testing::with_native_backend(&scratch, &context);
    let made = create_with(&context, &new, &extras).unwrap();
    assert_eq!(load(&context, "win").unwrap(), made);
    assert!(is_made_for_native(&context, &made) && made.disk.ends_with("/disk.qcow2"));
    assert_eq!(made.vmm_backend, VmmBackend::Qemu);
    crate::native_limits::check_install(&context, &made).unwrap();
    let new = NewMachine { name: "Usual".into(), ..new };
    let usual = create_with(&context, &new, &Extras::default()).unwrap();
    assert!(!is_made_for_native(&context, &usual));
    let more = |name: &String| !usual.folder(&context).join(name).exists();
    let of_its_own: Vec<_> = sorted_names(&made.folder(&context)).into_iter().filter(more).collect();
    assert_eq!(of_its_own, ["made-for-native", "virtio-disk-refused"], "the choice, and its disk's place");
}

#[test]
fn ubuntu_is_not_made_on_the_native_backend() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.pci_devices = scratch.path("pci");
    crate::testing::with_native_backend(&scratch, &context);
    scratch.write("firmware/code.fd", "firmware");
    let extras = Extras { backend: Some(VmmBackend::Native), ..Extras::default() };
    let new = |name: &str| NewMachine { kind: Kind::Linux, ..plain(&scratch, name, None) };
    let expected = crate::native_limits::NO_UBUNTU.to_owned();
    assert_eq!(crate::native_limits::new_ubuntu_problem(&context), Some(expected.clone()));
    assert_eq!(create_with(&context, &new("Before"), &extras).unwrap_err().0, expected);
    let card = "0000:01:00.0";
    crate::setup::cards::stand_in::fake_pci(&scratch, card, 0x2B85, "0x10de", "0x030000");
    crate::linux::card::stand_in::fake_listed_card(&scratch, card, 0, 128);
    assert_eq!(create_with(&context, &new("After"), &extras).unwrap_err().0, expected);
    assert_eq!(crate::native_limits::new_ubuntu_problem(&context), Some(expected));
    assert!(sorted_names(&context.paths.machines).is_empty(), "a refusal makes nothing");
    create_with(&context, &new("After"), &Extras::default()).unwrap();
}

/// What the native backend takes: a raw disk that is all holes, and raw firmware settings whatever the
/// distribution's are.
#[test]
fn a_machine_for_the_native_backend_has_a_raw_disk_and_raw_firmware_settings() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let extras = Extras { backend: Some(VmmBackend::Native), ..Extras::default() };
    let new = NewMachine { windows_disc: true, ..plain(&scratch, "Raw", None) };
    let refused = create_with(&context, &new, &extras).unwrap_err().0;
    assert!(refused.contains("guesthouse-vmm was not found"), "{refused}");
    assert!(sorted_names(&context.paths.machines).is_empty(), "a refusal makes nothing");
    crate::testing::with_native_backend(&scratch, &context);
    let ubuntu = NewMachine { kind: Kind::Linux, windows_disc: false, ..new.clone() };
    let refused = create_with(&context, &ubuntu, &extras).unwrap_err().0;
    assert_eq!(refused, crate::native_limits::NO_UBUNTU);
    assert!(sorted_names(&context.paths.machines).is_empty(), "a refusal makes nothing");
    let raw = scratch.write("firmware/keys.fd", vec![7; 1 << 16]);
    let template = scratch.path("firmware/keys.qcow2");
    let made = std::process::Command::new("qemu-img")
        .args(["convert", "-f", "raw", "-O", "qcow2"])
        .args([&raw, &template])
        .status();
    assert!(made.unwrap().success());
    fs::set_permissions(&template, fs::Permissions::from_mode(0o444)).unwrap();
    context.paths.firmware.vars_secure = template;
    let machine = create_with(&context, &new, &extras).unwrap();
    assert_eq!(load(&context, "raw").unwrap(), machine);
    assert_eq!(machine.vmm_backend, VmmBackend::Native);
    assert!(machine.disk.ends_with("/raw/disk.raw") && machine.owns_files(&context));
    assert_eq!(fs::metadata(&machine.disk).unwrap().len(), 2 << 30);
    assert_eq!(fs::metadata(&machine.disk).unwrap().blocks(), 0);
    assert_eq!(fs::read(&machine.vars).unwrap(), fs::read(&raw).unwrap());
    fs::write(&machine.vars, "the guest's own").unwrap();
    // Made anew, as an install does, in one step and not while a VM has it.
    fs::write(&machine.disk, "all the user has").unwrap();
    let vm = crate::disk_image::hold::tests::RawDiskUser::of(Path::new(&machine.disk));
    assert_eq!(make_disk(&context, &machine, 1).unwrap_err().0, DISK_IN_USE);
    assert_eq!(fs::read(&machine.disk).unwrap(), b"all the user has");
    assert_eq!(fs::read(&machine.vars).unwrap(), b"the guest's own");
    drop(vm);
    make_disk(&context, &machine, 1).unwrap();
    assert_eq!(fs::metadata(&machine.disk).unwrap().len(), 1 << 30);
    assert_eq!(fs::read(&machine.vars).unwrap(), fs::read(&raw).unwrap());
    let left = sorted_names(&machine.folder(&context));
    assert_eq!(left, ["disk.raw", "machine.json", "vars.fd"]);
}
