//! Machines of the native backend, whose raw disks go without their holes and stay raw.

use super::tests::{crafted, nothing_left, roomy_pc};
use super::*;
use crate::actions::Task;
use crate::disk_image::packed::Packing;
use crate::disk_image::whole::taken_bytes;
use crate::disk_image::whole::tests::{sparse, with_only};
use crate::export::tests::exported;
use crate::machine::load;
use crate::snapshots::raw::tests::{live_on, native, time_of};
use crate::snapshots::{go_back, list_snapshots, take_snapshot};
use crate::testing::{Scratch, with_native_backend};
use crate::vm_host::stand_in::RecordingHost;
use std::io::Read;
use std::process::Command;

const MIB: u64 = 1 << 20;

fn packed(scratch: &Scratch, byte: u8) -> Vec<u8> {
    let disk = scratch.path("to-pack.raw");
    sparse(&disk, 4, byte);
    let mut bytes = Vec::new();
    Packing::of(File::open(disk).unwrap()).unwrap().reader().unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

fn raw_settings() -> Machine {
    Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        ..Machine::new("", "From Afar", RAW_DISK_FILE, FIRMWARE_FILE)
    }
}

#[test]
fn a_native_machine_is_whole_on_another_pc_with_its_snapshots_and_says_what_runs_it() {
    let (here, there) = (Scratch::new(), Scratch::new());
    let (from, to) = (roomy_pc(&here), roomy_pc(&there));
    let machine = native(&from);
    let host = RecordingHost::default();
    let mut task = Task::new(&from, &host, "take_snapshot", machine.clone());
    for (name, byte) in [("One", 2), ("Two", 3)] {
        take_snapshot(&mut task, name).unwrap();
        live_on(&from, &machine, byte);
    }
    // Neither is a snapshot, and nothing of the PC's own goes.
    let snapshots = machine.folder(&from).join("snapshots");
    fs::write(snapshots.join("guesthouse-0a1b2c3d.raw.part"), vec![1; 1 << 20]).unwrap();
    fs::write(snapshots.join("other.raw"), vec![1; 1 << 20]).unwrap();
    let file = here.path("raw.guesthouse");
    exported(&from, &machine, &file).unwrap();
    assert!(fs::metadata(&file).unwrap().len() < MIB, "three disks of 64 MiB, without their holes");
    let made = import(&to, &file, None, &mut |_| {}).unwrap();
    let copy = load(&to, "raw").unwrap();
    assert_eq!((copy.vmm_backend, &made.machine), (VmmBackend::Native, &copy));
    assert_eq!(made.notes.len(), 1);
    let said = &made.notes[0];
    assert!(said.contains("can't start on it here") && said.contains("set raw backend qemu"), "{said}");
    with_native_backend(&there, &to);
    let again = import(&to, &file, Some("Second"), &mut |_| {}).unwrap();
    assert_eq!(again.notes, ["It runs on the native backend, as it did there."]);
    assert!(copy.disk.ends_with("/raw/disk.raw") && copy.owns_files(&to));
    assert_eq!(time_of(&to, &copy), (3, true));
    assert_eq!(fs::read(&copy.disk).unwrap(), fs::read(&machine.disk).unwrap());
    assert!(taken_bytes(Path::new(&copy.disk)).unwrap() < MIB);
    let names: Vec<String> = list_snapshots(&to, &copy).into_iter().map(|kept| kept.name).collect();
    assert_eq!(names, ["One", "Two"], "in the order they were taken");
    let tag = list_snapshots(&to, &copy)[0].tag.clone();
    let mut task = Task::new(&to, &host, "go_back", copy.clone());
    go_back(&mut task, &tag).unwrap();
    assert_eq!(time_of(&to, &copy), (1, true));
}

/// All of it is the guest's, so what it looks like says nothing, and nothing it names is opened.
#[test]
fn a_raw_disk_that_begins_as_a_qcow2_stays_a_raw_one() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let secret = scratch.write("secret.img", "the user's");
    let forged = scratch.path("forged.raw");
    let made = Command::new("qemu-img")
        .args(["create", "-q", "-f", "qcow2", "-F", "raw", "-b"])
        .args([&secret, &forged])
        .arg("64M")
        .status();
    assert!(made.unwrap().success());
    File::options().write(true).open(&forged).unwrap().set_len(MIB).unwrap();
    let mut bytes = Vec::new();
    Packing::of(File::open(&forged).unwrap()).unwrap().reader().unwrap().read_to_end(&mut bytes).unwrap();
    let file = crafted(&scratch, &raw_settings(), &[("vars.fd", b"v".to_vec()), ("disk.raw.packed", bytes)]);
    let made = import(&context, &file, None, &mut |_| {}).unwrap().machine;
    assert!(fs::read(&made.disk).unwrap() == fs::read(&forged).unwrap());
    let format = crate::disk_image::format::DiskFormat::of_main(&made);
    assert_eq!(format, crate::disk_image::format::DiskFormat::Raw);
}

