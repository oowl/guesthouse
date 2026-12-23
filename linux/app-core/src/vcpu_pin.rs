//! Puts each vCPU of a running QEMU on the host CPU its plan gave it ([`crate::pin_layout`]).
//!
//! QEMU says which of its threads runs which vCPU (`query-cpus-fast`), by the thread's number as
//! QEMU sees it. In a jail with its own process numbers that isn't the number this PC knows the
//! thread by, so each is looked up among QEMU's threads in `/proc`, whose `status` has both
//! (`NSpid`). `taskset` then moves the thread, as it put the whole of QEMU where it started.
//!
//! A running machine's vCPUs are moved again by [`crate::vcpu_move`].
//!
//! None of this may stop a start: a vCPU that can't be moved stays on the CPUs QEMU started on,
//! and the log says so.

use crate::context::Context;
use crate::host::cpu_list;
use crate::log::write_log;
use crate::machine::sorted_names;
use crate::monitor::Command as Qmp;
use crate::processes::qemu_pid;
use crate::vm_args::VmPlan;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

/// What a QEMU whose monitor didn't answer leaves unknown.
pub(crate) const NO_THREADS: &str = "QEMU's monitor did not say which threads its vCPUs are";

/// Each thread of a process: the number it has in its own namespace, and the one this PC has for it.
pub(crate) fn host_threads(tasks: &Path) -> BTreeMap<u64, u64> {
    let mut threads = BTreeMap::new();
    for name in sorted_names(tasks) {
        let Ok(host) = name.parse::<u64>() else { continue };
        let status = fs::read_to_string(tasks.join(&name).join("status")).unwrap_or_default();
        let inner = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .and_then(|numbers| numbers.split_whitespace().next_back()?.parse::<u64>().ok())
            // A kernel that doesn't say has no namespaces to tell apart.
            .unwrap_or(host);
        threads.insert(inner, host);
    }
    threads
}

/// Each vCPU in `answer` to `query-cpus-fast`, as its index in the guest and its thread as this PC
/// numbers it, in the order QEMU gave them. A vCPU whose thread isn't found is left out.
pub(crate) fn vcpu_threads(answer: &Value, threads: &BTreeMap<u64, u64>) -> Vec<(usize, u64)> {
    let cpus = answer["return"].as_array().map(Vec::as_slice).unwrap_or_default();
    cpus.iter()
        .filter_map(|cpu| {
            let index = usize::try_from(cpu["cpu-index"].as_u64()?).ok()?;
            Some((index, *threads.get(&cpu["thread-id"].as_u64()?)?))
        })
        .collect()
}

/// What to move where: the thread, as this PC numbers it, of each vCPU that has a CPU in `pins`,
/// and that CPU. A vCPU whose thread isn't found is left out.
fn moves(answer: &Value, pins: &[u32], threads: &BTreeMap<u64, u64>) -> Vec<(u64, u32)> {
    vcpu_threads(answer, threads)
        .into_iter()
        .filter_map(|(index, host)| Some((host, *pins.get(index)?)))
        .collect()
}

/// Lets a thread of this PC run on `cpus` only, as `taskset` takes them: `5`, or `8-15,24-31`.
pub(crate) fn taskset(thread: u64, cpus: &str) -> bool {
    let done = Command::new("taskset")
        .args(["-cp", cpus, &thread.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    done.is_ok_and(|status| status.success())
}

/// Pins the vCPUs of this slot's QEMU as `plan` has them, and writes what came of it to the log.
/// Does nothing for a plan with no pins.
pub fn pin(context: &Context, plan: &VmPlan) {
    if plan.vcpu_pins.is_empty() {
        return;
    }
    let said = match pinned(context, &plan.vcpu_pins) {
        Ok(()) => format!(
            "start: each of {} vCPUs has a CPU of its own ({}), {}; QEMU's own threads are on {}",
            plan.vcpu_pins.len(),
            cpu_list_in_order(&plan.vcpu_pins),
            if plan.thread_pairs { "two to a core" } else { "one to a core" },
            plan.pin.as_deref().unwrap_or("every CPU"),
        ),
        Err(why) => format!("start: the vCPUs were not pinned one by one: {why}"),
    };
    let _ = write_log(context, &said);
}

/// The CPUs as given, which for pairs is not in rising order: `0,8,1,9`.
pub(crate) fn cpu_list_in_order(cpus: &[u32]) -> String {
    let mut sorted = cpus.to_vec();
    sorted.sort_unstable();
    if sorted == cpus {
        return cpu_list(cpus);
    }
    cpus.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

fn pinned(context: &Context, pins: &[u32]) -> Result<(), String> {
    let answer = context.ask_monitor(None, &Qmp::bare("query-cpus-fast")).ok_or(NO_THREADS)?;
    let qemu = qemu_pid(context, None).ok_or("QEMU was not found")?;
    let threads = host_threads(&context.processes.join(qemu.to_string()).join("task"));
    let moves = moves(&answer, pins, &threads);
    if moves.len() != pins.len() {
        return Err(format!("{} of {} vCPU threads were found", moves.len(), pins.len()));
    }
    for (thread, cpu) in moves {
        if !taskset(thread, &cpu.to_string()) {
            return Err(format!("taskset could not move thread {thread} to CPU {cpu}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use serde_json::json;

    #[test]
    fn a_jailed_qemu_s_threads_are_found_by_the_number_qemu_knows_them_by() {
        let scratch = Scratch::new();
        scratch.write("task/4100/status", "Name:\tqemu\nNSpid:\t4100\t2\n");
        scratch.write("task/4107/status", "Name:\tCPU 0/KVM\nNSpid:\t4107\t9\n");
        scratch.write("task/4108/status", "Name:\tCPU 1/KVM\n");
        scratch.write("task/other/status", "NSpid:\t1\n");
        let threads = host_threads(&scratch.path("task"));
        assert_eq!(threads, BTreeMap::from([(2, 4100), (9, 4107), (4108, 4108)]));
    }

    #[test]
    fn a_real_thread_is_found_by_the_number_it_has_for_itself() {
        let named = |link: &str| -> Vec<u64> {
            let link = fs::read_link(link).unwrap();
            link.iter().filter_map(|part| part.to_str()?.parse().ok()).collect()
        };
        // `/proc/thread-self` gives the number in the namespace of this `/proc`, which is the test's own.
        let itself = named("/proc/thread-self")[1];
        let threads = host_threads(Path::new("/proc/self/task"));
        assert_eq!(threads.get(&itself), Some(&itself), "{threads:?}");
    }

    #[test]
    fn each_vcpu_goes_to_its_cpu_and_one_that_isn_t_found_is_left_out() {
        let threads = BTreeMap::from([(9, 4107), (10, 4108)]);
        let answer = json!({"return": [
            {"cpu-index": 1, "thread-id": 10},
            {"cpu-index": 0, "thread-id": 9},
            {"cpu-index": 2, "thread-id": 11},
            {"cpu-index": 3, "thread-id": 9},
        ]});
        assert_eq!(moves(&answer, &[0, 8, 1], &threads), [(4108, 8), (4107, 0)]);
        assert_eq!(moves(&json!({"error": {}}), &[0], &threads), []);
    }

    #[test]
    fn pairs_are_listed_in_the_guest_s_order() {
        assert_eq!(cpu_list_in_order(&[0, 1, 2, 3]), "0-3");
        assert_eq!(cpu_list_in_order(&[0, 8, 1, 9]), "0,8,1,9");
    }
}
