use super::*;
use crate::host_drives::OtherMachines;
use crate::host_drives::tests::{fake_disk, fake_partitions, name_it};
use crate::host_drives::{add_drive, drive_note, drive_problems, why_not_offered};
use crate::machine::Kind;
use crate::testing::{Scratch, scratch_context};
use std::os::unix::fs::{PermissionsExt, symlink};

pub(crate) const DRIVE: &str = "nvme-Lab_SSD_1";
pub(crate) const TABLE: &str = "c4a1d5f2-0b7e-4c36-9b52-6a0f8d1e2c33";
const DISK: &str = "nvme7n1";

fn sectors_of(scratch: &Scratch, disk: &str, logical: &str, physical: &str) {
    scratch.write(&format!("block/{disk}/queue/logical_block_size"), logical);
    scratch.write(&format!("block/{disk}/queue/physical_block_size"), physical);
}

/// A PC with one NVMe drive that has a Windows on it and that nothing uses.
pub(crate) fn pc_with_windows(scratch: &Scratch) -> Context {
    fake_disk(scratch, DISK, "259:70", 2_000_000, "Lab SSD");
    sectors_of(scratch, DISK, "512\n", "4096\n");
    fake_partitions(scratch, DISK, &[("259:71", 1_000), ("259:72", 1_900_000)]);
    name_it(scratch, DRIVE, DISK);
    name_it(scratch, "nvme-eui.0025385b21404f1a", DISK);
    name_it(scratch, &format!("{DRIVE}-part2"), "nvme7n1p2");
    scratch.write(
        "udev/b259:70",
        format!("E:ID_SERIAL=Lab_SSD_1\nE:ID_PART_TABLE_TYPE=gpt\nE:ID_PART_TABLE_UUID={TABLE}\n"),
    );
    scratch.write("udev/b259:71", format!("E:ID_FS_TYPE=vfat\nE:ID_PART_ENTRY_TYPE={EFI_PARTITION}\n"));
    scratch.write("udev/b259:72", "E:ID_FS_TYPE=ntfs\n");
    scratch_context(scratch)
}

fn machine(id: &str) -> Machine {
    Machine::new(id, id, &format!("/{id}.qcow2"), "/v")
}

pub(crate) fn chosen() -> Option<SystemDrive> {
    Some(SystemDrive::new(DRIVE, TABLE))
}

fn refusal(context: &Context, given: &str) -> String {
    choose(context, &machine("win"), given).unwrap_err().0
}

/// What a start says first of a machine that is already on the drive.
fn at_start(context: &Context) -> String {
    let machine = Machine { system_drive: chosen(), ..machine("win") };
    system_drive_problems(context, &machine).into_iter().next().unwrap_or_default()
}

/// Both when it's chosen and at a start.
fn refused_with(context: &Context, text: &str) {
    for said in [refusal(context, DRIVE), at_start(context)] {
        assert!(said.contains(text), "{said}");
    }
}

#[test]
fn a_drive_is_kept_by_the_name_that_stays_with_it_whatever_leads_to_it() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    let node = scratch.path("dev/nvme7n1").display().to_string();
    let by_id = scratch.path(&format!("drive-ids/{DRIVE}")).display().to_string();
    for given in [DRIVE, "nvme-eui.0025385b21404f1a", &node, &by_id, &format!(" {node} ")] {
        assert_eq!(choose(&context, &machine("win"), given).map(Some), Ok(chosen()), "{given}");
    }
    assert_eq!(at_start(&context), "");
}

#[test]
fn another_makers_card_starts_no_drive() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    for maker in [GpuMaker::Amd, GpuMaker::Intel] {
        let mut machine = machine("win");
        machine.use_windows_card(maker, "0000:03:00.0");
        assert_eq!(choose(&context, &machine, DRIVE), Err(Failure::new(FOR_NVIDIA)));
        machine.system_drive = chosen();
        assert_eq!(system_drive_problems(&context, &machine), [FOR_NVIDIA]);
    }
}

