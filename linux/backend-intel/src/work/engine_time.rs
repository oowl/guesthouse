//! Running time for the guest's engine statistics. Linux xe reports one busy counter per
//! engine class for this DRM client. All this VM's address spaces use that same open file,
//! so it can answer for the machine, but cannot distinguish the guest's processes.

use super::{CardWork, engines};
use crate::protocol::nodes;
use crate::xe_query::Engine;
use guesthouse_backend::SpaceId;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// Reading xe's fdinfo walks every queue. A burst of node queries shares one reading.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(50);
const CLASSES: usize = Engine::COMPUTE as usize + 1;

#[derive(Default)]
pub(super) struct EngineTime {
    last_read: Option<Instant>,
    classes: [Tally; CLASSES],
}

struct Counters {
    busy: u64,
    total: u64,
    capacity: u32,
}

impl Counters {
    /// The units of the two cycle counts match. A missing capacity means one engine.
    fn read(text: &str, class: &str) -> Option<Self> {
        let mut busy = None;
        let mut total = None;
        let mut capacity = 1;
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else { continue };
            if key.strip_prefix("drm-cycles-") == Some(class) {
                busy = Some(value.trim().parse().ok()?);
            } else if key.strip_prefix("drm-total-cycles-") == Some(class) {
                total = Some(value.trim().parse().ok()?);
            } else if key.strip_prefix("drm-engine-capacity-") == Some(class) {
                capacity = value.trim().parse().ok()?;
            }
        }
        if capacity == 0 {
            return None;
        }
        Some(Self { busy: busy?, total: total?, capacity })
    }
}

#[derive(Default)]
struct Tally {
    previous: Option<(Instant, Counters)>,
    nanos: u64,
}

impl Tally {
    /// The same fraction of time as the host's card-share page, accumulated in nanoseconds.
    /// Use the GPU's matching total count, since the core frequency can change. The DRM usage
    /// ABI allows a busy count to dip and catch up, so retain its high-water mark.
    fn observe(&mut self, at: Instant, mut next: Counters) {
        if let Some((then, old)) = &self.previous
            && next.total >= old.total
            && next.capacity == old.capacity
        {
            next.busy = next.busy.max(old.busy);
            if next.total > old.total {
                let elapsed = at.saturating_duration_since(*then).as_nanos().min(u128::from(u64::MAX));
                let total = u128::from(next.total - old.total) * u128::from(next.capacity);
                let busy = u128::from(next.busy - old.busy);
                let ran = elapsed * busy.min(total) / total;
                self.nanos = self.nanos.saturating_add(ran as u64);
            }
        }
        // The first sample, a stopped or wrapped GPU clock, or a change of capacity starts
        // another interval without charging time for it.
        self.previous = Some((at, next));
    }
}

impl EngineTime {
    fn on_node(
        &mut self,
        engines: &[Engine],
        node: u32,
        now: Instant,
        read: impl FnOnce() -> Option<String>,
    ) -> Option<u64> {
        if !nodes::offered(node) {
            return None;
        }
        // Count each class once. Node 1 holds both video engines (including node 4), and
        // node 5 holds compute (also addressed as 13). Reserved nodes have no work.
        if matches!(node, 4 | 13) {
            return Some(0);
        }
        let Some(engine) = engines::for_node(engines, node) else { return Some(0) };
        if self.last_read.is_none_or(|at| now.saturating_duration_since(at) >= SAMPLE_INTERVAL) {
            self.last_read = Some(now);
            if let Some(text) = read() {
                for class in engines.iter().filter(|e| e.instance == 0) {
                    let Some(tally) = self.classes.get_mut(usize::from(class.class)) else { continue };
                    if let Some(counters) = Counters::read(&text, class.class_name()) {
                        tally.observe(now, counters);
                    }
                }
            }
        }
        // A missing first reading is unknown. A transient failure leaves the previous time
        // intact and the next good reading covers the whole gap.
        let tally = self.classes.get(usize::from(engine.class))?;
        tally.previous.as_ref().map(|_| tally.nanos)
    }
}

