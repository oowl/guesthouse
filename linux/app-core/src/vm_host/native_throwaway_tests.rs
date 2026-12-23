//! A native throwaway run over more than one VM of the same task, as a start is that restarts the VM for a new
//! GPU identity.

use super::local::LocalHost;
use super::tests::{PRETEND_LIFE_SECONDS, end_pretend_program, pretend_net_helper};
use crate::machine::{Kind, Machine};
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::throwaway::{run_folder, set_throwaway};
use crate::vm_args::{Boot, VmPlan};
use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::thread;
use std::time::Duration;

/// Answers one start's question whether the VM runs, once the pretend VMM has made `ready`.
fn answer_once(socket: &Path, ready: &Path) {
    while !ready.exists() {
        thread::sleep(Duration::from_millis(5));
    }
    let _ = fs::remove_file(socket);
    let listener = UnixListener::bind(socket).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut String::new());
    let _ = stream
        .write_all(b"{\"ok\":true,\"running\":true,\"paused\":false,\"online_vcpus\":2,\"total_vcpus\":2}\n");
    fs::remove_file(ready).unwrap();
}

#[test]
fn a_native_throwaway_goes_on_within_a_task_and_starts_clean_in_the_next() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.paths.firmware.code_secure = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    let disk = scratch.write("machines/thr/disk.raw", vec![0u8; 64]);
    let vars = scratch.write("machines/thr/OVMF_VARS.fd", b"original-nvram");
    let mut machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        tpm: true,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("thr", "Throwaway", disk.to_str().unwrap(), vars.to_str().unwrap())
    };
    let tpm = machine.tpm_folder(&context).join("tpm2-00.permall");
    fs::create_dir_all(tpm.parent().unwrap()).unwrap();
    fs::write(&tpm, b"original-tpm").unwrap();
    machine.save(&context).unwrap();
    let identity = machine.folder(&context).join("gpu-identity.json");
    fs::write(&identity, "as installed").unwrap();
    set_throwaway(&context, &mut machine, true).unwrap();
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);

    let [net_pid, tpm_pid, vmm_pid, ready, seen] =
        ["net-pid", "swtpm-pid", "vmm-pid", "ready", "seen"].map(|name| scratch.path(name));
    let net_helper = pretend_net_helper(&scratch, &net_pid);
    // A TPM and a VMM that say what they find and change it in place.
    let helper = format!(
        r#"#!/bin/sh
[ "$1" = net-helper ] && exec {net} "$@"
for arg in "$@"; do
  [ "$prev" = --sock ] && sock="$arg"; [ "$prev" = --state-dir ] && state="$arg"; prev="$arg"
done
echo "$state $(cat "$state/tpm2-00.permall")" >> {seen}
echo mutated-tpm > "$state/tpm2-00.permall"
echo $$ > {pid}; touch "$sock"; exec sleep {PRETEND_LIFE_SECONDS}
"#,
        net = net_helper.display(),
        seen = seen.display(),
        pid = tpm_pid.display()
    );
    let vmm = format!(
        r#"#!/bin/sh
for arg in "$@"; do [ "$prev" = --vars ] && vars="$arg"; prev="$arg"; done
echo "$vars $(cat "$vars")" >> {seen}
readlink /proc/$$/fd/50 >> {seen}
wc -c < /proc/self/fd/50 >> {seen}
echo mutated-nvram > "$vars"; echo written >> /proc/self/fd/50
echo $$ > {pid}; touch {ready}; exec sleep {PRETEND_LIFE_SECONDS}
"#,
        seen = seen.display(),
        pid = vmm_pid.display(),
        ready = ready.display()
    );
    let binaries = NativeVmmBinaries {
        vmm: scratch.program("bin/guesthouse-vmm", &vmm),
        kosm_helper: Some(scratch.program("bin/guesthouse-kosm-helper", &helper)),
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let start = |task: &LocalHost| {
        let _ = fs::remove_file(&seen);
        thread::scope(|scope| {
            scope.spawn(|| answer_once(&plan.run_folder.join(VMM_CONTROL_SOCKET), &ready));
            task.start_with_resolution(&plan, &machine, None, Some(binaries.clone())).unwrap();
        });
        for pid in [&vmm_pid, &tpm_pid, &net_pid] {
            end_pretend_program(pid);
        }
        let said = fs::read_to_string(&seen).unwrap();
        said.lines().map(str::to_owned).collect::<Vec<_>>()
    };

    let folder = run_folder(&context, &machine).display().to_string();
    let clean = [format!("{folder}/tpm original-tpm"), format!("{folder}/vars.fd original-nvram")];
    let task = LocalHost::new(&context);
    let first = start(&task);
    assert_eq!(first[..2], clean);
    assert!(first[2].ends_with(" (deleted)") && first[2].contains("machines/thr/"), "{first:?}");
    assert_eq!(first[3], "0", "an empty file");

    fs::write(&identity, "as this run set it up").unwrap();
    let second = start(&task);
    assert_eq!(second[..2], [format!("{folder}/tpm mutated-tpm"), format!("{folder}/vars.fd mutated-nvram")]);
    assert_eq!(second[2..], [first[2].clone(), "8".to_owned()], "the same file, with what was written");
    assert_eq!(fs::read_to_string(&identity).unwrap(), "as this run set it up");

    drop(task);
    let next = start(&LocalHost::new(&context));
    assert_eq!(next[..2], clean);
    assert_eq!(next[3], "0");
    assert_eq!(fs::read_to_string(&identity).unwrap(), "as installed");
    assert_eq!(fs::read(&vars).unwrap(), b"original-nvram");
    assert_eq!(fs::read(&tpm).unwrap(), b"original-tpm");
    assert_eq!(fs::read(&disk).unwrap(), vec![0u8; 64]);
    let beside = fs::read_dir(disk.parent().unwrap()).unwrap().flatten().map(|entry| entry.file_name());
    let mut beside: Vec<_> = beside.collect();
    beside.sort();
    assert_eq!(beside, ["OVMF_VARS.fd", "disk.raw"], "nothing is left of any run");
}
