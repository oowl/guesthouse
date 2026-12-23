//! What is running on this PC, read from `/proc`, so a VM started some other way counts too.

use crate::context::Context;
use crate::daemon::is_own_daemon;
use crate::held_memory::holders;
use crate::machine::{Machine, sorted_names};
use crate::macos_part::MACOS_QEMU;
use crate::monitor::MAIN_SOCKET;
use crate::native_vmm::{
    KOSM_AUDIO_PID_FILE, KOSM_BRIDGE_PID_FILE, KOSM_FS_PID_FILE, KOSM_NET_PID_FILE, KOSM_SWTPM_PID_FILE,
    KOSM_USB_PID_FILE, NVFWD_PID_FILE, VIRGL_PID_FILE, VMM_NOTE_FILE, VMM_PID_FILE,
};
use crate::process_stat::{Seen, has_ended};
use crate::slots;
use crate::tasks::{read_task, task_alive, task_path};
use crate::text::qemu_value;
use crate::vmm_backend::{KOSM_HELPER_BINARY, NATIVE_VMM_BINARY, NVFWD_WORKER_BINARY, VIRGL_WORKER_BINARY};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_daemon::slot::Slot;
use guesthouse_jail::launch::start_time;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

type Words = Vec<Vec<u8>>;

/// The RAM's file in shared memory, for a version before the memfds.
const OLD_RAM_FILE: &str = "ram";
/// Linux `/proc/<pid>/comm` truncates `guesthouse-kosm-helper` to `TASK_COMM_LEN - 1` (15 bytes).
const KOSM_HELPER_TRUNCATED_COMM: &str = "guesthouse-kosm";
/// Maximum bytes read from a single `(pid, start_time)` note file.
const MAX_PID_NOTE_BYTES: u64 = 128;

/// All app-owned `(pid, start_time)` companion helper and GPU worker note filenames kept inside `<notes>`.
pub(crate) const HELPER_PID_NOTES: [&str; 8] = [
    KOSM_NET_PID_FILE,
    KOSM_BRIDGE_PID_FILE,
    KOSM_AUDIO_PID_FILE,
    KOSM_FS_PID_FILE,
    KOSM_USB_PID_FILE,
    KOSM_SWTPM_PID_FILE,
    NVFWD_PID_FILE,
    VIRGL_PID_FILE,
];

pub(crate) fn process_words(context: &Context, pid: u32) -> Option<Words> {
    let data = fs::read(context.processes.join(pid.to_string()).join("cmdline")).ok()?;
    Some(data.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect())
}

fn process_exe_basename(processes_dir: &Path, pid: u32) -> Option<String> {
    let target = fs::read_link(processes_dir.join(pid.to_string()).join("exe")).ok()?;
    let raw = target.file_name()?.to_str()?;
    let clean = raw.strip_suffix(" (deleted)").unwrap_or(raw);
    (!clean.is_empty()).then(|| clean.to_owned())
}

fn read_pid_note_nofollow(note_path: &Path) -> Option<String> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(note_path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_PID_NOTE_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_PID_NOTE_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_PID_NOTE_BYTES).then_some(text)
}

/// Parses an app-owned `"<pid> <start_time>"` note file.
pub(crate) fn parse_pid_note(text: &str) -> Option<(u32, u64)> {
    let (pid_str, started_str) = text.trim().split_once(' ')?;
    let pid: u32 = pid_str.parse().ok()?;
    let started: u64 = started_str.trim().parse().ok()?;
    (pid > 0).then_some((pid, started))
}

/// Reads an app-owned `(pid, start_time)` note without following symlinks and verifies that the
/// process in `processes_dir` is still live (not ended/zombie) with the exact recorded start time.
pub(crate) fn verified_noted_pid(processes_dir: &Path, note_path: &Path) -> Option<u32> {
    let noted = read_pid_note_nofollow(note_path)?;
    let (pid, expected_started) = parse_pid_note(&noted)?;
    let stat = fs::read_to_string(processes_dir.join(pid.to_string()).join("stat")).ok()?;
    if has_ended(Some(&stat)) {
        return None;
    }
    (start_time(&stat) == Some(expected_started)).then_some(pid)
}

fn program_basename(arg0: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(arg0).ok()?;
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.rsplit('/').next().unwrap_or(trimmed))
}

/// Whether `words` came from a native `guesthouse-vmm` executable.
pub fn is_native_vmm_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(NATIVE_VMM_BINARY)
}

/// Whether `/proc/<pid>/comm` names a native `guesthouse-vmm` process.
pub fn is_native_vmm_comm(comm: &str) -> bool {
    comm.trim() == NATIVE_VMM_BINARY
}

/// Whether `words` came from a managed `guesthouse-kosm-helper` executable.
pub fn is_kosm_helper_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(KOSM_HELPER_BINARY)
}

/// Whether `/proc/<pid>/comm` names a managed `guesthouse-kosm-helper` process (including Linux's
/// 15-byte `TASK_COMM_LEN` truncation).
pub fn is_kosm_helper_comm(comm: &str) -> bool {
    matches!(comm.trim(), KOSM_HELPER_BINARY | KOSM_HELPER_TRUNCATED_COMM)
}

/// Whether `words` came from a managed `guesthouse-nvfwd-worker` executable.
pub fn is_nvfwd_worker_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(NVFWD_WORKER_BINARY)
}

/// Whether `words` came from a managed `guesthouse-virgl-worker` executable.
pub fn is_virgl_worker_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(VIRGL_WORKER_BINARY)
}