impl CardWork {
    pub(crate) fn engine_time(&mut self, space: Option<SpaceId>, node: u32) -> Option<u64> {
        if space.is_some() {
            return None;
        }
        let fd = self.xe.drm_fd()?.as_raw_fd();
        self.engine_time.on_node(&self.engines, node, Instant::now(), || {
            std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card;
    use crate::stage::Stage;
    use crate::work::testing;

    const SECOND: Duration = Duration::from_secs(1);

    fn sample(render: u64, video: u64, clock: u64) -> String {
        format!(
            "drm-driver:\txe\ndrm-cycles-rcs:\t{render}\ndrm-total-cycles-rcs:\t{clock}\n\
             drm-cycles-vcs:\t{video}\ndrm-total-cycles-vcs:\t{clock}\ndrm-engine-capacity-vcs:\t2\n\
             drm-cycles-ccs:\t0\ndrm-total-cycles-ccs:\t{clock}\n"
        )
    }

    #[test]
    fn all_nodes_share_a_sample_and_each_class_counts_once() {
        let mut engines = card::tests::lunar_lake().engines;
        engines.push(Engine { class: Engine::VIDEO_DECODE, instance: 1, gt: 1 });
        let mut time = EngineTime::default();
        let start = Instant::now();
        assert_eq!(time.on_node(&engines, 0, start, || Some(sample(30, 50, 500))), Some(0));
        let now = start + SECOND;
        let read = || Some(sample(55, 150, 600));
        assert_eq!(time.on_node(&engines, 0, now, read), Some(250_000_000));
        let mut cached = |node| time.on_node(&engines, node, now + SECOND / 100, || panic!("read again"));
        assert_eq!(cached(0), Some(250_000_000));
        assert_eq!(cached(1), Some(500_000_000));
        assert_eq!(cached(2), None, "no bcs count");
        for node in 3..nodes::COUNT {
            assert_eq!(cached(node), Some(0), "node {node}");
        }
        assert_eq!(cached(nodes::COUNT), None);
    }

    #[test]
    fn copy_enhance_and_compute_read_their_own_counts() {
        let mut engines = card::tests::lunar_lake().engines;
        engines.push(Engine { class: Engine::VIDEO_ENHANCE, instance: 0, gt: 1 });
        let mut time = EngineTime::default();
        let start = Instant::now();
        let first = "drm-cycles-bcs: 0\ndrm-total-cycles-bcs: 100\n\
                     drm-cycles-vecs: 0\ndrm-total-cycles-vecs: 100\n\
                     drm-cycles-ccs: 0\ndrm-total-cycles-ccs: 100\n";
        let second = "drm-cycles-bcs: 10\ndrm-total-cycles-bcs: 200\n\
                      drm-cycles-vecs: 20\ndrm-total-cycles-vecs: 200\n\
                      drm-cycles-ccs: 30\ndrm-total-cycles-ccs: 200\n";
        assert_eq!(time.on_node(&engines, 2, start, || Some(first.to_owned())), Some(0));
        let mut at = |node| time.on_node(&engines, node, start + SECOND, || Some(second.to_owned()));
        assert_eq!(at(2), Some(100_000_000));
        assert_eq!(at(3), Some(200_000_000));
        assert_eq!(at(5), Some(300_000_000));
        assert_eq!(at(13), Some(0));
    }

    #[test]
    fn missing_samples_are_not_zero_busy_counts() {
        let engines = card::tests::lunar_lake().engines;
        let mut time = EngineTime::default();
        let start = Instant::now();
        let mut at = |n: u32, sample| time.on_node(&engines, 0, start + SECOND * n, || sample);
        assert_eq!(at(0, None), None);
        assert_eq!(at(1, Some(sample(10, 0, 100))), Some(0));
        assert_eq!(at(2, Some(sample(20, 0, 200))), Some(100_000_000));
        assert_eq!(at(3, None), Some(100_000_000));
        assert_eq!(at(4, Some(sample(60, 0, 400))), Some(500_000_000));
    }

    #[test]
    fn an_idle_clock_a_dip_and_a_wrap_do_not_charge_extra_time() {
        let mut tally = Tally::default();
        let start = Instant::now();
        let mut at = |n: u32, busy, total| {
            tally.observe(start + SECOND * n, Counters { busy, total, capacity: 1 });
            tally.nanos
        };
        assert_eq!(at(0, 100, 500), 0);
        assert_eq!(at(1, 125, 600), 250_000_000);
        assert_eq!(at(2, 125, 600), 250_000_000);
        assert_eq!(at(3, 100, 700), 250_000_000);
        assert_eq!(at(4, 150, 800), 500_000_000);
        assert_eq!(at(5, 150, 5), 500_000_000);
        assert_eq!(at(6, 150, 105), 500_000_000);
        assert_eq!(at(7, u64::MAX, 205), 1_500_000_000);
    }

    #[test]
    fn a_new_clock_epoch_resets_the_busy_baseline_but_keeps_the_guest_total() {
        let mut tally = Tally::default();
        let start = Instant::now();
        let mut at = |n: u32, busy, total, capacity| {
            tally.observe(start + SECOND * n, Counters { busy, total, capacity });
            tally.nanos
        };
        assert_eq!(at(0, 200, 500, 1), 0);
        assert_eq!(at(1, 250, 600, 1), 500_000_000);
        assert_eq!(at(2, 0, 0, 1), 500_000_000);
        assert_eq!(at(3, 10, 100, 1), 600_000_000);
        assert_eq!(at(4, 0, 200, 2), 600_000_000);
        assert_eq!(at(5, 20, 300, 2), 700_000_000);
    }

    #[test]
    fn malformed_counts_and_zero_capacity_give_no_reading() {
        let text = sample(0, 0, 100);
        assert!(Counters::read(&text.replace("vcs:\t2", "vcs:\t0"), "vcs").is_none());
        assert!(Counters::read(&text.replace("rcs:\t0", "rcs:\t?"), "rcs").is_none());
        assert!(Counters::read("drm-cycles-rcs: 1\n", "rcs").is_none());
    }

    #[test]
    fn the_stand_in_has_no_drm_client_and_no_process_gets_the_shared_count() {
        let (mut work, _) = testing::work(Stage::Everything);
        assert_eq!(work.engine_time(None, 0), None);
        assert_eq!(work.engine_time(Some(SpaceId(1)), 0), None);
    }
}