/// What 0.20 to 0.22 left: the name alone, and the name with some partitions of the drive, which must
/// never give the guest the rest of it.
#[test]
fn an_earlier_versions_drive_starts_only_once_it_is_chosen_again() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    let nameless = SystemDrive::new(DRIVE, "");
    let some = SystemDrive { partitions: vec!["aaaa-1".into()], ..SystemDrive::new(DRIVE, TABLE) };
    for (theirs, text) in [(nameless, "set win system-drive nvme-Lab_SSD_1"), (some, "some partitions")] {
        let machine = Machine { system_drive: Some(theirs), ..machine("win") };
        let found = system_drive_problems(&context, &machine);
        assert!(found.len() == 1 && found[0].contains(text), "{found:?}");
        let planned = StartDrive::read(&context, machine.system_drive.as_ref().unwrap());
        assert_eq!(super::super::system_open::open(&context, &machine, &planned).unwrap_err().0, found[0]);
        assert_eq!(choose(&context, &machine, DRIVE).map(Some), Ok(chosen()));
    }
}

#[test]
fn partitions_volumes_other_files_and_what_is_not_there_are_not_drives() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    let part = scratch.path("dev/nvme7n1p2").display().to_string();
    for given in [&part, &format!("{DRIVE}-part2")] {
        assert!(refusal(&context, given).contains("is a partition. A machine starts from a whole drive"));
    }
    // A file that only has the drive's name.
    let file = scratch.write("home/nvme7n1", "").display().to_string();
    assert!(refusal(&context, &file).contains("no name under /dev/disk/by-id"), "{file}");
    let other = scratch.write("home/disk.img", "").display().to_string();
    assert!(refusal(&context, &other).ends_with("is not a drive."));
    for (name, dev) in [("dm-3", "253:3"), ("md9", "9:9"), ("loop9", "7:9")] {
        fake_disk(&scratch, name, dev, 100, "");
        name_it(&scratch, &format!("id-of-{name}"), name);
        assert!(refusal(&context, &format!("id-of-{name}")).contains("made of others or of a file"));
    }
    for given in ["", "gone", "../../etc/passwd-not-here", "/dev/disk/by-id/none-such"] {
        assert!(refusal(&context, given).contains("There is no drive") || given.is_empty(), "{given}");
    }
    assert!(choose(&context, &machine("win"), "").is_err());
}

#[test]
fn a_drive_the_pc_uses_in_any_way_is_refused() {
    let uses = [
        ("mountinfo", "22 1 259:72 / /mnt/win rw - ntfs3 /dev/nvme7n1p2 rw\n", "is mounted at /mnt/win"),
        ("mountinfo", "22 1 259:71 / /boot/efi rw - vfat /dev/nvme7n1p1 rw\n", "is mounted at /boot/efi"),
        ("swaps", "Filename Type\n/dev/nvme7n1p2 partition\n", "is used for swap"),
        ("block/nvme7n1/nvme7n1p2/holders/dm-0/x", "", "is held by"),
        ("block/nvme7n1/holders/md0/x", "", "is held by md0"),
    ];
    for (file, text, said) in uses {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        scratch.write(file, text);
        refused_with(&context, said);
    }
}

#[test]
fn the_drive_the_pc_runs_from_is_named_as_that_also_under_volumes() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    scratch.write("mountinfo", "22 1 0:41 /@ / rw - btrfs /dev/nvme7n1p2 rw,subvol=/@\n");
    refused_with(&context, "This PC itself runs from the drive");
    // Root on LVM on LUKS on the drive.
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    scratch.write("mountinfo", "22 1 253:1 / / rw - ext4 /dev/mapper/vg-root rw\n");
    scratch.write("block/nvme7n1/nvme7n1p2/holders/dm-0/x", "");
    scratch.write("block/dm-0/holders/dm-1/x", "");
    scratch.write("block/dm-1/dev", "253:1\n");
    refused_with(&context, "This PC itself runs from the drive");
}

