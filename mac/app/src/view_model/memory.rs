// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Who holds the Mac's memory, for the memory card beside a machine's picture: this machine, the
//! other machines, and the system with every other app. The figures are the app's latest reading
//! (`App::telemetry`), taken off this thread; nothing is read here.

use guesthouse_core::telemetry::{MachineTelemetry, TelemetrySnapshot};
use guesthouse_ui::model::MemoryShareVm;

/// The Mac's memory as machine `id` finds it. `set_to` is what it is set to have, in MiB, while it
/// is off. `None` where a figure is missing: the card is left out rather than guessed at.
///
/// The figures come from different counters and need not add up: a machine's own counts pages the
/// Mac calls available, or has compressed. A machine's own figure is the surer one, so the system's
/// share gives way, and what is held never comes to more than the Mac has. What a machine that is
/// off is set to have is told as it is, more than the Mac has or not: the card warns of it.
pub fn share(reading: &TelemetrySnapshot, id: &str, set_to: Option<u64>) -> Option<MemoryShareVm> {
    let (total, available) = (reading.host_total_memory_bytes, reading.host_available_memory_bytes);
    // Both are 0 when macOS won't say.
    if total == 0 || available == 0 {
        return None;
    }
    let own = reading.machines.iter().find(|m| m.id == id).and_then(held);
    let machine = match set_to {
        Some(0) => return None,
        Some(mib) => mib,
        None => mib(own?.min(total)),
    };
    // A machine that has just been turned off may still hold some: it counts with nobody.
    let own = own.unwrap_or(0).min(total);
    let others = reading
        .machines
        .iter()
        .filter(|m| m.id != id)
        .filter_map(held)
        .fold(0, u64::saturating_add)
        .min(total - own);
    let used = total.saturating_sub(available);
    Some(MemoryShareVm {
        total: mib(total),
        host: mib(used.saturating_sub(own + others)),
        others: mib(others),
        machine,
    })
}

/// What `m` holds: its virtual machine and the process that draws for it. Nothing while neither
/// runs; `None` for one that runs and couldn't be read, whose memory then counts as the system's.
fn held(m: &MachineTelemetry) -> Option<u64> {
    if !m.running {
        return Some(0);
    }
    Some(m.held_bytes()?.saturating_add(m.graphics_memory_bytes.unwrap_or(0)))
}

