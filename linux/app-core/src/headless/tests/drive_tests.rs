use super::*;
use crate::host_drives::system_drive::tests::{DRIVE, TABLE, chosen, pc_with_windows};
use crate::machine::{SystemDrive, load};
use crate::settings::driver_folder;
use crate::setup::inf::stand_in::FAKE_INF;
use std::path::Path;

fn refused(context: &Context, words: &str) -> String {
    match said(context, words).1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{words:?} gave {other:?}"),
    }
}

/// A PC with a Windows on a drive of its own, and a machine called Win with an image.
fn pc(scratch: &Scratch) -> (Context, Machine) {
    let context = pc_with_windows(scratch);
    fs::create_dir_all(driver_folder(&context)).unwrap();
    fs::write(driver_folder(&context).join("nv_dispi.inf"), FAKE_INF).unwrap();
    let machine = make(&context, "win", "Win", Kind::Windows);
    (context, machine)
}

/// The same with the machine on the drive.
fn on_the_drive(scratch: &Scratch) -> (Context, Machine) {
    let (context, machine) = pc(scratch);
    assert_eq!(said(&context, &format!("set win system-drive {DRIVE}")).1, Ok(()));
    let machine = load(&context, &machine.id).unwrap();
    (context, machine)
}

#[test]
fn a_drive_is_set_by_its_name_or_a_path_and_what_to_do_first_is_said_with_the_token() {
    let node = |scratch: &Scratch| scratch.path("dev/nvme7n1").display().to_string();
    let by_id = |scratch: &Scratch| scratch.path(&format!("drive-ids/{DRIVE}")).display().to_string();
    for given in [&|_: &Scratch| DRIVE.to_owned(), &node, &by_id] as [&dyn Fn(&Scratch) -> String; 3] {
        let scratch = Scratch::new();
        let (context, _) = pc(&scratch);
        let (out, result) = said(&context, &format!("set win system-drive {}", given(&scratch)));
        assert_eq!(result, Ok(()));
        let machine = load(&context, "win").unwrap();
        assert_eq!(machine.system_drive, chosen());
        let file = machine.token_file(&context);
        assert!(file.starts_with(machine.folder(&context).join("system-drive").join(TABLE)), "its own token");
        let token = fs::read_to_string(&file).unwrap();
        for wanted in [
            DRIVE,
            "powercfg /hibernate off as administrator",
            "BitLocker is on, have its recovery key at hand",
            "Or suspend BitLocker",
            "Install NVIDIA's driver 617.42, which this machine uses",
            "Install Guesthouse Tools with the setup of this version",
            r"C:\ProgramData\Guesthouse\token.txt",
            "with Shut down",
            &format!("The token is {}", token.trim()),
            &format!("keeps it in {}", file.display()),
        ] {
            assert!(out.contains(wanted), "{wanted:?} in {out}");
        }
    }
}

#[test]
fn none_goes_back_to_the_image_which_was_left_as_it_was() {
    let scratch = Scratch::new();
    let (context, before) = pc(&scratch);
    said(&context, &format!("set win system-drive {DRIVE}")).1.unwrap();
    let (out, result) = said(&context, "set win system-drive none");
    assert_eq!(
        (out.as_str(), result),
        ("Win starts from its disk image, which is as it was left.\n", Ok(()))
    );
    assert_eq!(load(&context, "win").unwrap(), before);
}

#[test]
fn a_drive_is_only_set_on_a_windows_machine_that_is_off_and_installed() {
    let scratch = Scratch::new();
    let (context, machine) = pc(&scratch);
    make(&context, "work", "Work", Kind::Plain);
    assert!(
        refused(&context, &format!("set work system-drive {DRIVE}")).contains("only for a Windows machine")
    );
    let missing = refused(&context, "set win system-drive nvme-Not_Here");
    assert!(missing.contains("nvme-Not_Here"), "{missing}");
    let mut fresh = make(&context, "fresh", "Fresh", Kind::Windows);
    fresh.installing = true;
    fresh.save(&context).unwrap();
    let why = refused(&context, &format!("set fresh system-drive {DRIVE}"));
    assert!(why.contains("Finish the install first"), "{why}");
    running(&context, &machine, 40);
    for value in [DRIVE, "none"] {
        assert_eq!(refused(&context, &format!("set win system-drive {value}")), "Shut the VM down first.");
    }
    assert_eq!(load(&context, "win").unwrap(), machine, "a refusal changes nothing");
}

#[test]
fn show_names_the_drive_and_what_stands_against_a_start_from_it() {
    let scratch = Scratch::new();
    let (context, _) = pc(&scratch);
    assert!(!said(&context, "show win").0.contains("system-drive"), "nothing new for an image");
    said(&context, &format!("set win system-drive {DRIVE}")).1.unwrap();
    let (out, result) = said(&context, "show win");
    assert_eq!(result, Ok(()));
    assert!(out.contains(&format!("system-drive {DRIVE}\n")), "{out}");
    assert!(out.contains("Nothing seen from here stands against a start from it."), "{out}");
    for setting in [
        "start-snapshots",
        "auto-snapshot",
        "window-speed",
        "dlss",
        "vendor-id",
        "remote-desktop",
        "ssh",
        "remote-view",
        "app-windows",
        "lean",
        "defender",
    ] {
        let line =
            out.lines().find(|line| line.starts_with(setting)).unwrap_or_else(|| panic!("{setting}: {out}"));
        assert!(line.ends_with("not used, as it starts from a drive"), "{line}");
    }

    scratch.write("mountinfo", "22 1 259:72 / /mnt/win rw - ntfs3 /dev/nvme7n1p2 rw\n");
    let (out, _) = said(&context, "show win");
    assert!(out.contains("It can't start from it now: The drive nvme-Lab_SSD_1 is"), "{out}");
}