/// Whether `words` came from a managed out-of-process Linux GPU worker (`guesthouse-nvfwd-worker`
/// or `guesthouse-virgl-worker`).
pub fn is_gpu_worker_words(words: &[Vec<u8>]) -> bool {
    is_nvfwd_worker_words(words) || is_virgl_worker_words(words)
}

fn is_managed_helper_binary(name: &str) -> bool {
    matches!(name, KOSM_HELPER_BINARY | NVFWD_WORKER_BINARY | VIRGL_WORKER_BINARY)
}

fn pids(context: &Context) -> Vec<u32> {
    sorted_names(&context.processes).iter().filter_map(|name| name.parse().ok()).collect()
}

/// A process of this install's QEMU, with its words as they were read, once. QEMU forks for each
/// connection the guest makes to the shared folder, and the child has QEMU's words until it starts
/// the share's program, which it can do between two reads.
#[derive(Debug, Clone)]
pub struct Qemu {
    pub seen: Seen,
    pub words: Words,
}

impl Qemu {
    fn names_slot(&self, context: &Context, slot: Slot) -> bool {
        names_slot(context, &self.words, slot)
    }

    /// The grant is the driver's logical size. No resident page count follows from it.
    pub fn ram_grant_mib(&self, context: &Context, slot: u8) -> Option<u64> {
        if !self.words.iter().any(|word| word.starts_with(b"hv-balloon,id=ghram,")) {
            return None;
        }
        let socket = context.run_folder(Some(slots::number(slot))).join(MAIN_SOCKET);
        let request = crate::monitor::Command::bare("query-balloon");
        let (pid, reply) = crate::monitor::ask_with_listener(&socket, &request)?;
        let bytes = reply["return"]["actual"].as_u64()?;
        (pid == self.seen.pid && self.seen.is_alive(context) && bytes > 0).then_some(bytes >> 20)
    }

    /// Read the current arguments of a previously identified VM without scanning all of /proc again.
    pub(crate) fn in_slot(context: &Context, seen: Seen, machine: &Machine) -> Option<Self> {
        let qemu = Self { seen, words: process_words(context, seen.pid)? };
        (seen.is_alive(context) && qemu.names_slot(context, context.slot) && qemu.runs(machine))
            .then_some(qemu)
    }

    fn ram_option(&self) -> Option<&str> {
        let pair = self.words.windows(2).find(|pair| pair[0] == b"-m")?;
        std::str::from_utf8(&pair[1]).ok()
    }

    /// Both automatic and tight starts can differ from the saved size.
    pub fn boot_ram_gib(&self) -> Option<u32> {
        if let Some(option) = self.ram_option() {
            let amount = option.split(',').next()?;
            return amount.strip_prefix("size=").unwrap_or(amount).strip_suffix('G')?.parse().ok();
        }
        let pair = self.words.windows(2).find(|pair| pair[0] == b"--memory-mb")?;
        let mib: u64 = std::str::from_utf8(&pair[1]).ok()?.parse().ok()?;
        u32::try_from(mib.div_ceil(1024)).ok().filter(|&gib| gib > 0)
    }

    /// Whether this running VM is a native `guesthouse-vmm` process rather than QEMU.
    pub fn is_native_vmm(&self) -> bool {
        is_native_vmm_words(&self.words)
    }

    /// Guest memory can grow beyond the boot allocation on a VM with a hot-add range.
    /// Native `guesthouse-vmm` processes have no `-m maxmem=` hot-add option and fall back to
    /// their boot RAM (`--memory-mb`).
    pub(crate) fn max_ram_gib(&self) -> Option<u32> {
        let boot = self.boot_ram_gib()?;
        let Some(option) = self.ram_option() else {
            return Some(boot);
        };
        let max = option.split(',').find_map(|field| field.strip_prefix("maxmem="));
        match max {
            Some(value) => Some(boot.max(value.strip_suffix('G')?.parse().ok()?)),
            None => Some(boot),
        }
    }

    /// Whether this is the VM of `machine`.
    pub fn runs(&self, machine: &Machine) -> bool {
        self.words.iter().any(|word| opens_disk(word, machine))
    }
}

/// Every running VM process of this install (QEMU or native `guesthouse-vmm`), oldest first, so a
/// VM comes before any child it has forked. A macOS guest runs on a QEMU of its own, which counts
/// as this install's too.
pub fn qemu_processes(context: &Context) -> Vec<Qemu> {
    let programs = [context.paths.qemu.clone(), crate::macos_part::file(&context.paths, MACOS_QEMU)];
    let noted_vmm: BTreeSet<u32> = slots::all()
        .filter_map(|slot| {
            verified_noted_pid(&context.processes, &context.paths.notes_folder(slot).join(VMM_NOTE_FILE))
        })
        .collect();
    let is_ours = |pid: u32, words: &Words| {
        if programs.iter().any(|program| words[0] == program.as_os_str().as_encoded_bytes()) {
            return true;
        }
        if noted_vmm.contains(&pid) {
            return true;
        }
        match process_exe_basename(&context.processes, pid) {
            Some(exe) => exe == NATIVE_VMM_BINARY,
            None => is_native_vmm_words(words),
        }
    };
    let of_pid = |pid| {
        let words = process_words(context, pid)?;
        if !is_ours(pid, &words) {
            return None;
        }
        Some(Qemu { seen: Seen::now(context, pid)?, words })
    };
    let mut found: Vec<Qemu> = pids(context).into_iter().filter_map(of_pid).collect();
    found.sort_by_key(|qemu| qemu.seen);
    leave_out_wrappers(&mut found);
    found
}

