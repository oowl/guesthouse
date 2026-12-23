// Every test works in a folder of its own under the temporary folder, which on a Mac is on the
// system's APFS volume, so the clones are real ones.

use super::*;
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU32, Ordering};

const MIB: u64 = 1 << 20;
/// The test disk's size: large enough that a clone holding none of it on its own is plain to see.
const DISK_BYTES: u64 = 16 * MIB;

/// A machines folder with one stopped machine, `win`, removed when dropped.
struct Scratch {
    root: PathBuf,
    machines: PathBuf,
}

impl Scratch {
    fn new() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("gh-snapshots-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        let folder = machines.join("win");
        fs::create_dir_all(&folder).unwrap();
        let settings = serde_json::json!({
            "name": "Windows 11", "kind": "windows", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
        });
        fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
        fs::write(folder.join("code.fd"), "code").unwrap();
        let scratch = Scratch { root, machines };
        scratch.fill_disk(0x11);
        scratch.set_vars("first");
        scratch
    }

    fn folder(&self) -> PathBuf {
        self.machines.join("win")
    }

    fn disk(&self) -> PathBuf {
        self.folder().join("disk.img")
    }

    fn vars(&self) -> PathBuf {
        self.folder().join("vars.fd")
    }

    fn snapshots(&self) -> PathBuf {
        self.folder().join(FOLDER)
    }

    /// Writes the whole disk with `byte`, in place, as a guest writes it.
    fn fill_disk(&self, byte: u8) {
        let mut disk = File::options().create(true).write(true).truncate(false).open(self.disk()).unwrap();
        disk.write_all(&vec![byte; DISK_BYTES as usize]).unwrap();
        disk.sync_all().unwrap();
    }

    /// Writes `bytes` of `byte` at the start of the disk, in place.
    fn write_disk_start(&self, byte: u8, bytes: u64) {
        let mut disk = File::options().write(true).open(self.disk()).unwrap();
        disk.seek(SeekFrom::Start(0)).unwrap();
        disk.write_all(&vec![byte; bytes as usize]).unwrap();
        disk.sync_all().unwrap();
    }

    fn disk_holds(&self, byte: u8) -> bool {
        fs::read(self.disk()).unwrap().iter().all(|held| *held == byte)
    }

    fn set_vars(&self, text: &str) {
        fs::write(self.vars(), text).unwrap();
    }

    fn vars_say(&self) -> String {
        fs::read_to_string(self.vars()).unwrap()
    }

    fn take(&self, name: &str, now: u64) -> Result<u64, String> {
        take(&self.machines, "win", name, now)
    }

    fn names(&self) -> Vec<String> {
        list(&self.machines, "win").unwrap().into_iter().map(|shown| shown.name).collect()
    }

    fn index(&self) -> Index {
        read_index(&self.snapshots()).unwrap()
    }

    fn machine(&self) -> Machine {
        store::find(&self.machines, "win").unwrap()
    }