#[test]
fn a_raw_disk_is_only_taken_packed_whole_and_for_a_native_machine() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let good = packed(&scratch, 7);
    let vars = ("vars.fd", b"v".to_vec());
    let refused = |settings: &Machine, files: &[(&str, Vec<u8>)], why: &str| {
        let file = crafted(&scratch, settings, files);
        let said = import(&context, &file, None, &mut |_| {}).unwrap_err().0;
        assert!(said.contains(why), "{said}");
        nothing_left(&context);
    };
    let cut = good[..good.len() - 1].to_vec();
    refused(&raw_settings(), &[vars.clone(), ("disk.raw.packed", cut)], "is damaged");
    refused(&raw_settings(), &[vars.clone(), ("disk.raw.packed", b"QFI\xfb".repeat(20))], "is damaged");
    refused(&raw_settings(), &[vars.clone(), ("disk.raw", vec![7; 4096])], "The export has no disk.raw");
    let qemu = Machine { vmm_backend: VmmBackend::Qemu, ..raw_settings() };
    refused(&qemu, &[vars.clone(), ("disk.raw.packed", good.clone())], "The export has no disk.qcow2");
    let twice = [vars, ("disk.raw.packed", good.clone()), ("disk.raw.packed", good)];
    refused(&raw_settings(), &twice, "more than once");
}

#[test]
fn a_snapshot_without_its_other_files_is_left_out_and_does_not_keep_the_machine_from_being_switched() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let disk = packed(&scratch, 7);
    let tag = |number: u32| format!("snapshots/guesthouse-0a1b2c{number:02x}");
    let names: Vec<(String, Vec<u8>)> = vec![
        ("vars.fd".into(), b"v".to_vec()),
        (format!("{}.raw.packed", tag(1)), disk.clone()),
        (format!("{}.raw.packed", tag(2)), disk.clone()),
        (format!("{}.json", tag(2)), br#"{"name": "No firmware"}"#.to_vec()),
        (format!("{}.raw.packed", tag(3)), disk.clone()),
        (format!("{}.json", tag(3)), br#"{"name": "Whole"}"#.to_vec()),
        (format!("{}.fd", tag(3)), b"v".to_vec()),
        ("disk.raw.packed".into(), disk),
    ];
    let files: Vec<(&str, Vec<u8>)> =
        names.iter().map(|(name, data)| (name.as_str(), data.clone())).collect();
    let file = crafted(&scratch, &raw_settings(), &files);
    let made = import(&context, &file, None, &mut |_| {}).unwrap();
    assert!(made.notes.iter().any(|note| note.contains("was not whole")), "{:?}", made.notes);
    let names: Vec<String> =
        list_snapshots(&context, &made.machine).into_iter().map(|one| one.name).collect();
    assert_eq!(names, ["Whole"]);
    let left = crate::machine::sorted_names(&made.machine.folder(&context).join("snapshots"));
    assert_eq!(left.iter().filter(|name| name.ends_with(".raw")).count(), 1, "{left:?}");
}

#[test]
fn a_small_export_of_a_disk_that_would_fill_the_drive_leaves_nothing() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let two = |first: [u8; 8], second: u64| [first, second.to_le_bytes()].concat();
    let mut disk = two(*b"GHRAW\0\0\x01", 64 * MIB);
    for block in 0..1000u64 {
        disk.extend(two((block * 8192).to_le_bytes(), 1));
        disk.push(1);
    }
    let files = [("vars.fd", b"v".to_vec()), ("disk.raw.packed", disk)];
    let file = crafted(&scratch, &raw_settings(), &files);
    let refused = with_only(0.001, || import(&context, &file, None, &mut |_| {})).unwrap_err().0;
    assert!(refused.contains("more room than there is"), "{refused}");
    nothing_left(&context);
    // Each has room by itself, and all of them don't.
    let disk = packed(&scratch, 7);
    let mut files = vec![("vars.fd", b"v".to_vec()), ("disk.raw.packed", disk.clone())];
    let names: Vec<String> =
        (1..=8).map(|at| format!("snapshots/guesthouse-0a1b2c0{at}.raw.packed")).collect();
    files.extend(names.iter().map(|name| (name.as_str(), disk.clone())));
    let file = crafted(&scratch, &raw_settings(), &files);
    let refused = with_only(0.001, || import(&context, &file, None, &mut |_| {})).unwrap_err().0;
    assert!(refused.contains("more room than there is"), "{refused}");
    nothing_left(&context);
}

/// The size is what the file says, and nothing of it has to be there.
#[test]
fn a_file_of_an_impossible_size_is_refused_and_leaves_nothing() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let qemu = Machine { vmm_backend: VmmBackend::Qemu, disk: DISK_FILE.into(), ..raw_settings() };
    let file = crafted(&scratch, &qemu, &[("disk.qcow2", vec![7; 10])]);
    let bytes = fs::read(&file).unwrap();
    let (said, huge) = (&br#""size":10"#[..], format!(r#""size":{}"#, u64::MAX));
    let at = bytes.windows(said.len()).position(|part| part == said).unwrap();
    fs::write(&file, [&bytes[..at], huge.as_bytes(), &bytes[at + said.len()..]].concat()).unwrap();
    let refused = import(&context, &file, None, &mut |_| {}).unwrap_err().0;
    assert!(refused.contains("more room than there is"), "{refused}");
    nothing_left(&context);
}