/// Where the VMM runs in bubblewrap, bubblewrap is the process the app started and noted, and stays beside
/// it. It was started first and has all of the VMM's words, but none of its threads and not its monitor, so
/// once the VMM itself is there it is the only one that counts.
fn leave_out_wrappers(found: &mut Vec<Qemu>) {
    let vmms: Vec<Words> =
        found.iter().filter(|qemu| qemu.is_native_vmm()).map(|q| q.words.clone()).collect();
    found.retain(|qemu| {
        qemu.is_native_vmm()
            || !vmms.iter().any(|vmm| qemu.words.len() > vmm.len() && qemu.words.ends_with(vmm))
    });
}

fn monitor_word(context: &Context, slot: Slot) -> Vec<u8> {
    let folder = context.paths.run_folder(slot);
    format!("unix:{}/{MAIN_SOCKET},", folder.display()).into_bytes()
}

fn names_slot(context: &Context, words: &Words, slot: Slot) -> bool {
    let folder = context.paths.run_folder(slot);
    let wanted = monitor_word(context, slot);
    let pid_file = folder.join(crate::vm_args::PID_FILE);
    let pid_file = pid_file.as_os_str().as_encoded_bytes();
    let run_dir = folder.as_os_str().as_encoded_bytes();
    let vmm_sock = folder.join(VMM_CONTROL_SOCKET);
    let vmm_sock = vmm_sock.as_os_str().as_encoded_bytes();
    let vmm_pid = folder.join(VMM_PID_FILE);
    let vmm_pid = vmm_pid.as_os_str().as_encoded_bytes();
    words
        .iter()
        .any(|word| word.starts_with(&wanted) || word == pid_file || word == vmm_sock || word == vmm_pid)
        || words.windows(2).any(|pair| pair[0] == b"--run-dir" && pair[1] == run_dir)
}

/// Finds all live managed `guesthouse-kosm-helper`, `guesthouse-nvfwd-worker`,
/// `guesthouse-virgl-worker`, and noted native `swtpm` processes for `slot`.
///
/// Prefers app-owned `(pid, start_time)` notes in `<notes>` and kernel-verified `/proc/<pid>/exe`
/// basename matching one of the managed worker binaries (falling back to cmdline argv[0] only when
/// `/proc/<pid>/exe` is unavailable in unit-test fake `/proc` trees, never trusting bare `comm`
/// alone).
pub fn kosm_helper_pids(context: &Context, slot: Option<Slot>) -> Vec<u32> {
    let slot = slot.unwrap_or(context.slot);
    let mut found = BTreeSet::new();

    // 1. Verified `(pid, start_time)` notes in the app-owned `<notes>` folder.
    let notes = context.paths.notes_folder(slot);
    for note_name in HELPER_PID_NOTES {
        if let Some(pid) = verified_noted_pid(&context.processes, &notes.join(note_name)) {
            found.insert(pid);
        }
    }

    // 2. Fallback scan of `/proc` for live managed helpers & GPU workers serving sockets in `<run>/`.
    let prefix = format!("{}/", context.paths.run_folder(slot).display()).into_bytes();
    for pid in pids(context) {
        if found.contains(&pid) || Seen::now(context, pid).is_none() {
            continue;
        }
        let Some(words) = process_words(context, pid) else { continue };
        let is_helper = match process_exe_basename(&context.processes, pid) {
            Some(exe) => is_managed_helper_binary(&exe),
            None => is_kosm_helper_words(&words) || is_gpu_worker_words(&words),
        };
        let serves_slot = words
            .windows(2)
            .any(|pair| (pair[0] == b"--socket" || pair[0] == b"--sock") && pair[1].starts_with(&prefix));
        if is_helper && serves_slot {
            found.insert(pid);
        }
    }
    found.into_iter().collect()
}

/// Finds a VM by its program and run folder.
pub fn qemu_pid(context: &Context, slot: Option<Slot>) -> Option<u32> {
    let slot = slot.unwrap_or(context.slot);
    qemu_processes(context).into_iter().find(|qemu| qemu.names_slot(context, slot)).map(|qemu| qemu.seen.pid)
}

/// The passt a jailed QEMU of this slot was started with, by the pid and start time the launcher
/// noted, so a pid the system has given to something else since isn't taken for it.
pub fn passt_pid(context: &Context, slot: Option<Slot>) -> Option<u32> {
    let pid_file = context.notes_folder(slot).join(crate::vm_args::PASST_PID_FILE);
    let noted = fs::read_to_string(&pid_file).ok()?;
    let (pid, started) = noted.trim().split_once(' ')?;
    let pid: u32 = pid.parse().ok()?;
    let stat = fs::read_to_string(context.processes.join(pid.to_string()).join("stat")).ok()?;
    let same = start_time(&stat).is_some_and(|time| time.to_string() == started);
    same.then_some(pid)
}

/// Each running VM, by slot number.
pub fn running_vms(context: &Context) -> BTreeMap<u8, Qemu> {
    let mut found = BTreeMap::new();
    for qemu in qemu_processes(context) {
        for slot in slots::all().filter(|slot| qemu.names_slot(context, *slot)) {
            found.entry(slot.number()).or_insert_with(|| qemu.clone());
        }
    }
    found
}

/// Each running VM's pid, by slot number.
pub fn running_slots(context: &Context) -> BTreeMap<u8, u32> {
    running_vms(context).into_iter().map(|(slot, qemu)| (slot, qemu.seen.pid)).collect()
}

/// The slot `machine` is running in, and its QEMU.
pub fn running_machine(context: &Context, machine: &Machine) -> Option<(u8, Qemu)> {
    running_vms(context).into_iter().find(|(_, qemu)| qemu.runs(machine))
}