#[test]
fn a_drive_another_machine_has_is_refused_running_or_not_and_by_any_name() {
    for id in [DRIVE, "nvme-eui.0025385b21404f1a"] {
        let scratch = Scratch::new();
        let context = pc_with_windows(&scratch);
        let mut other = Machine { name: "Games".into(), ..machine("games") };
        other.system_drive = Some(SystemDrive::new(id, TABLE));
        other.save(&context).unwrap();
        refused_with(&context, "Games starts from the drive");
        other.system_drive = None;
        other.drives = vec![Drive::new(id)];
        other.save(&context).unwrap();
        refused_with(&context, "Games has the drive nvme-Lab_SSD_1 beside its disk");
    }
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    let has_it = Machine { drives: vec![Drive::new("nvme-eui.0025385b21404f1a")], ..machine("win") };
    let said = choose(&context, &has_it, DRIVE).unwrap_err().0;
    assert!(said.contains("This machine has the drive"), "{said}");
}

#[test]
fn a_drive_a_machine_starts_from_cannot_be_given_beside_a_disk() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    let win = Machine { name: "Win".into(), system_drive: chosen(), ..machine("win") };
    win.save(&context).unwrap();
    let mut other = Machine { kind: Kind::Plain, ..machine("other") };
    for id in [DRIVE, "nvme-eui.0025385b21404f1a"] {
        let said = add_drive(&context, &mut other, Drive::new(id)).unwrap_err().0;
        assert!(said.contains("Win starts from the drive"), "{said}");
        assert!(other.drives.is_empty());
        let has_it = Machine { drives: vec![Drive::new(id)], ..other.clone() };
        let found =
            drive_problems(&context, &has_it, &OtherMachines::from_running(std::slice::from_ref(&win)));
        assert!(found[0].contains("Win"), "{found:?}");
    }
    let said = add_drive(&context, &mut win.clone(), Drive::new("nvme-eui.0025385b21404f1a")).unwrap_err().0;
    assert!(said.starts_with("This machine starts from the drive"), "{said}");
    let host = host_drives(&context).remove(0);
    let others = OtherMachines::with_starters(std::slice::from_ref(&win));
    assert_eq!(why_not_offered(&host, &other, &others).as_deref(), Some("Win starts from it."));
    assert_eq!(
        why_not_offered(&host, &win, &OtherMachines::default()).as_deref(),
        Some("This machine starts from it.")
    );
    let note = drive_note(&context, &Drive::new(DRIVE), &[host], &others);
    assert_eq!(note.as_deref(), Some("Win starts from it."));
}

#[test]
fn a_drive_that_is_gone_or_another_under_the_same_name_does_not_start() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    scratch.write(
        "udev/b259:70",
        "E:ID_PART_TABLE_TYPE=gpt\nE:ID_PART_TABLE_UUID=11111111-0b7e-4c36-9b52-6a0f8d1e2c33\n",
    );
    assert!(at_start(&context).contains("is not the one this machine was set to start from"));
    fs::remove_file(scratch.path(&format!("drive-ids/{DRIVE}"))).unwrap();
    assert!(at_start(&context).contains("is missing. Plug it in again"));
}

#[test]
fn only_a_drive_windows_starts_from_by_itself_can_be_chosen() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    scratch.write("udev/b259:72", "E:ID_FS_TYPE=BitLocker\n");
    assert!(choose(&context, &machine("win"), DRIVE).is_ok(), "a locked one is Windows' too");
    scratch.write("udev/b259:72", "E:ID_FS_TYPE=ext4\n");
    assert!(refusal(&context, DRIVE).contains("There is no Windows on the drive"));
    scratch.write("udev/b259:71", "E:ID_FS_TYPE=vfat\n");
    assert!(refusal(&context, DRIVE).contains("has no EFI partition"));
    scratch.write("udev/b259:70", "E:ID_PART_TABLE_TYPE=dos\nE:ID_PART_TABLE_UUID=1a2b3c4d\n");
    assert!(refusal(&context, DRIVE).contains("no GPT partition table"));
}

