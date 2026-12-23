use super::*;
use crate::machine::Drive;
use guesthouse_daemon::guest_memory::window_base;

fn refused(context: &Context, words: &str) -> String {
    match said(context, words).1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{words:?} gave {other:?}"),
    }
}

/// Each word of QEMU's part of the output, which a person could paste into a script.
fn qemu_words(out: &str) -> Vec<String> {
    let after = out.split("\n# QEMU.\n").nth(1).expect("a QEMU part");
    let lines = after.lines().skip_while(|line| line.starts_with('#'));
    let lines = lines.take_while(|line| !line.is_empty() && !line.starts_with('#'));
    lines.flat_map(|line| line.trim_end_matches(" \\").split_whitespace().map(str::to_owned)).collect()
}

#[test]
fn a_windows_machine_gets_its_daemon_and_qemu_with_the_memory_in_files() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    let (out, result) = said(&context, "command win");
    assert_eq!(result, Ok(()));
    let ram = format!("{}/gpupv-ram.standalone", context.paths.shared_memory.display());
    let window = format!("{}/gpupv-window.standalone", context.paths.shared_memory.display());
    for wanted in [
        format!("GUESTHOUSE_RAM_FILE={ram}"),
        format!("GUESTHOUSE_WINDOW_FILE={window}"),
        "GUESTHOUSE_RAM=16G".to_owned(),
        "GUESTHOUSE_SLOT=0".to_owned(),
        format!("GUESTHOUSE_STORE={}", context.paths.store.display()),
        format!("rm -f {ram} {window}"),
    ] {
        assert!(out.lines().any(|line| line.trim_start().starts_with(&wanted)), "{wanted}\n{out}");
    }
    let daemon_at = out.find("guesthouse-daemon").unwrap();
    let wait_at = out.find("until [ -S").unwrap();
    let qemu_at = out.find("\n# QEMU.\n").unwrap();
    let stop_at = out.find("kill \"$daemon\"").unwrap();
    assert!(daemon_at < wait_at && wait_at < qemu_at && qemu_at < stop_at, "{out}");
}

#[test]
fn a_machine_on_an_intel_card_names_it_to_the_daemon() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "arc", "Arc", Kind::Windows);
    machine.use_windows_card(crate::gpu_maker::GpuMaker::Intel, "0000:00:02.0");
    machine.save(&context).unwrap();
    let (out, result) = said(&context, "command arc");
    assert_eq!(result, Ok(()));
    let named =
        out.lines().any(|line| line.contains("GUESTHOUSE_INTEL_CARD=") && line.contains("0000:00:02.0"));
    assert!(named && !out.contains("GUESTHOUSE_AMD_CARD"), "{out}");
}

/// Every word of the fixture that names no path is a word of the guest's machine, and must be there,
/// in the same order. The paths differ with the PC, and the two memory paths are what this changes.
#[test]
fn the_qemu_words_are_the_guests_machine_in_the_same_order() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    let words = qemu_words(&said(&context, "command win").0);
    let base = format!("{:#x}", window_base());
    // A printed command writes the serial log itself, with no pipe to hand QEMU.
    let handed = "-add-fd\nfd=56,set=56,opaque=guesthouse-serial:serial.log\n-chardev\n\
                  file,id=guest-serial,path=/dev/fdset/56,append=on\n-serial\nchardev:guest-serial\n";
    let fixture =
        include_str!("../../vm_args/gpu-arguments.txt").replace(handed, "-serial\nfile:/serial.log\n");
    let device_words = fixture
        .lines()
        .filter(|word| !word.contains('/') && *word != "-L")
        .map(|word| word.replace("0x10000000000", &base));
    let mut remaining = words.iter();
    for wanted in device_words {
        assert!(remaining.any(|word| *word == wanted), "{wanted} is missing or out of order in {words:?}");
    }
    let shared = context.paths.shared_memory.display();
    for (id, name, tail) in [("gpio", "window", "share=on"), ("ram0", "ram", "share=on,align=2M")] {
        let wanted = format!("mem-path={shared}/gpupv-{name}.standalone,{tail}");
        assert!(
            words
                .iter()
                .any(|word| word.starts_with(&format!("memory-backend-file,id={id},"))
                    && word.ends_with(&wanted)),
            "{wanted}"
        );
    }
    assert!(!words.iter().any(|word| word.contains("/proc/self/fd")), "nothing is handed over");
    assert!(!words.iter().any(|word| word.contains("guesthouse-jail") || word.contains("bwrap")));
    assert!(
        words
            .iter()
            .any(|word| word.starts_with("socket,id=gpv,path=")
                && word.ends_with("/vgpu.sock,reconnect-ms=500"))
    );
}