/// Whether a QEMU seen at an earlier look is still running its VM. One that is ending has no words
/// left while its memory is given back, which takes a while for a VM's, and its VM has stopped.
pub fn still_running(context: &Context, qemu: Seen) -> bool {
    let has_words = process_words(context, qemu.pid).is_some_and(|words| !words[0].is_empty());
    has_words && qemu.is_alive(context)
}

/// Whether one of a VM's words opens this machine's disk: as a QEMU `-blockdev` node or `-drive`,
/// or as a `guesthouse-vmm` `--disk` / `--disk-spec` argument. In a drive, a comma after the name
/// ends it, unless it's doubled, when the name goes on and this is some other disk.
pub(crate) fn opens_disk(word: &[u8], machine: &Machine) -> bool {
    if machine.disk.is_empty() {
        return false;
    }
    let wanted = format!("file={},", qemu_value(&machine.disk)).into_bytes();
    let found = word.windows(wanted.len()).position(|part| part == wanted);
    found.is_some_and(|at| word.get(at + wanted.len()) != Some(&b','))
        || crate::vm_args::names_disk_file(word, &machine.disk)
        || is_noted_for(word, machine)
        || word == machine.disk.as_bytes()
        || disk_spec_opens_disk(word, &machine.disk)
}

fn disk_spec_opens_disk(word: &[u8], disk: &str) -> bool {
    if !word.starts_with(b"{") {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(word)
        .ok()
        .and_then(|value| value.get("path")?.as_str().map(|path| path == disk))
        .unwrap_or(false)
}

/// Whether this word is the note on a throwaway run's overlay, or on the drive of this PC the machine
/// starts from, which names the machine's own disk last.
fn is_noted_for(word: &[u8], machine: &Machine) -> bool {
    [crate::vm_args::THROWAWAY_MARK, crate::vm_args::SYSTEM_DRIVE_MARK]
        .iter()
        .any(|mark| word.ends_with(format!(",opaque={mark}{}", qemu_value(&machine.disk)).as_bytes()))
}

/// Whether another VM on this PC has a slot's memory. See [`crate::held_memory`]. A daemon of ours
/// for this slot doesn't count, as it holds the memory until it's told to stop.
pub fn memory_taken(context: &Context, slot: Option<Slot>) -> bool {
    let slot = slot.unwrap_or(context.slot);
    holders(context, slot).iter().any(|(pid, _)| !is_own_daemon(context, &pid.to_string(), slot))
}

/// Identifies what a VM left behind if the guest shut it down, as nothing cleaned up then: the
/// memory our daemon for the slot still holds, all pinned, or a file a version before the memfds
/// left in shared memory. Without QEMU either is stale unless a stop is just getting to it, so the
/// caller waits to see the same one again.
pub fn leftovers(context: &Context, slot: Option<Slot>) -> Option<u64> {
    let slot = slot.unwrap_or(context.slot);
    if context.second_instance()
        || qemu_pid(context, Some(slot)).is_some()
        || memory_taken(context, Some(slot))
    {
        return None;
    }
    let old_file = fs::metadata(context.paths.shared_file(OLD_RAM_FILE, slot)).ok().map(|found| found.ino());
    old_file.or_else(|| holders(context, slot).first().map(|(_, inode)| *inode))
}

/// Each slot's leftovers, by slot number, for this install to clear up. Another install's VM can be in
/// a slot too, so only the slots this one has run something in count. A task that's still going may
/// have just reserved the memory for a VM that's on its way.
pub fn all_leftovers(context: &Context) -> BTreeMap<u8, u64> {
    let ours = slots::all().filter(|slot| {
        task_path(context, Some(*slot)).exists() && !task_alive(context, &read_task(context, Some(*slot)))
    });
    ours.filter_map(|slot| Some((slot.number(), leftovers(context, Some(slot))?))).collect()
}

#[cfg(test)]
pub mod stand_in {
    use crate::context::Context;
    use crate::process_stat::stand_in::write_stat;
    use std::fs;

    /// A process with these words, and this file mapped. The lower its pid, the earlier it started.
    pub fn fake_process(context: &Context, pid: u32, words: &[&str], environment: &[&str], mapped: &str) {
        write_stat(context, pid, 'S', pid.into());
        let folder = context.processes.join(pid.to_string());
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("cmdline"), words.join("\0") + "\0").unwrap();
        fs::write(folder.join("environ"), environment.join("\0") + "\0").unwrap();
        fs::write(
            folder.join("maps"),
            format!("7f0000000000-7f0400000000 rw-s 00000000 00:1b 42 {mapped}\n"),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::fake_process;
    use super::*;
    use crate::testing::{Scratch, scratch_context};

    fn daemon_words(context: &Context) -> [String; 2] {
        [
            context.paths.binary("guesthouse-daemon").display().to_string(),
            context.paths.runtime.display().to_string(),
        ]
    }

    fn fake_daemon(context: &Context, pid: u32, slot: u8, mapped: &str) {
        let [program, base] = daemon_words(context);
        fake_process(context, pid, &[&program, &base], &[&format!("GUESTHOUSE_SLOT={slot}")], mapped);
    }

    #[test]
    fn passt_is_found_by_its_pid_and_only_if_it_started_when_noted() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let folder = context.notes_folder(None);
        fs::create_dir_all(&folder).unwrap();
        assert_eq!(passt_pid(&context, None), None);
        fs::write(folder.join(crate::vm_args::PASST_PID_FILE), "4242 987654\n").unwrap();
        assert_eq!(passt_pid(&context, None), None, "no such process");
        fake_process(&context, 4242, &["/usr/bin/passt", "--quiet"], &[], "");
        let stat = |started: u32| {
            format!("4242 (passt.avx2) S 1 4242 4242 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {started} 1 2")
        };
        let stat_file = context.processes.join("4242/stat");
        fs::write(&stat_file, stat(1_000_000)).unwrap();
        assert_eq!(passt_pid(&context, None), None, "a pid given to something else since");
        fs::write(&stat_file, stat(987_654)).unwrap();
        assert_eq!(passt_pid(&context, None), Some(4242));
        assert_eq!(passt_pid(&context, Some(slots::number(1))), None);
    }

    #[test]
    fn memory_held_by_another_vm_is_not_ours_to_clean_up() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (first, second) = (slots::first(), slots::number(1));
        let memory = context.paths.shared_file("ram", first);
        let memory_1 = context.paths.shared_file("ram", second);
        assert_eq!(leftovers(&context, Some(first)), None);
        assert!(!memory_taken(&context, Some(first)));
        fs::write(&memory, "").unwrap();
        let inode = fs::metadata(&memory).unwrap().ino();
        assert_eq!(leftovers(&context, Some(first)), Some(inode), "with no one holding it, it is a leftover");
        let text = memory.display().to_string();
        fake_daemon(&context, 100, 0, &text);
        assert_eq!(
            leftovers(&context, Some(first)),
            Some(inode),
            "our own daemon still holds it after a shutdown"
        );
        fake_process(
            &context,
            200,
            &["/mnt/other/guesthouse-daemon", "/mnt/other/run"],
            &["GUESTHOUSE_SLOT=0"],
            &text,
        );
        assert!(memory_taken(&context, Some(first)), "another install's daemon is another VM");
        assert_eq!(leftovers(&context, Some(first)), None);
        fs::remove_dir_all(context.processes.join("200")).unwrap();
        fs::write(&memory_1, "").unwrap();
        fake_daemon(&context, 201, 1, &memory_1.display().to_string());
        assert_eq!(leftovers(&context, Some(second)), Some(fs::metadata(&memory_1).unwrap().ino()));
        assert!(!memory_taken(&context, Some(first)), "slot 1's file must not count for slot 0");
        fake_daemon(&context, 202, 1, &text);
        assert!(memory_taken(&context, Some(first)), "and slot 1's daemon is no business of slot 0's memory");
        fs::remove_dir_all(context.processes.join("202")).unwrap();
        fake_process(&context, 300, &["/else/qemu", "-name", "gpupv"], &[], &format!("{text} (deleted)"));
        assert_eq!(leftovers(&context, Some(first)), None, "deleted or not, the name counts");
        assert!(all_leftovers(&context).is_empty(), "a slot this install never used is left alone");
        let task = task_path(&context, Some(second));
        fs::create_dir_all(task.parent().unwrap()).unwrap();
        fs::write(task, "{}").unwrap();
        let found = all_leftovers(&context);
        assert_eq!(
            found,
            BTreeMap::from([(1, fs::metadata(&memory_1).unwrap().ino())]),
            "each slot for itself"
        );
    }

    #[test]
    fn a_memfd_our_daemon_still_holds_is_a_leftover_and_anyone_elses_a_taken_slot() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let slot = slots::number(1);
        fake_daemon(&context, 100, 1, "/memfd:gpupv-iomem-1 (deleted)");
        assert!(!memory_taken(&context, Some(slot)));
        assert_eq!(leftovers(&context, Some(slot)), Some(42), "nothing else frees it once QEMU has gone");
        assert_eq!(leftovers(&context, Some(slots::first())), None);
        fake_process(&context, 200, &["/other/qemu"], &[], "/memfd:gpupv-ram-1 (deleted)");
        assert!(memory_taken(&context, Some(slot)), "another install's VM is in the slot");
        assert_eq!(leftovers(&context, Some(slot)), None);
    }

    #[test]
    fn a_second_instance_has_no_leftovers() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        fs::write(context.paths.shared_file("ram", slots::first()), "").unwrap();
        context.paths.own_run = Some(scratch.path("second"));
        assert_eq!(leftovers(&context, None), None);
    }

    #[test]
    fn a_vm_is_found_by_program_and_run_folder() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let qemu = context.paths.qemu.display().to_string();
        let socket = format!(
            "unix:{}/qmp.sock,server=on,wait=off",
            context.paths.run_folder(slots::number(2)).display()
        );
        fake_process(
            &context,
            50,
            &[&qemu, "-qmp", &socket, "-drive", "if=none,file=/d,,e,format=qcow2"],
            &[],
            "",
        );
        fake_process(&context, 51, &["/other/qemu", "-qmp", &socket], &[], "");
        assert_eq!(running_slots(&context), BTreeMap::from([(2, 50)]));
        assert_eq!(qemu_pid(&context, Some(slots::number(2))), Some(50));
        assert_eq!(qemu_pid(&context, None), None);
        let machine = Machine::new("x", "x", "/d,e", "/v");
        assert_eq!(
            running_machine(&context, &machine).map(|(slot, qemu)| (slot, qemu.seen.pid)),
            Some((2, 50))
        );
        assert!(running_machine(&context, &Machine::new("y", "y", "/d", "/v")).is_none());
    }

    #[test]
    fn a_macos_guest_on_its_own_qemu_is_found_too() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let qemu = crate::macos_part::file(&context.paths, MACOS_QEMU).display().to_string();
        let socket = format!(
            "unix:{}/qmp.sock,server=on,wait=off",
            context.paths.run_folder(slots::number(1)).display()
        );
        let disk = "id=disk,if=none,file=/m/mac/disk.qcow2,format=qcow2";
        fake_process(&context, 60, &[&qemu, "-drive", disk, "-qmp", &socket], &[], "");
        let mac = Machine::new("mac", "Mac", "/m/mac/disk.qcow2", "/m/mac/OVMF_VARS.fd");
        assert_eq!(running_machine(&context, &mac).map(|(slot, qemu)| (slot, qemu.seen.pid)), Some((1, 60)));
    }

    #[test]
    fn a_child_qemu_has_forked_is_not_taken_for_the_vm() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let qemu = context.paths.qemu.display().to_string();
        let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
        let words = [qemu.as_str(), "-qmp", &socket, "-drive", "file=/d,format=qcow2"];
        fake_process(&context, 500, &words, &[], "");
        // Pids are read as names, so this one comes first, and it started later.
        fake_process(&context, 1000, &words, &[], "");
        fake_process(&context, 9000, &words, &[], "");
        crate::process_stat::stand_in::write_stat(&context, 1000, 'R', 600);
        assert_eq!(running_slots(&context), BTreeMap::from([(0, 500)]));
        assert_eq!(qemu_pid(&context, None), Some(500));
        let machine = Machine::new("x", "x", "/d", "/v");
        assert_eq!(running_machine(&context, &machine).map(|(_, qemu)| qemu.seen.pid), Some(500));
    }

    #[test]
    fn a_qemu_seen_before_runs_until_its_words_go_or_it_ends() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        fake_process(&context, 500, &["anything"], &[], "");
        let seen = Seen::now(&context, 500).unwrap();
        assert!(still_running(&context, seen));
        fs::write(context.processes.join("500/cmdline"), "").unwrap();
        assert!(!still_running(&context, seen), "it's ending, and has given its words back");
        fake_process(&context, 500, &["anything"], &[], "");
        crate::process_stat::stand_in::write_stat(&context, 500, 'S', 900);
        assert!(!still_running(&context, seen), "the pid is another process's now");
    }

    #[test]
    fn a_qemu_that_has_ended_is_not_running() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let qemu = context.paths.qemu.display().to_string();
        let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
        fake_process(&context, 500, &[&qemu, "-qmp", &socket], &[], "");
        crate::process_stat::stand_in::write_stat(&context, 500, 'Z', 500);
        assert!(running_slots(&context).is_empty());
    }

    #[test]
    fn native_guesthouse_vmm_is_detected_with_exe_note_and_max_ram_gib() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let run0 = context.paths.run_folder(slots::first());
        let run1 = context.paths.run_folder(slots::number(1));
        let run2 = context.paths.run_folder(slots::number(2));
        let run3 = context.paths.run_folder(slots::number(3));

        // Slot 0: QEMU VM.
        let qemu = context.paths.qemu.display().to_string();
        let qmp0 = format!("unix:{}/qmp.sock,server=on", run0.display());
        fake_process(
            &context,
            100,
            &[&qemu, "-m", "8G", "-qmp", &qmp0, "-drive", "file=/vm/qemu.qcow2,format=qcow2"],
            &[],
            "",
        );

        // Slot 1: native `guesthouse-vmm` detected by cmdline argv[0] (fake `/proc` without `exe`).
        let vmm_sock1 = run1.join(VMM_CONTROL_SOCKET).display().to_string();
        fake_process(
            &context,
            200,
            &[
                "/usr/libexec/guesthouse/guesthouse-vmm",
                "--run-dir",
                run1.to_str().unwrap(),
                "--vmm-sock",
                &vmm_sock1,
                "--memory-mb",
                "16384",
                "--disk",
                "/vm/native.raw",
            ],
            &[],
            "",
        );

        // Slot 2: native `guesthouse-vmm` verified via `/proc/<pid>/exe` (even with custom argv[0]).
        let vmm_pid2 = run2.join(VMM_PID_FILE).display().to_string();
        fake_process(
            &context,
            300,
            &["/custom/launcher", "--pid-file", &vmm_pid2, "--memory-mb", "8192", "--disk", "/vm/exe.raw"],
            &[],
            "",
        );
        std::os::unix::fs::symlink(
            "/usr/libexec/guesthouse/guesthouse-vmm",
            context.processes.join("300/exe"),
        )
        .unwrap();

        // Slot 3: spoofed bare `comm == "guesthouse-vmm"` without matching argv[0], exe, or note is REJECTED.
        let vmm_pid3 = run3.join(VMM_PID_FILE).display().to_string();
        fake_process(
            &context,
            301,
            &["/usr/bin/sleep", "--pid-file", &vmm_pid3, "--disk", "/vm/spoof.raw"],
            &[],
            "",
        );
        fs::write(context.processes.join("301/comm"), "guesthouse-vmm\n").unwrap();

        // Spoofed argv[0] == `guesthouse-vmm` whose `/proc/<pid>/exe` is `/usr/bin/sleep` is REJECTED.
        fake_process(
            &context,
            302,
            &["/usr/libexec/guesthouse/guesthouse-vmm", "--pid-file", &vmm_pid3, "--disk", "/vm/spoof2.raw"],
            &[],
            "",
        );
        std::os::unix::fs::symlink("/usr/bin/sleep", context.processes.join("302/exe")).unwrap();

        assert_eq!(running_slots(&context), BTreeMap::from([(0, 100), (1, 200), (2, 300)]));
        assert_eq!(qemu_pid(&context, Some(slots::first())), Some(100));
        assert_eq!(qemu_pid(&context, Some(slots::number(1))), Some(200));
        assert_eq!(qemu_pid(&context, Some(slots::number(2))), Some(300));
        assert_eq!(qemu_pid(&context, Some(slots::number(3))), None);

        let native_machine = Machine::new("native", "Native", "/vm/native.raw", "/v");
        let (slot, found) = running_machine(&context, &native_machine).unwrap();
        assert_eq!((slot, found.seen.pid), (1, 200));
        assert!(found.is_native_vmm());
        assert_eq!(found.boot_ram_gib(), Some(16));
        assert_eq!(found.max_ram_gib(), Some(16), "native max_ram_gib must fall back to --memory-mb");

        // Running native VM must NOT block `startup_ram` sizing for another VM.
        let mut other = Machine {
            automatic_ram: true,
            ram_gib: 8,
            ..Machine::new("other", "Other", "/vm/other.raw", "/v")
        };
        other.kind = crate::machine::Kind::Windows;
        let other_budget = crate::startup_ram::for_start(&context, &other);
        assert!(other_budget.is_ok(), "running native VM must not block startup_ram: {other_budget:?}");

        let exe_machine = Machine::new("exe", "Exe", "/vm/exe.raw", "/v");
        assert_eq!(running_machine(&context, &exe_machine).map(|(s, q)| (s, q.seen.pid)), Some((2, 300)));
    }

    #[test]
    fn a_vmm_in_bubblewrap_is_the_vm_and_bubblewrap_is_only_until_the_vmm_is_there() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let run = context.paths.run_folder(slots::first());
        let sock = run.join(VMM_CONTROL_SOCKET).display().to_string();
        let vmm = ["/usr/libexec/guesthouse/guesthouse-vmm", "--vmm-sock", &sock, "--disk", "/vm/d.raw"];
        let mut wrapped = vec!["/usr/bin/bwrap", "--unshare-user", "--"];
        wrapped.extend(vmm);
        fake_process(&context, 500, &wrapped, &[], "");
        let stat = fs::read_to_string(context.processes.join("500/stat")).unwrap();
        let notes = context.paths.notes_folder(slots::first());
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join(VMM_NOTE_FILE), format!("500 {}\n", start_time(&stat).unwrap())).unwrap();
        assert_eq!(qemu_pid(&context, Some(slots::first())), Some(500));

        // Its child, which has the vCPUs' threads and answers on the socket.
        fake_process(&context, 501, &vmm, &[], "");
        assert_eq!(qemu_pid(&context, Some(slots::first())), Some(501));
        let machine = Machine::new("d", "D", "/vm/d.raw", "/v");
        assert_eq!(running_machine(&context, &machine).map(|(_, found)| found.seen.pid), Some(501));
        assert_eq!(qemu_processes(&context).len(), 1);
    }

    #[test]
    fn kosm_helper_processes_require_verified_note_exe_or_cmdline_never_bare_comm() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let run0 = context.paths.run_folder(slots::first());
        let run1 = context.paths.run_folder(slots::number(1));
        let notes0 = context.paths.notes_folder(slots::first());
        fs::create_dir_all(&notes0).unwrap();

        let net0 = run0.join("kosm-net.sock").display().to_string();
        let audio0 = run0.join("kosm-audio.sock").display().to_string();
        let fs0 = run0.join("kosm-fs.sock").display().to_string();
        let net1 = run1.join("kosm-net.sock").display().to_string();

        // 401: fake `/proc` without `exe`, matching `guesthouse-kosm-helper` cmdline -> ACCEPTED.
        fake_process(
            &context,
            401,
            &["/usr/libexec/guesthouse/guesthouse-kosm-helper", "net-helper", "--socket", &net0],
            &[],
            "",
        );
        // 402: bare truncated `comm == "guesthouse-kosm"` with unrelated argv[0] and no exe/note -> REJECTED.
        fake_process(&context, 402, &["/usr/bin/sleep", "sound-helper", "--sock", &audio0], &[], "");
        fs::write(context.processes.join("402/comm"), "guesthouse-kosm\n").unwrap();

        // 403: slot 1 helper must NOT match slot 0 (`.../run` vs `.../run-1`).
        fake_process(
            &context,
            403,
            &["/usr/libexec/guesthouse/guesthouse-kosm-helper", "net-helper", "--socket", &net1],
            &[],
            "",
        );

        // 404: custom argv[0] WITH kernel-verified `/proc/404/exe -> .../guesthouse-kosm-helper` -> ACCEPTED.
        fake_process(&context, 404, &["/custom/helper", "sound-helper", "--sock", &audio0], &[], "");
        std::os::unix::fs::symlink(
            "/usr/libexec/guesthouse/guesthouse-kosm-helper",
            context.processes.join("404/exe"),
        )
        .unwrap();

        // 405: spoofed argv[0] == `guesthouse-kosm-helper` whose `/proc/405/exe` is `/usr/bin/python3` -> REJECTED.
        fake_process(
            &context,
            405,
            &["/usr/libexec/guesthouse/guesthouse-kosm-helper", "fs-supervisor", "--socket", &fs0],
            &[],
            "",
        );
        std::os::unix::fs::symlink("/usr/bin/python3", context.processes.join("405/exe")).unwrap();

        // 406: verified via app-owned `(pid, start_time)` note in `<notes>/kosm-swtpm.pid` -> ACCEPTED.
        fake_process(&context, 406, &["/usr/bin/swtpm", "socket"], &[], "");
        fs::write(notes0.join(KOSM_SWTPM_PID_FILE), "406 406\n").unwrap();

        // 407: stale note whose start_time mismatches `/proc/407/stat` (PID recycled!) -> REJECTED.
        fake_process(&context, 407, &["/usr/bin/unrelated"], &[], "");
        fs::write(notes0.join(KOSM_USB_PID_FILE), "407 999999\n").unwrap();

        assert_eq!(kosm_helper_pids(&context, Some(slots::first())), vec![401, 404, 406]);
        assert_eq!(kosm_helper_pids(&context, Some(slots::number(1))), vec![403]);
        assert_eq!(kosm_helper_pids(&context, Some(slots::number(2))), Vec::<u32>::new());
    }

    #[test]
    fn gpu_workers_require_verified_note_exe_or_cmdline_never_bare_comm() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let run0 = context.paths.run_folder(slots::first());
        let run1 = context.paths.run_folder(slots::number(1));
        let notes0 = context.paths.notes_folder(slots::first());
        fs::create_dir_all(&notes0).unwrap();

        let nvfwd0 = run0.join("nvfwd.sock").display().to_string();
        let virgl0 = run0.join("virgl.sock").display().to_string();
        let nvfwd1 = run1.join("nvfwd.sock").display().to_string();

        // 501: verified via app-owned `<notes>/nvfwd.pid` `(pid, start_time)` -> ACCEPTED.
        fake_process(
            &context,
            501,
            &["/usr/libexec/guesthouse/guesthouse-nvfwd-worker", "--sock", &nvfwd0],
            &[],
            "",
        );
        fs::write(notes0.join(NVFWD_PID_FILE), "501 501\n").unwrap();

        // 502: verified via app-owned `<notes>/virgl.pid` `(pid, start_time)` -> ACCEPTED.
        fake_process(
            &context,
            502,
            &["/usr/libexec/guesthouse/guesthouse-virgl-worker", "--sock", &virgl0],
            &[],
            "",
        );
        fs::write(notes0.join(VIRGL_PID_FILE), "502 502\n").unwrap();

        // 503: custom argv[0] WITH kernel-verified `/proc/503/exe -> .../guesthouse-nvfwd-worker` -> ACCEPTED.
        fake_process(&context, 503, &["/custom/nvfwd", "--sock", &nvfwd0], &[], "");
        std::os::unix::fs::symlink(
            "/usr/libexec/guesthouse/guesthouse-nvfwd-worker",
            context.processes.join("503/exe"),
        )
        .unwrap();

        // 504: custom argv[0] WITH kernel-verified `/proc/504/exe -> .../guesthouse-virgl-worker` -> ACCEPTED.
        fake_process(&context, 504, &["/custom/virgl", "--sock", &virgl0], &[], "");
        std::os::unix::fs::symlink(
            "/usr/libexec/guesthouse/guesthouse-virgl-worker",
            context.processes.join("504/exe"),
        )
        .unwrap();

        // 505: spoofed argv[0] == `guesthouse-nvfwd-worker` whose `/proc/505/exe` is `/usr/bin/sleep` -> REJECTED.
        fake_process(
            &context,
            505,
            &["/usr/libexec/guesthouse/guesthouse-nvfwd-worker", "--sock", &nvfwd0],
            &[],
            "",
        );
        std::os::unix::fs::symlink("/usr/bin/sleep", context.processes.join("505/exe")).unwrap();

        // 506: spoofed argv[0] == `guesthouse-virgl-worker` whose `/proc/506/exe` is `/usr/bin/python3` -> REJECTED.
        fake_process(
            &context,
            506,
            &["/usr/libexec/guesthouse/guesthouse-virgl-worker", "--sock", &virgl0],
            &[],
            "",
        );
        std::os::unix::fs::symlink("/usr/bin/python3", context.processes.join("506/exe")).unwrap();

        // 507: bare truncated `comm == "guesthouse-nvfw"` with unrelated argv[0] -> REJECTED.
        fake_process(&context, 507, &["/usr/bin/sleep", "--sock", &nvfwd0], &[], "");
        fs::write(context.processes.join("507/comm"), "guesthouse-nvfw\n").unwrap();

        // 508: bare truncated `comm == "guesthouse-virg"` with unrelated argv[0] -> REJECTED.
        fake_process(&context, 508, &["/usr/bin/sleep", "--sock", &virgl0], &[], "");
        fs::write(context.processes.join("508/comm"), "guesthouse-virg\n").unwrap();

        // 509: slot 1 `guesthouse-nvfwd-worker` must NOT match slot 0 (`.../run/` vs `.../run-1/`).
        fake_process(
            &context,
            509,
            &["/usr/libexec/guesthouse/guesthouse-nvfwd-worker", "--sock", &nvfwd1],
            &[],
            "",
        );

        assert_eq!(kosm_helper_pids(&context, Some(slots::first())), vec![501, 502, 503, 504]);
        assert_eq!(kosm_helper_pids(&context, Some(slots::number(1))), vec![509]);

        // Recycled PID in `nvfwd.pid` (start_time mismatch) is REJECTED.
        let notes1 = context.paths.notes_folder(slots::number(1));
        fs::create_dir_all(&notes1).unwrap();
        fake_process(&context, 510, &["/usr/bin/unrelated"], &[], "");
        fs::write(notes1.join(NVFWD_PID_FILE), "510 999999\n").unwrap();
        // Symlinked `virgl.pid` note is REJECTED by O_NOFOLLOW.
        let spoof_note = scratch.write("spoof-virgl.pid", "510 510\n");
        std::os::unix::fs::symlink(&spoof_note, notes1.join(VIRGL_PID_FILE)).unwrap();
        assert_eq!(kosm_helper_pids(&context, Some(slots::number(1))), vec![509]);
    }
}
