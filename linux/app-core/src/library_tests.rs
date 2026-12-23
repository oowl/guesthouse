//! More of what removing a machine does.

use crate::library::{delete, left_behind, remove_entry, will_stay_text};
use crate::machine::{ExtraDisk, Machine};
use crate::testing::{Scratch, scratch_context};
use std::fs;
use std::process;

#[test]
fn a_disk_that_a_vm_outside_the_app_has_open_is_not_deleted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let folder = context.paths.machines.join("held");
    fs::create_dir_all(&folder).unwrap();
    let disk = folder.join("disk.qcow2");
    let made = std::process::Command::new("qemu-img")
        .args(["create", "-q", "-f", "qcow2"])
        .arg(&disk)
        .arg("1M")
        .status()
        .unwrap();
    assert!(made.success());
    fs::write(folder.join("vars.fd"), "v").unwrap();
    let held =
        Machine::new("held", "Held", &disk.to_string_lossy(), &folder.join("vars.fd").to_string_lossy());
    held.save(&context).unwrap();
    let mut holder = std::process::Command::new("qemu-io")
        .args(["-f", "qcow2", "-c", "sleep 20000"])
        .arg(&disk)
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::inherit())
        .spawn()
        .unwrap();
    // Looking at the disk meanwhile would take the lock from it, so it is only given time.
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(holder.try_wait().unwrap().is_none(), "the holder took the disk");
    let refused = delete(&context, &held);
    let _ = holder.kill();
    let _ = holder.wait();
    let said = refused.unwrap_err().0;
    assert!(said.contains("in use by a VM"), "{said}");
    assert!(disk.exists());
    delete(&context, &held).unwrap();
    assert!(!folder.exists());
}

#[test]
fn a_new_machine_with_a_removed_ones_id_has_none_of_its_usb_aliases() {
    use crate::usb::alias::{aliases, save_alias};
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.usb_devices = scratch.path("usb");
    for (field, value) in [
        ("busnum", "1"),
        ("devnum", "7"),
        ("idVendor", "abcd"),
        ("idProduct", "0001"),
        ("serial", "unit-0042"),
    ] {
        scratch.write(&format!("usb/1-1/{field}"), value);
    }
    let device = crate::usb::usb_devices(&context).pop().unwrap();
    let alias = |machine: &Machine| {
        aliases(&context, machine, std::slice::from_ref(&device))[&device.qemu_id()].text.clone()
    };
    // One owns its files, so it is deleted, and the other's are elsewhere, so only its entry goes.
    let folder = context.paths.machines.join("owned");
    fs::create_dir_all(&folder).unwrap();
    let (disk, vars) = (folder.join("disk.qcow2"), folder.join("vars.fd"));
    fs::write(&disk, "d").unwrap();
    fs::write(&vars, "v").unwrap();
    let owned = Machine::new("owned", "Owned", &disk.to_string_lossy(), &vars.to_string_lossy());
    let elsewhere = Machine::new("far", "Far", "/elsewhere/disk.qcow2", "/elsewhere/vars.fd");
    type Removal = fn(&crate::context::Context, &Machine) -> crate::Result<()>;
    let removals: [(&Machine, Removal); 2] = [(&owned, delete), (&elsewhere, remove_entry)];
    for (machine, remove) in removals {
        machine.save(&context).unwrap();
        save_alias(&context, machine, &device, "Desk sensor", true).unwrap();
        assert_eq!(alias(machine), "Desk sensor");
        remove(&context, machine).unwrap();
        assert!(!machine.folder(&context).exists());
        assert_eq!(alias(machine), "", "{} took its aliases with it", machine.id);
    }
}

#[test]
fn whoever_deletes_a_machine_is_told_which_of_its_disks_are_still_there_and_where() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let folder = context.paths.machines.join("many");
    let inside = |name: &str| folder.join(name).display().to_string();
    let far = scratch.write("other drive/photos.qcow2", "p").display().to_string();
    let gone = scratch.path("not plugged in/films.qcow2").display().to_string();
    let paths = [inside("data.qcow2"), far.clone(), gone.clone()];
    let machine = Machine {
        extra_disks: paths.map(|path| ExtraDisk { made: path.ends_with("data.qcow2"), path }).into(),
        ..Machine::new("many", "Many", &inside("disk.qcow2"), &inside("vars.fd"))
    };
    machine.save(&context).unwrap();
    for name in ["disk.qcow2", "vars.fd", "data.qcow2"] {
        fs::write(folder.join(name), "d").unwrap();
    }
    assert_eq!(will_stay_text(&context, &machine, true), format!("Its extra disk stays: {far}"));
    let entry_only = will_stay_text(&context, &machine, false);
    assert!(entry_only.contains(&inside("data.qcow2")) && entry_only.contains(&far), "{entry_only}");
    delete(&context, &machine).unwrap();
    let told = left_behind(&context, &machine).unwrap();
    assert!(told.contains("Many is gone") && told.contains(&far) && !told.contains("data.qcow2"), "{told}");
    assert!(!told.contains(&gone), "nobody can say that it is still there");
    assert!(fs::exists(&far).unwrap(), "it is for the user to delete");
    fs::remove_file(&far).unwrap();
    assert_eq!(left_behind(&context, &machine), None);
}