#[test]
fn a_tpm_is_a_step_of_its_own_before_the_daemon() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { tpm: true, ..make(&context, "win", "Win", Kind::Windows) };
    machine.save(&context).unwrap();
    let out = said(&context, "command win").0;
    let tpm_at = out.find("\nswtpm socket").unwrap();
    assert!(tpm_at < out.find("guesthouse-daemon").unwrap(), "{out}");
    assert!(out.contains("--tpm2") && out.contains("tpm.sock"), "{out}");
}

#[test]
fn a_plain_machine_prints_qemu_alone() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    let out = said(&context, "command work").0;
    assert!(out.contains("\n# QEMU.\n"), "{out}");
    for absent in ["guesthouse-daemon", "GUESTHOUSE_", "gpupv-", "until [ -S", "kill "] {
        assert!(!out.contains(absent), "{absent}\n{out}");
    }
    assert!(!qemu_words(&out).iter().any(|word| word.contains("gpupv-")));
}

#[test]
fn a_machine_that_cannot_be_started_this_way_says_why() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "ubu", "Ubu", Kind::Linux);
    let refusal = refused(&context, "command ubu");
    assert!(refusal.starts_with("Ubu is a Linux machine with a GPU, and command is for Windows machines"));
    Machine { installing: true, ..make(&context, "new", "New", Kind::Windows) }.save(&context).unwrap();
    assert!(refused(&context, "command new").contains("isn't installed yet"));
}

#[test]
fn nothing_is_started_or_made() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    let _ = said(&context, "command win");
    assert!(!context.paths.shared_memory.join("gpupv-ram.standalone").exists());
    assert!(!context.run_folder(None).exists());
}

#[test]
fn what_the_pc_lacks_is_noted_and_the_command_still_prints() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    let out = said(&context, "command win").0;
    assert!(out.lines().any(|line| line.starts_with("# Note: ")), "{out}");
    assert!(out.contains("guesthouse-daemon"));
}

#[test]
fn drives_are_opened_by_their_names_in_the_right_ports() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let drives = [Drive::new("ata-One"), Drive::new("ata-Two")];
    Machine { drives: drives.to_vec(), ..make(&context, "win", "Win", Kind::Windows) }
        .save(&context)
        .unwrap();
    let out = said(&context, "command win").0;
    let words = qemu_words(&out);
    let folder = context.drive_ids.display();
    for (number, id, port) in [(1, "ata-One", 3), (2, "ata-Two", 4)] {
        let node = format!(
            "driver=host_device,node-name=drive{number},filename={folder}/{id},cache.direct=on,discard=unmap"
        );
        let at = words.iter().position(|word| *word == node).expect(&node);
        assert_eq!(words[at - 1], "-blockdev");
        assert_eq!(words[at + 2], format!("ide-hd,bus=ahci.{port},drive=drive{number}"));
    }
    assert!(!out.contains("-add-fd") && !out.contains("fdset"), "{out}");
    assert!(out.contains("# Here nothing stops that: don't mount a drive while QEMU has it."));
}

#[test]
fn a_machine_with_no_drives_says_nothing_of_them() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "win", "Win", Kind::Windows);
    assert!(!said(&context, "command win").0.contains("mount a drive"));
}

#[test]
fn a_plain_machines_drive_is_by_name_too() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let drives = vec![Drive::new("ata-One")];
    Machine { drives, ..make(&context, "work", "Work", Kind::Plain) }.save(&context).unwrap();
    let out = said(&context, "command work").0;
    assert!(out.contains("filename="), "{out}");
    assert!(!out.contains("-add-fd") && out.contains("ata-One,cache.direct=on"), "{out}");
}

#[test]
fn partitions_are_only_for_a_qemu_the_app_starts() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let drives = vec![Drive::partitions("ata-One", vec!["aaaa-1".into()])];
    Machine { drives, ..make(&context, "work", "Work", Kind::Plain) }.save(&context).unwrap();
    let (out, result) = said(&context, "command work");
    let Err(Problem::Failed(Failure(text))) = result else { panic!("{result:?}: {out}") };
    assert!(text.contains("only a QEMU Guesthouse starts can have some of a drive's partitions"), "{text}");
}

#[test]
fn a_native_machine_gets_no_qemu_line() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let native = crate::vmm_backend::VmmBackend::Native;
    for (id, kind) in [("win", Kind::Windows), ("work", Kind::Plain)] {
        Machine { vmm_backend: native, ..make(&context, id, "Native", kind) }.save(&context).unwrap();
        assert!(refused(&context, &format!("command {id}")).starts_with("Native runs on the native backend"));
        assert_eq!(said(&context, &format!("command {id}")).0, "", "nothing is printed");
    }
}