#[test]
fn sectors_qemu_cannot_show_are_refused() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    sectors_of(&scratch, DISK, "4096", "16384");
    let planned = StartDrive::read(&context, &chosen().unwrap());
    assert!(planned.nvme);
    assert_eq!(planned.sectors, Some(Sectors { logical: 4096, physical: 16384 }));
    assert_eq!(at_start(&context), "", "an NVMe drive can have large sectors");
    for (logical, physical) in [("520", "520"), ("8192", "8192"), ("4096", "512"), ("512", "3000")] {
        sectors_of(&scratch, DISK, logical, physical);
        refused_with(&context, "which QEMU can't show a guest");
    }
    sectors_of(&scratch, DISK, "", "");
    refused_with(&context, "does not say how large the sectors");
    let on_sata = |logical, physical| {
        sector_problem("ata-Disk", "sdq", Some(Sectors { logical, physical })).unwrap_or_default()
    };
    assert_eq!(on_sata(512, 4096), "");
    assert!(on_sata(4096, 4096).contains("on a SATA or USB drive"));
}

#[test]
fn a_drive_that_can_only_be_read_is_refused() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    scratch.write("block/nvme7n1/ro", "1\n");
    refused_with(&context, "can only be read");
}

#[test]
fn a_drive_this_user_cannot_open_comes_with_the_one_rule_that_allows_it() {
    if rustix::process::getuid().is_root() {
        return; // Root opens anything.
    }
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    fs::set_permissions(scratch.path("dev/nvme7n1"), fs::Permissions::from_mode(0o400)).unwrap();
    refused_with(&context, "ENV{ID_SERIAL}==\"Lab_SSD_1\"");
    refused_with(&context, "One udev rule allows it");
    // A reason that access wouldn't mend is said first.
    scratch.write("mountinfo", "22 1 259:72 / /mnt/win rw - ntfs3 /dev/nvme7n1p2 rw\n");
    refused_with(&context, "is mounted at /mnt/win");
}

#[test]
fn each_drive_is_offered_with_what_stands_against_it() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    fake_disk(&scratch, "sdq", "65:0", 2_000_000, "Data");
    sectors_of(&scratch, "sdq", "512", "512");
    name_it(&scratch, "ata-Data_1", "sdq");
    let on_drive = Machine { system_drive: chosen(), ..machine("win") };
    let standings = |machine: &Machine| {
        let offered = offer(&context, machine).into_iter();
        offered.map(|(host, standing)| (host.id, standing)).collect::<std::collections::BTreeMap<_, _>>()
    };
    let offered = standings(&machine("win"));
    assert_eq!(offered[DRIVE], Standing::Fits);
    let Standing::Refused(why) = &offered["ata-Data_1"] else { panic!("no Windows is on it") };
    assert!(why.contains("no GPT partition table"), "{why}");
    assert_eq!(
        (standing(&context, &machine("win")), standing(&context, &on_drive)),
        (None, Some(Standing::Fits))
    );

    scratch.write("mountinfo", "22 1 259:72 / /mnt/win rw - ntfs3 /dev/nvme7n1p2 rw\n");
    let Standing::Refused(why) = &standings(&machine("win"))[DRIVE] else { panic!("it is mounted") };
    assert!(why.contains("is mounted at /mnt/win"), "{why}");
    assert_eq!(standing(&context, &on_drive), Some(Standing::Refused(why.clone())));
    scratch.write("mountinfo", "");

    if rustix::process::getuid().is_root() {
        return; // Root opens anything.
    }
    fs::set_permissions(scratch.path("dev/nvme7n1"), fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(standings(&machine("win"))[DRIVE], Standing::NeedsAccess);
    assert_eq!(standing(&context, &on_drive), Some(Standing::NeedsAccess));
}

#[test]
fn a_link_to_another_drive_under_the_kept_name_is_not_followed_blindly() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    fake_disk(&scratch, "sdq", "65:0", 2_000_000, "Data");
    sectors_of(&scratch, "sdq", "512", "512");
    scratch.write("dev/sdq", "");
    scratch.write("udev/b65:0", "E:ID_PART_TABLE_TYPE=gpt\nE:ID_PART_TABLE_UUID=aa\n");
    let link = scratch.path(&format!("drive-ids/{DRIVE}"));
    fs::remove_file(&link).unwrap();
    symlink(scratch.path("dev/sdq"), &link).unwrap();
    assert!(at_start(&context).contains("its partition table is another"), "{}", at_start(&context));
}
