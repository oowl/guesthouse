use super::*;
use crate::firmware::Firmware;
use crate::host_drives::system_drive::tests::{DRIVE, TABLE, chosen, pc_with_windows};
use crate::machine::Drive;
use crate::processes::opens_disk;
use crate::slots;
use crate::testing::Scratch;
use crate::vm_args::{Boot, QemuJail};

const IMAGE: &str = "/m/a,b.qcow2";

fn image_machine() -> Machine {
    Machine {
        tpm: true,
        nvme: true,
        virtio_disk: true,
        virtio_net: true,
        ..Machine::new("win", "Win", IMAGE, "/m/vars.fd")
    }
}

fn planned(scratch: &Scratch, machine: &Machine) -> VmPlan {
    let context = pc_with_windows(scratch);
    let plan = VmPlan::new(&context, machine, Boot::Gpu, slots::first(), 0);
    VmPlan { firmware: Firmware::fedora(), ..plan }
}

fn has(arguments: &[String], word: &str) -> bool {
    arguments.iter().any(|found| found == word)
}

#[test]
fn the_drive_is_the_disk_on_nvme_with_its_own_sectors_and_the_image_is_nowhere() {
    let scratch = Scratch::new();
    let machine = Machine { system_drive: chosen(), ..image_machine() };
    let arguments = planned(&scratch, &machine).qemu_arguments();
    crate::vm_args::drive_rules::check(&arguments);
    assert!(has(&arguments, "fd=40,set=40,opaque=guesthouse-system-drive:/m/a,,b.qcow2"), "{arguments:?}");
    let node = "driver=host_device,node-name=hd0,filename=/dev/fdset/40,cache.direct=on,discard=unmap";
    assert!(has(&arguments, node), "{arguments:?}");
    let device =
        "nvme,serial=guesthouse,drive=hd0,bootindex=1,logical_block_size=512,physical_block_size=4096";
    assert!(has(&arguments, device), "{arguments:?}");
    // The image is only named in the note the app knows the machine by.
    assert_eq!(arguments.iter().filter(|word| word.contains("b.qcow2")).count(), 1);
    assert!(!arguments.iter().any(|word| word.contains("/m/vars.fd")), "nor its firmware settings");
    let own =
        crate::testing::scratch_paths(&scratch).machines.join("win/system-drive").join(TABLE).join("vars.fd");
    assert!(arguments.iter().any(|word| word.ends_with(&format!(",unit=1,file={}", own.display()))));
}

#[test]
fn windows_finds_no_device_it_would_need_a_driver_for_and_cannot_sleep() {
    let scratch = Scratch::new();
    let machine = Machine { system_drive: chosen(), ..image_machine() };
    let plan = planned(&scratch, &machine);
    let arguments = plan.qemu_arguments();
    for word in ["virtio-blk", "virtio-net", "tpm-crb", "tpm.sock"] {
        assert!(!arguments.iter().any(|argument| argument.contains(word)), "{word}: {arguments:?}");
    }
    assert_eq!(plan.swtpm_arguments(), None);
    assert_eq!(plan.render_identity, MICROSOFT_RENDER);
    for word in ["ICH9-LPC.disable_s3=1", "ICH9-LPC.disable_s4=1"] {
        assert!(has(&arguments, word), "{word}");
    }
    let cpu = arguments.iter().find(|word| word.starts_with("host,")).unwrap();
    assert!(cpu.ends_with(",-svm,-vmx"), "memory integrity can't come up under GPU-PV: {cpu}");
}

#[test]
fn a_drive_that_is_not_nvme_is_on_sata_and_the_drives_beside_it_come_after() {
    let scratch = Scratch::new();
    let context = pc_with_windows(&scratch);
    crate::host_drives::tests::fake_disk(&scratch, "sdq", "65:0", 2_000, "Disk");
    crate::host_drives::tests::name_it(&scratch, "ata-Disk_1", "sdq");
    scratch.write("block/sdq/queue/logical_block_size", "512\n");
    scratch.write("block/sdq/queue/physical_block_size", "512\n");
    let mut machine =
        Machine { system_drive: chosen(), drives: vec![Drive::new("ata-Beside")], ..image_machine() };
    machine.system_drive.as_mut().unwrap().id = "ata-Disk_1".into();
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let arguments = plan.qemu_arguments();
    let device = "ide-hd,bus=ahci.0,drive=hd0,bootindex=1,logical_block_size=512,physical_block_size=512";
    assert!(has(&arguments, device), "{arguments:?}");
    assert_eq!(plan.opened_drives(), [Drive::new("ata-Disk_1"), Drive::new("ata-Beside")]);
    let beside = "driver=host_device,node-name=drive1,filename=/dev/fdset/41,cache.direct=on,discard=unmap";
    assert!(has(&arguments, beside), "{arguments:?}");
    assert!(has(&arguments, "fd=41,set=41"), "{arguments:?}");
    assert!(has(&arguments, "ide-hd,bus=ahci.3,drive=drive1"));
}

#[test]
fn the_jail_gives_neither_the_image_nor_the_drives_path() {
    let scratch = Scratch::new();
    let backing_files =
        vec![crate::disk_image::backing::BackingFile { path: "/m/base".into(), format: "raw".into() }];
    let machine = Machine { system_drive: chosen(), backing_files, ..image_machine() };
    let plan = planned(&scratch, &machine);
    assert_eq!(plan.checked_backing_files(), Ok(Vec::new()), "the image's chain isn't looked at");
    let jail = QemuJail {
        launcher: "/p/guesthouse-jail".into(),
        namespaces: true,
        qemu_sandbox: true,
        sound_socket: None,
        backing_files: Vec::new(),
    };
    let paths = plan.qemu_jail_plan(&jail).paths;
    let text = format!("{paths:?}");
    for word in [IMAGE, "/m/vars.fd", "/m/base", DRIVE, "nvme7n1", "\"\""] {
        assert!(!text.contains(word), "{word}: {text}");
    }
    assert!(text.contains(&format!("system-drive/{TABLE}/vars.fd")), "{text}");
}

#[test]
fn a_running_machine_is_known_by_the_note_on_its_drive() {
    let scratch = Scratch::new();
    let machine = Machine { system_drive: chosen(), ..image_machine() };
    let arguments = planned(&scratch, &machine).qemu_arguments();
    let runs = |machine: &Machine| arguments.iter().any(|word| opens_disk(word.as_bytes(), machine));
    assert!(runs(&machine));
    assert!(!runs(&Machine { disk: "/m/b.qcow2".into(), ..machine.clone() }));
    assert!(!runs(&Machine { disk: "/other/m/a,b.qcow2".into(), ..machine.clone() }));
}

/// The golden list in `vm_args/tests.rs` holds every word; this holds that nothing of a drive is in it.
#[test]
fn a_machine_without_the_setting_has_none_of_this() {
    let scratch = Scratch::new();
    let machine = Machine { virtio_disk: false, ..image_machine() };
    let plan = planned(&scratch, &machine);
    assert_eq!(plan.system_drive, None);
    assert_eq!((plan.disk.as_str(), plan.vars.as_str()), (IMAGE, "/m/vars.fd"));
    let arguments = plan.qemu_arguments();
    assert!(has(&arguments, "nvme,serial=guesthouse,drive=hd0,bootindex=1"));
    assert!(!arguments.iter().any(|word| word.contains("ICH9-LPC") || word.contains("system-drive")));
}