fn mib(bytes: u64) -> u64 {
    bytes >> 20
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GiB in bytes, and in the card's MiB.
    const GB: u64 = 1 << 30;
    const CARD: u64 = 1 << 10;

    fn machine(id: &str, running: bool, resident: Option<u64>, graphics: Option<u64>) -> MachineTelemetry {
        MachineTelemetry {
            id: id.into(),
            name: id.into(),
            kind: "linux".into(),
            running,
            allocated_memory_mb: 16 * CARD,
            resident_memory_bytes: resident,
            guest_ram_resident_bytes: None,
            phys_footprint_bytes: None,
            graphics_memory_bytes: graphics,
            frames_published: None,
        }
    }

    fn on(id: &str, held: u64) -> MachineTelemetry {
        machine(id, true, Some(held), None)
    }

    fn reading(total: u64, available: u64, machines: Vec<MachineTelemetry>) -> TelemetrySnapshot {
        TelemetrySnapshot {
            host_total_memory_bytes: total,
            host_available_memory_bytes: available,
            host_cpu_count: 12,
            total_guest_allocated_mb: 0,
            total_guest_resident_bytes: 0,
            machines,
        }
    }

    #[test]
    fn a_running_machine_the_others_and_the_system_come_to_what_is_used() {
        let mut own = on("a", 10 * GB);
        own.graphics_memory_bytes = Some(2 * GB);
        let reading = reading(48 * GB, 20 * GB, vec![own, on("b", 4 * GB), on("c", GB)]);
        let share = share(&reading, "a", None).unwrap();
        let expected =
            MemoryShareVm { total: 48 * CARD, host: 11 * CARD, others: 5 * CARD, machine: 12 * CARD };
        assert_eq!(share, expected);
    }

    #[test]
    fn guest_ram_counted_once_goes_before_the_process_counter() {
        let mut own = machine("a", true, Some(20 * GB), Some(GB));
        own.guest_ram_resident_bytes = Some(10 * GB);
        let share = share(&reading(48 * GB, 28 * GB, vec![own]), "a", None).unwrap();
        assert_eq!((share.machine, share.host), (11 * CARD, 9 * CARD));
    }

    #[test]
    fn a_machine_that_is_off_shows_what_it_would_take() {
        let off = machine("a", false, None, None);
        let reading = reading(48 * GB, 30 * GB, vec![off, on("b", 6 * GB)]);
        let now = share(&reading, "a", Some(16 * CARD)).unwrap();
        let expected =
            MemoryShareVm { total: 48 * CARD, host: 12 * CARD, others: 6 * CARD, machine: 16 * CARD };
        assert_eq!(now, expected);
        // One made since the reading has its setting all the same, and more than the Mac has is said.
        assert_eq!(share(&reading, "new", Some(64 * CARD)).unwrap().machine, 64 * CARD);
        // It is just off: what it still held is not the system's.
        let ending = super::tests::reading(48 * GB, 30 * GB, vec![on("a", 8 * GB), on("b", 6 * GB)]);
        assert_eq!(share(&ending, "a", Some(16 * CARD)).unwrap().host, 4 * CARD);
    }

    #[test]
    fn what_was_not_read_is_not_made_up() {
        let unread = machine("a", true, None, Some(GB));
        assert_eq!(share(&reading(0, 20 * GB, vec![on("a", GB)]), "a", None), None);
        assert_eq!(share(&reading(48 * GB, 0, vec![on("a", GB)]), "a", None), None);
        assert_eq!(share(&reading(48 * GB, 20 * GB, vec![unread.clone()]), "a", None), None);
        assert_eq!(share(&reading(48 * GB, 20 * GB, Vec::new()), "a", None), None);
        assert_eq!(share(&reading(48 * GB, 20 * GB, Vec::new()), "a", Some(0)), None);
        // Another machine that couldn't be read is with the system, not lost.
        let other = share(&reading(48 * GB, 20 * GB, vec![unread, on("b", GB)]), "b", None).unwrap();
        assert_eq!((other.others, other.host), (0, 27 * CARD));
        // It was on its way up when the Mac was read: it held nothing yet.
        let starting = reading(48 * GB, 20 * GB, vec![machine("a", false, None, None)]);
        assert_eq!(share(&starting, "a", None).unwrap().machine, 0);
    }

    #[test]
    fn figures_that_do_not_add_up_stay_between_nothing_and_the_whole() {
        let amounts = [0, 1, GB - 1, 7 * GB, 48 * GB, 49 * GB, 900 * GB, u64::MAX];
        for available in amounts {
            for own in amounts {
                for other in amounts {
                    let machines = vec![on("a", own), on("b", other), on("c", other)];
                    let reading = reading(48 * GB, available, machines);
                    for set_to in [None, Some(16 * CARD)] {
                        let Some(share) = share(&reading, "a", set_to) else {
                            assert_eq!(available, 0);
                            continue;
                        };
                        let holds = if set_to.is_none() { share.machine } else { 0 };
                        assert_eq!(share.total, 48 * CARD);
                        assert!(share.host + share.others + holds <= share.total, "{share:?}");
                    }
                }
            }
        }
        // A machine's own figure stands; the system's gives way to it.
        let more = reading(48 * GB, 28 * GB, vec![on("a", 24 * GB)]);
        let share = share(&more, "a", None).unwrap();
        assert_eq!((share.host, share.machine), (0, 24 * CARD));
    }
}