/// Set by 0.20 to 0.22, with no note of which partition table the drive has.
#[test]
fn an_earlier_versions_setting_stays_and_asks_for_the_drive_once_more() {
    let scratch = Scratch::new();
    let (context, machine) = pc(&scratch);
    let earlier = Machine { system_drive: Some(SystemDrive::new(DRIVE, "")), ..machine };
    earlier.save(&context).unwrap();
    let (out, _) = said(&context, "show win");
    let again = format!("guesthouse-vm set win system-drive {DRIVE}");
    assert!(out.contains(&again), "{out}");
    assert_eq!(load(&context, "win").unwrap(), earlier, "a look changes nothing");
    assert!(refused(&context, "set win ssh on").contains("starts from a drive"));
    assert_eq!(said(&context, &format!("set win system-drive {DRIVE}")).1, Ok(()));
    assert_eq!(load(&context, "win").unwrap().system_drive, chosen());
}

/// Each command and setting that is about the image, or that a start would put in Windows.
#[test]
fn what_such_a_machine_does_not_have_is_refused_in_words_and_changes_nothing() {
    let scratch = Scratch::new();
    let (context, machine) = on_the_drive(&scratch);
    let to = scratch.path("win.guesthouse").display().to_string();
    let export = format!("export win {to}");
    let folder = machine.folder(&context);
    let files = || {
        let mut names: Vec<String> = crate::machine::sorted_names(&folder);
        names.sort();
        names
    };
    let before = files();
    for (words, what) in [
        ("take-snapshot win Before", "Its snapshots can't be used or changed"),
        ("go-back win --yes", "Its snapshots can't be used or changed"),
        ("go-back win 1 --yes", "Its snapshots can't be used or changed"),
        ("delete-snapshot win 1 --yes", "Its snapshots can't be used or changed"),
        ("refresh-clean win", "Its snapshots can't be used or changed"),
        ("duplicate win", "It can't be duplicated"),
        ("duplicate win --throwaway", "It can't be duplicated"),
        (export.as_str(), "It can't be exported"),
        ("install win", "Windows can't be installed again"),
        ("recipe win", "A recipe can't be run in Windows"),
        ("lean win", "Windows can't be made lean"),
        ("scan-all win", "What Defender scans can't be changed"),
        ("set win window-speed off", "window-speed can't be changed"),
        ("set win dlss off", "dlss can't be changed"),
        ("set win remote-desktop on", "remote-desktop can't be changed"),
        ("set win ssh on", "ssh can't be changed"),
        ("set win vendor-id retry", "vendor-id can't be changed"),
        ("set win remote-view on", "remote-view can't be changed"),
        ("set win app-windows on", "app-windows can't be changed"),
        ("set win auto-snapshot on", "auto-snapshot can't be changed"),
        ("set win start-snapshots 2", "start-snapshots can't be changed"),
        ("set win virtio-disk off", "virtio-disk can't be changed"),
        ("set win throwaway on", "throwaway can't be changed"),
        ("set win backing-files none", "backing-files can't be changed"),
    ] {
        let why = refused(&context, words);
        assert!(why.starts_with(what), "{words}: {why}");
        assert!(why.ends_with("Set it back to its image first."), "{words}: {why}");
    }
    let command = refused(&context, "command win");
    assert!(command.contains("starts from a drive") && command.contains("system-drive none"), "{command}");
    assert_eq!(load(&context, "win").unwrap(), machine);
    assert_eq!(files(), before, "no record or choice of the image's changed");
    assert!(!Path::new(&to).exists());

    // What isn't about Windows' own settings stays the user's to change.
    for words in ["set win cores 2", "set win share none", "set win sound off", "set win allow-mcp on"] {
        assert_eq!(said(&context, words).1, Ok(()), "{words}");
    }
    // With its image it has all of it again.
    assert_eq!(said(&context, "set win system-drive none").1, Ok(()));
    assert_eq!(said(&context, "set win window-speed off").1, Ok(()));
}

/// The app's own calls, which its pages make without the words above.
#[test]
fn the_calls_behind_the_commands_refuse_it_too() {
    let scratch = Scratch::new();
    let (context, machine) = on_the_drive(&scratch);
    let mut same = machine.clone();
    let slot = crate::slots::first();
    let whys = [
        crate::throwaway::set_throwaway(&context, &mut same, true).unwrap_err(),
        crate::remote_view::share(&context, &machine, true, false, None).unwrap_err(),
        crate::app_windows::set_on(&context, &machine, true).unwrap_err(),
        crate::remote_access::choose(&context, &machine, crate::remote_access::Service::Ssh, true)
            .unwrap_err(),
        crate::agent::start_guest_files(&context, &machine, Some(slot)).unwrap_err(),
    ];
    for why in whys {
        assert!(why.0.contains("as this machine starts from a drive of this PC"), "{why}");
    }
    assert!(
        !crate::remote_view::allowed(&context, &machine) && !crate::app_windows::is_on(&context, &machine)
    );
    assert_eq!(load(&context, "win").unwrap(), machine);
}