    /// Marks the machine running as the agent does, with this test's own process as its QEMU.
    fn mark_running(&self) {
        let run = store::run_folder(&self.machines, "win");
        fs::create_dir_all(&run).unwrap();
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &me).unwrap();
    }

    fn set_setting(&self, key: &str, value: serde_json::Value) {
        let path = self.folder().join(store::MACHINE_FILE);
        let mut settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        settings[key] = value;
        fs::write(path, settings.to_string()).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn going_back_puts_the_disk_and_the_firmware_settings_back_and_keeps_every_snapshot() {
    let scratch = Scratch::new();
    assert!(scratch.names().is_empty());
    let clean = scratch.take(" Clean ", 100).unwrap();
    scratch.fill_disk(0x22);
    scratch.set_vars("second");
    let later = scratch.take("Later", 200).unwrap();
    scratch.fill_disk(0x33);
    scratch.set_vars("third");
    assert_eq!(scratch.names(), ["Clean", "Later"]);

    go_back(&scratch.machines, "win", clean).unwrap();
    assert!(scratch.disk_holds(0x11) && scratch.vars_say() == "first", "going back must be complete");
    assert_eq!(scratch.names(), ["Clean", "Later"], "other snapshots stay");
    go_back(&scratch.machines, "win", later).unwrap();
    assert!(scratch.disk_holds(0x22) && scratch.vars_say() == "second");
    // The machine's disk is its own file again: writing it leaves the snapshot as it was.
    scratch.fill_disk(0x44);
    go_back(&scratch.machines, "win", later).unwrap();
    assert!(scratch.disk_holds(0x22), "a snapshot is not changed by going back to it");

    let beside = |file: PathBuf| with_suffix(&file, GOING_BACK_SUFFIX).exists();
    assert!(!beside(scratch.disk()) && !beside(scratch.vars()));
    assert_eq!(scratch.index().going_back, None);
    let settings = fs::read_to_string(scratch.folder().join(store::MACHINE_FILE)).unwrap();
    assert!(settings.contains("Windows 11"), "machine.json is the person's and stays");
}

#[test]
fn a_disk_grown_since_shrinks_back() {
    let scratch = Scratch::new();
    let before = scratch.take("Before growing", 1).unwrap();
    File::options().write(true).open(scratch.disk()).unwrap().set_len(DISK_BYTES * 4).unwrap();
    go_back(&scratch.machines, "win", before).unwrap();
    assert_eq!(fs::metadata(scratch.disk()).unwrap().len(), DISK_BYTES);
}

#[test]
fn a_snapshot_shares_its_blocks_with_the_disk_until_the_guest_writes() {
    let scratch = Scratch::new();
    let disk_own = private_bytes(&scratch.disk()).expect("APFS says what a file holds of its own");
    assert!(disk_own >= DISK_BYTES, "the disk holds all of itself before it is cloned");
    let id = scratch.take("Shared", 1).unwrap();
    let kept = scratch.snapshots().join(id.to_string()).join(DISK);
    assert!(private_bytes(&kept).unwrap() < MIB, "a fresh clone holds nothing of its own");
    assert!(private_bytes(&scratch.disk()).unwrap() < MIB, "nor does the disk it shares with");
    assert!(list(&scratch.machines, "win").unwrap()[0].own_bytes.unwrap() < MIB);

    scratch.write_disk_start(0x55, 4 * MIB);
    let own = list(&scratch.machines, "win").unwrap()[0].own_bytes.unwrap();
    assert!((4 * MIB..DISK_BYTES).contains(&own), "the snapshot keeps what the guest wrote over: {own}");
}

#[test]
fn deleting_removes_the_snapshot_and_its_files_and_is_allowed_while_running() {
    let scratch = Scratch::new();
    let first = scratch.take("First", 1).unwrap();
    let second = scratch.take("Second", 2).unwrap();
    scratch.mark_running();
    delete(&scratch.machines, "win", second).unwrap();
    assert_eq!(scratch.names(), ["First"]);
    assert!(!scratch.snapshots().join(second.to_string()).exists());
    assert!(scratch.snapshots().join(first.to_string()).join(FIRMWARE_VARS).is_file());
    assert_eq!(delete(&scratch.machines, "win", second), Err(GONE.into()));
    fs::remove_file(store::run_folder(&scratch.machines, "win").join(PID_FILE)).unwrap();
    assert_eq!(go_back(&scratch.machines, "win", second), Err(GONE.into()));
    assert!(scratch.take("Third", 3).unwrap() > second, "an ID is never given twice");
}

#[test]
fn start_and_stopped_snapshot_exclude_each_other_until_the_pid_is_visible() {
    let scratch = Scratch::new();
    let machine = scratch.machine();
    let starting = lock_stopped(&scratch.machines, &machine, &asked_for).unwrap();
    // Another client reads the settings afresh, as guesthouse-vm does.
    let other = std::thread::scope(|scope| scope.spawn(|| scratch.take("During startup", 1)).join().unwrap());
    assert!(other.unwrap_err().contains("starting, stopping or taking a snapshot"));
    assert!(scratch.names().is_empty());
    scratch.mark_running();
    drop(starting);
    assert_eq!(scratch.take("After startup", 2), Err("Shut Windows 11 down first.".into()));
    fs::remove_file(store::run_folder(&scratch.machines, "win").join(PID_FILE)).unwrap();
    let copying = lock_stopped(&scratch.machines, &machine, &asked_for).unwrap();
    assert!(lock_stopped(&scratch.machines, &machine, &asked_for).is_err());
    let independent = Scratch::new();
    assert!(lock_stopped(&independent.machines, &independent.machine(), &asked_for).is_ok());
    drop(copying);
    assert!(scratch.take("After exit", 3).is_ok());
}

#[test]
fn a_running_machine_or_an_unfinished_install_is_refused_and_nothing_changes() {
    let scratch = Scratch::new();
    let id = scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    scratch.mark_running();
    assert_eq!(scratch.take("Running", 2), Err("Shut Windows 11 down first.".into()));
    assert_eq!(go_back(&scratch.machines, "win", id), Err("Shut Windows 11 down first.".into()));
    assert!(scratch.disk_holds(0x22) && scratch.names() == ["Clean"]);
    // A pid file the machine's QEMU left when it ended doesn't count.
    let run = store::run_folder(&scratch.machines, "win");
    process::write_file(
        &run.join(PID_FILE),
        &process::Pid { pid: std::process::id() as i32, started: "1.0".into() },
    )
    .unwrap();
    scratch.take("Stopped", 3).unwrap();

    scratch.set_setting("installer", "installer.iso".into());
    assert_eq!(scratch.take("Installing", 4), Err("Windows 11 has not finished installing.".into()));
    assert_eq!(go_back(&scratch.machines, "win", id), Err("Windows 11 has not finished installing.".into()));
    assert_eq!(scratch.names(), ["Clean", "Stopped"]);
}

#[test]
fn names_and_the_count_follow_the_shared_rules() {
    let scratch = Scratch::new();
    scratch.take("Clean", 1).unwrap();
    assert_eq!(scratch.take("Clean ", 2), Err(mac_host::NAME_TAKEN.into()));
    assert!(scratch.take("", 2).unwrap_err().contains("needs a name"));
    while scratch.names().len() < MOST {
        let name = format!("n{}", scratch.names().len());
        scratch.take(&name, 3).unwrap();
    }
    assert!(scratch.take("one more", 4).unwrap_err().contains("Delete one first"));
    assert_eq!(scratch.names().len(), MOST);
}

#[test]
fn a_going_back_cut_short_after_the_mark_is_finished_before_a_start() {
    let scratch = Scratch::new();
    let id = scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    scratch.set_vars("later");
    // As a crash leaves it after the firmware settings were renamed into place but not the disk.
    let kept = scratch.snapshots().join(id.to_string());
    fs::copy(kept.join(DISK), with_suffix(&scratch.disk(), GOING_BACK_SUFFIX)).unwrap();
    fs::copy(kept.join(FIRMWARE_VARS), scratch.vars()).unwrap();
    write_index(&scratch.snapshots(), &Index { going_back: Some(id), ..scratch.index() }).unwrap();

    finish_going_back(&scratch.machine(), &asked_for).unwrap();
    assert!(scratch.disk_holds(0x11) && scratch.vars_say() == "first");
    assert!(!with_suffix(&scratch.disk(), GOING_BACK_SUFFIX).exists());
    assert_eq!(scratch.index().going_back, None);
}

#[test]
fn a_going_back_cut_short_before_the_mark_leaves_the_machine_as_it_was() {
    let scratch = Scratch::new();
    scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    for file in [scratch.disk(), scratch.vars()] {
        fs::write(with_suffix(&file, GOING_BACK_SUFFIX), "half made").unwrap();
    }
    finish_going_back(&scratch.machine(), &asked_for).unwrap();
    assert!(scratch.disk_holds(0x22) && scratch.vars_say() == "first");
    for file in [scratch.disk(), scratch.vars()] {
        assert!(!with_suffix(&file, GOING_BACK_SUFFIX).exists());
    }
}

#[test]
fn a_machine_with_no_snapshots_starts_without_a_snapshots_folder_being_made() {
    let scratch = Scratch::new();
    finish_going_back(&scratch.machine(), &asked_for).unwrap();
    assert!(!scratch.snapshots().exists());
}

#[test]
fn what_a_crash_left_while_taking_or_deleting_is_cleared_by_the_next_snapshot() {
    let scratch = Scratch::new();
    let kept = scratch.take("Kept", 1).unwrap();
    for leftover in ["7", "8.taking"] {
        fs::create_dir_all(scratch.snapshots().join(leftover)).unwrap();
        fs::write(scratch.snapshots().join(leftover).join(DISK), "x").unwrap();
    }
    fs::write(scratch.snapshots().join("notes.txt"), "the person's").unwrap();
    scratch.take("Next", 2).unwrap();
    assert!(!scratch.snapshots().join("7").exists() && !scratch.snapshots().join("8.taking").exists());
    assert!(scratch.snapshots().join(kept.to_string()).is_dir());
    assert!(scratch.snapshots().join("notes.txt").exists(), "what isn't ours is left alone");
}

#[test]
fn a_missing_disk_takes_no_snapshot_and_leaves_nothing_behind() {
    let scratch = Scratch::new();
    fs::remove_file(scratch.disk()).unwrap();
    assert!(scratch.take("No disk", 1).unwrap_err().contains("is not there"));
    assert!(scratch.names().is_empty());
    let left: Vec<_> =
        fs::read_dir(scratch.snapshots()).unwrap().flatten().map(|entry| entry.file_name()).collect();
    assert_eq!(left, [LOCK], "only the lock is left");
}

#[test]
fn a_snapshot_whose_files_are_gone_leaves_the_machine_as_it_is() {
    let scratch = Scratch::new();
    let id = scratch.take("Clean", 1).unwrap();
    scratch.fill_disk(0x22);
    fs::remove_file(scratch.snapshots().join(id.to_string()).join(DISK)).unwrap();
    assert!(go_back(&scratch.machines, "win", id).unwrap_err().contains("files are gone"));
    assert!(scratch.disk_holds(0x22) && scratch.vars_say() == "first");
    assert!(!with_suffix(&scratch.vars(), GOING_BACK_SUFFIX).exists());
}

/// A Linux machine's reported driver version goes with its disk: the machine's graphics device is
/// chosen by it, and a disk from before a driver has the older module again.
#[test]
fn going_back_puts_a_linux_guests_reported_driver_version_back_with_its_disk() {
    let scratch = Scratch::new();
    let file = scratch.folder().join(store::MACHINE_FILE);
    fs::write(&file, fs::read_to_string(&file).unwrap().replace("windows", "linux")).unwrap();
    let reported = || driver_version::reported_version(&scratch.folder());
    let before = take(&scratch.machines, "win", "no driver reported", 1).unwrap();
    driver_version::record_reported(&scratch.folder(), "0.1.15").unwrap();
    let older = take(&scratch.machines, "win", "older driver", 2).unwrap();
    driver_version::record_reported(&scratch.folder(), "0.1.16").unwrap();
    go_back(&scratch.machines, "win", older).unwrap();
    assert_eq!(reported().as_deref(), Some("0.1.15"));
    go_back(&scratch.machines, "win", before).unwrap();
    assert_eq!(reported(), None, "a snapshot that kept none leaves it unknown");
}

#[test]
fn going_back_leaves_a_windows_machines_reported_driver_version_alone() {
    let scratch = Scratch::new();
    let snapshot = take(&scratch.machines, "win", "first", 1).unwrap();
    driver_version::record_reported(&scratch.folder(), "0.3.220").unwrap();
    go_back(&scratch.machines, "win", snapshot).unwrap();
    assert_eq!(driver_version::reported_version(&scratch.folder()).as_deref(), Some("0.3.220"));
}

/// Holds the machine for a running snapshot as the agent would, saying what it was asked in order.
struct FakeHold {
    said: Vec<&'static str>,
    /// The guest's helper writes its disks out when asked.
    flushes: bool,
    /// The machine stands paused already.
    paused: bool,
    refuse_stop: bool,
    /// Done while the machine is held, before the clones.
    while_held: Option<Box<dyn FnMut()>>,
    snapshots: PathBuf,
}

impl FakeHold {
    fn new(scratch: &Scratch) -> FakeHold {
        FakeHold {
            said: Vec::new(),
            flushes: true,
            paused: false,
            refuse_stop: false,
            while_held: None,
            snapshots: scratch.snapshots(),
        }
    }

    /// The disk's clone is in a snapshot being made.
    fn cloned(&self) -> bool {
        fs::read_dir(&self.snapshots).unwrap().flatten().any(|entry| {
            entry.file_name().to_string_lossy().ends_with(TAKING_SUFFIX) && entry.path().join(DISK).is_file()
        })
    }
}

impl Hold for FakeHold {
    fn flush(&mut self) -> bool {
        self.said.push("flush");
        self.flushes
    }

    fn stop(&mut self) -> Result<bool, String> {
        self.said.push("stop");
        if self.refuse_stop {
            return Err("QEMU said no".into());
        }
        if let Some(act) = self.while_held.as_mut() {
            act();
        }
        Ok(!self.paused)
    }

    fn cont(&mut self) {
        self.said.push(if self.cloned() { "cont after the clones" } else { "cont" });
    }
}

impl Scratch {
    fn take_running(&self, name: &str, hold: &mut FakeHold) -> Result<Taken, String> {
        take_running(&self.machines, "win", name, 7, hold)
    }

    fn index_entry(&self, id: u64) -> Entry {
        self.index().snapshots.into_iter().find(|entry| entry.id == id).unwrap()
    }

    fn tpm(&self) -> PathBuf {
        self.folder().join(TPM)
    }

    fn set_tpm_state(&self, text: &str) {
        fs::create_dir_all(self.tpm()).unwrap();
        fs::write(self.tpm().join("tpm2-00.permall"), text).unwrap();
    }

    fn tpm_state(&self) -> String {
        fs::read_to_string(self.tpm().join("tpm2-00.permall")).unwrap()
    }

    /// Attaches the extra disks `disks` (path, read-only) and writes each with `byte`.
    fn attach(&self, disks: &[(&str, bool)], byte: u8) {
        let listed: Vec<_> = disks
            .iter()
            .map(|(path, read_only)| serde_json::json!({"path": path, "read_only": read_only}))
            .collect();
        self.set_setting("extra_disks", listed.into());
        for (path, _) in disks {
            self.write_extra(path, byte);
        }
    }

    fn write_extra(&self, path: &str, byte: u8) {
        fs::write(self.folder().join(path), vec![byte; MIB as usize]).unwrap();
    }

    fn extra_holds(&self, path: &str, byte: u8) -> bool {
        fs::read(self.folder().join(path)).unwrap().iter().all(|held| *held == byte)
    }
}

#[test]
fn a_running_machine_is_flushed_held_cloned_and_let_go_in_that_order() {
    let scratch = Scratch::new();
    scratch.mark_running();
    let mut hold = FakeHold::new(&scratch);
    let taken = scratch.take_running("While running", &mut hold).unwrap();
    assert_eq!(hold.said, ["flush", "stop", "cont after the clones"]);
    let running = taken.running.unwrap();
    assert!(running.flushed && running.held_ms.is_some_and(|ms| ms < 1000), "{running:?}");
    assert_eq!(scratch.index_entry(taken.id).running, Some(running));
    let shown = &list(&scratch.machines, "win").unwrap()[0];
    assert_eq!((shown.name.as_str(), shown.running), ("While running", Some(running)));
    assert!(shown.own_bytes.unwrap() < MIB, "a fresh clone holds next to nothing of its own");

    // Written after it, then gone back to with the machine off: the disk of that moment.
    scratch.fill_disk(0x22);
    fs::remove_file(store::run_folder(&scratch.machines, "win").join(PID_FILE)).unwrap();
    go_back(&scratch.machines, "win", taken.id).unwrap();
    assert!(scratch.disk_holds(0x11) && scratch.vars_say() == "first");
}

#[test]
fn a_running_snapshot_without_the_guests_flush_says_so() {
    let scratch = Scratch::new();
    let mut hold = FakeHold { flushes: false, ..FakeHold::new(&scratch) };
    let taken = scratch.take_running("No helper", &mut hold).unwrap();
    assert_eq!(taken.running.map(|running| running.flushed), Some(false));
    assert_eq!(hold.said, ["flush", "stop", "cont after the clones"]);
}

#[test]
fn a_clone_that_fails_while_held_still_lets_the_machine_go_on_and_leaves_nothing() {
    let scratch = Scratch::new();
    let disk = scratch.disk();
    let mut hold = FakeHold {
        while_held: Some(Box::new(move || fs::remove_file(&disk).unwrap())),
        ..FakeHold::new(&scratch)
    };
    assert!(scratch.take_running("Broken", &mut hold).unwrap_err().contains("is not there"));
    assert_eq!(hold.said, ["flush", "stop", "cont"]);
    assert!(scratch.names().is_empty());
    let left: Vec<_> =
        fs::read_dir(scratch.snapshots()).unwrap().flatten().map(|entry| entry.file_name()).collect();
    assert_eq!(left, [LOCK], "only the lock is left");
}

#[test]
fn a_machine_that_cannot_be_held_is_not_cloned_and_not_let_go() {
    let scratch = Scratch::new();
    let mut hold = FakeHold { refuse_stop: true, ..FakeHold::new(&scratch) };
    assert_eq!(scratch.take_running("Unheld", &mut hold), Err("QEMU said no".into()));
    assert_eq!(hold.said, ["flush", "stop"]);
    assert!(scratch.names().is_empty());
}

#[test]
fn a_paused_machine_is_cloned_as_it_stands_and_left_paused() {
    let scratch = Scratch::new();
    let mut hold = FakeHold { flushes: false, paused: true, ..FakeHold::new(&scratch) };
    let taken = scratch.take_running("Paused", &mut hold).unwrap();
    assert_eq!(hold.said, ["flush", "stop"], "no cont for a machine that stood paused");
    assert_eq!(taken.running, Some(Running { flushed: false, held_ms: None }));
}

#[test]
fn a_running_snapshot_is_refused_during_an_install_and_while_a_going_back_is_marked() {
    let scratch = Scratch::new();
    scratch.set_setting("installer", "installer.iso".into());
    let mut hold = FakeHold::new(&scratch);
    assert_eq!(
        scratch.take_running("Installing", &mut hold),
        Err("Windows 11 has not finished installing.".into())
    );
    assert!(hold.said.is_empty(), "nothing asked of the guest or QEMU");

    let scratch = Scratch::new();
    let id = scratch.take("Clean", 1).unwrap();
    write_index(&scratch.snapshots(), &Index { going_back: Some(id), ..scratch.index() }).unwrap();
    let mut hold = FakeHold::new(&scratch);
    assert!(scratch.take_running("Mid-way", &mut hold).unwrap_err().contains("still being put back"));
    assert!(hold.said.is_empty());
}

#[test]
fn extra_disks_and_the_vtpm_state_go_into_a_snapshot_and_back_with_the_disk() {
    let scratch = Scratch::new();
    scratch.attach(&[("extra.img", false), ("ro.img", true)], 0x11);
    scratch.set_tpm_state("keys of the first boot");
    let stopped = scratch.take("Stopped", 1).unwrap();
    let mut hold = FakeHold::new(&scratch);
    let running = scratch.take_running("Running", &mut hold).unwrap().id;
    for id in [stopped, running] {
        let entry = scratch.index_entry(id);
        assert_eq!(entry.extra_disks, [KeptDisk { path: "extra.img".into(), kept_as: "extra-1.img".into() }]);
        assert!(entry.tpm && entry.left_out.is_empty(), "{entry:?}");
        let folder = scratch.snapshots().join(id.to_string());
        assert!(folder.join("extra-1.img").is_file() && folder.join(TPM).join("tpm2-00.permall").is_file());
        assert!(!folder.join("extra-2.img").exists(), "a read-only disk never changes: not kept");
    }
    let shown = &list(&scratch.machines, "win").unwrap()[0];
    assert_eq!((shown.extra_disks.clone(), shown.tpm), (vec!["extra.img".to_owned()], true));

    scratch.fill_disk(0x22);
    scratch.write_extra("extra.img", 0x22);
    scratch.write_extra("ro.img", 0x33);
    scratch.set_tpm_state("keys after BitLocker was turned on");
    go_back(&scratch.machines, "win", running).unwrap();
    assert!(scratch.disk_holds(0x11) && scratch.extra_holds("extra.img", 0x11));
    assert_eq!(scratch.tpm_state(), "keys of the first boot");
    assert!(scratch.extra_holds("ro.img", 0x33), "a read-only disk is not touched");
    let beside =
        |name: &str| fs::read_dir(scratch.folder()).unwrap().flatten().any(|e| e.file_name() == name);
    assert!(!beside("extra.img.back") && !beside("tpm.back") && !beside("tpm.old"));
    // The machine's state is its own again: changing it leaves the snapshot as it was.
    scratch.set_tpm_state("changed again");
    go_back(&scratch.machines, "win", stopped).unwrap();
    assert_eq!(scratch.tpm_state(), "keys of the first boot");
}

#[test]
fn an_older_snapshot_without_extra_disks_or_vtpm_state_puts_back_the_disk_and_leaves_them() {
    let scratch = Scratch::new();
    let old = scratch.take("From before", 1).unwrap();
    // As an index written before extra disks and the vTPM were kept reads.
    let text = fs::read_to_string(scratch.snapshots().join(INDEX)).unwrap();
    assert!(!text.contains("tpm") && !text.contains("extra") && !text.contains("running"), "{text}");
    scratch.attach(&[("extra.img", false)], 0x44);
    scratch.set_tpm_state("today's keys");
    scratch.fill_disk(0x22);
    go_back(&scratch.machines, "win", old).unwrap();
    assert!(scratch.disk_holds(0x11));
    assert!(scratch.extra_holds("extra.img", 0x44));
    assert_eq!(scratch.tpm_state(), "today's keys");
}

#[test]
fn a_disk_detached_since_is_not_put_back_and_one_shared_with_another_machine_is_left_out() {
    let scratch = Scratch::new();
    scratch.attach(&[("extra.img", false)], 0x11);
    let id = scratch.take("With extra", 1).unwrap();
    scratch.set_setting("extra_disks", serde_json::json!([]));
    scratch.write_extra("extra.img", 0x22);
    go_back(&scratch.machines, "win", id).unwrap();
    assert!(scratch.extra_holds("extra.img", 0x22), "no longer this machine's to change");

    // Another machine has the same file attached, writable.
    let shared = scratch.folder().join("extra.img");
    let other = scratch.machines.join("other");
    fs::create_dir_all(&other).unwrap();
    let settings = serde_json::json!({
        "name": "Other", "kind": "linux", "cores": 2, "memory_mb": 2048, "disk": "disk.img",
        "firmware_code": "c", "firmware_vars": "v",
        "extra_disks": [{"path": shared.display().to_string()}],
    });
    fs::write(other.join(store::MACHINE_FILE), settings.to_string()).unwrap();
    scratch.attach(&[("extra.img", false)], 0x33);
    scratch.fill_disk(0x44);
    go_back(&scratch.machines, "win", id).unwrap();
    assert!(scratch.disk_holds(0x11));
    assert!(scratch.extra_holds("extra.img", 0x33), "shared after the snapshot");
    // A restore interrupted after staging must not replace a now shared disk on restart.
    let back = with_suffix(&shared, GOING_BACK_SUFFIX);
    fs::write(&back, b"staged").unwrap();
    let mut index = read_index(&scratch.snapshots()).unwrap();
    index.going_back = Some(id);
    write_index(&scratch.snapshots(), &index).unwrap();
    finish_going_back(&store::find(&scratch.machines, "win").unwrap(), &asked_for).unwrap();
    assert!(scratch.extra_holds("extra.img", 0x33));
    assert_eq!(fs::read(&back).unwrap(), b"staged");
    let id = scratch.take("Shared", 2).unwrap();
    let entry = scratch.index_entry(id);
    assert!(entry.extra_disks.is_empty());
    assert_eq!(entry.left_out, [LeftOut { path: "extra.img".into(), why: LeftOutWhy::Shared }]);
    assert!(!scratch.snapshots().join(id.to_string()).join("extra-1.img").exists());
}

#[test]
fn a_going_back_cut_short_while_the_vtpm_folders_were_swapped_is_finished() {
    let scratch = Scratch::new();
    scratch.set_tpm_state("then");
    let id = scratch.take("Clean", 1).unwrap();
    scratch.set_tpm_state("now");
    // As a crash leaves it after the machine's folder went aside and before the snapshot's came in.
    let kept = scratch.snapshots().join(id.to_string()).join(TPM);
    let back = with_suffix(&scratch.tpm(), GOING_BACK_SUFFIX);
    clone::clone_folder(&kept, &back, "test").unwrap();
    fs::rename(scratch.tpm(), with_suffix(&scratch.tpm(), OLD_SUFFIX)).unwrap();
    write_index(&scratch.snapshots(), &Index { going_back: Some(id), ..scratch.index() }).unwrap();

    finish_going_back(&scratch.machine(), &asked_for).unwrap();
    assert_eq!(scratch.tpm_state(), "then");
    assert!(!back.exists() && !with_suffix(&scratch.tpm(), OLD_SUFFIX).exists());
    assert_eq!(scratch.index().going_back, None);
}
