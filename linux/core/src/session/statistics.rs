//! Statistics a guest asks for (`D3DKMT_QUERYSTATISTICS`). On real hardware the guest's graphics
//! kernel keeps these itself. Here the memory lives on this side, so the kinds about memory are
//! answered from the session's own books, the time work has run on a node from the backend where
//! it keeps count, and the rest are refused.
//!
//! The guest is shown two segments, as a Windows PC with one card has: the card's own memory, and
//! system memory the card reaches. Each is a segment group of its own.

use super::Session;
use guesthouse_backend::{Backend, GuestMemory};
use guesthouse_messages::statistics::{
    ADAPTER, NODE, PROCESS_ADAPTER, PROCESS_NODE, PROCESS_SEGMENT, PROCESS_SEGMENT_GROUP,
    RUNNING_TIME_TICK_NANOS, SEGMENT, SegmentUse, StatisticsQuery, adapter_statistics, node_statistics,
    process_adapter_statistics, process_group_statistics, process_segment_statistics, segment_statistics,
};
use guesthouse_messages::wire::put_u32;
use guesthouse_messages::{MessageHeader, Status};

/// The card's own memory and system memory.
const SEGMENTS: u32 = 2;
const SYSTEM_SEGMENT: u32 = 1;

/// The kinds by number, as Microsoft's headers name them. Windows has later ones.
const KINDS: [&str; 20] = [
    "adapter",
    "process",
    "process and adapter",
    "segment",
    "process and segment",
    "node",
    "process and node",
    "screen",
    "process and screen",
    "process and segment group",
    "physical adapter",
    "adapter, by physical adapter",
    "segment, by physical adapter",
    "process and adapter, by physical adapter",
    "process and segment, by physical adapter",
    "process and segment group, by physical adapter",
    "segment use",
    "segment group use",
    "node, by physical adapter",
    "process and node, by physical adapter",
];
/// A guest picks the number, so only this many kinds are each said once in the log.
const MOST_KINDS_SAID: usize = 32;

impl<B: Backend, M: GuestMemory> Session<B, M> {
    pub(super) fn query_statistics(&mut self, message: &[u8], out: &mut Vec<u8>) {
        let Ok(query) = StatisticsQuery::parse(message) else {
            return self.refuse_statistics(message, "the message is too short", out);
        };
        log::debug!("statistics query {} index {:#x}", query.kind, query.index);
        let Some(query) = query.of_whole_adapter() else {
            return put_u32(out, Status::INVALID_PARAMETER.0);
        };
        let nodes = self.backend.facts().node_count;
        match query.kind {
            ADAPTER => adapter_statistics(SEGMENTS, nodes, u64::from(SEGMENTS), out),
            PROCESS_ADAPTER => process_adapter_statistics(SEGMENTS, nodes, out),
            SEGMENT if query.index < SEGMENTS => {
                segment_statistics(&self.segment_use(query.index, None), out)
            }
            PROCESS_SEGMENT | PROCESS_SEGMENT_GROUP if query.index < SEGMENTS => {
                let Some(process) = self.process_asked(message, &query) else {
                    return self.refuse_statistics(message, "the process isn't one known here", out);
                };
                let segment = self.segment_use(query.index, Some(process));
                if query.kind == PROCESS_SEGMENT {
                    process_segment_statistics(segment.held, out);
                } else {
                    process_group_statistics(segment.limit, segment.held, out);
                }
            }
            NODE | PROCESS_NODE if query.index < nodes => self.node_time(message, &query, out),
            SEGMENT | PROCESS_SEGMENT | PROCESS_SEGMENT_GROUP | NODE | PROCESS_NODE => {
                put_u32(out, Status::INVALID_PARAMETER.0)
            }
            _ => self.refuse_statistics(message, "that kind isn't kept here", out),
        }
    }

    /// How long work has run on a node: all of this guest's, or one process's.
    fn node_time(&mut self, message: &[u8], query: &StatisticsQuery, out: &mut Vec<u8>) {
        let node = query.index;
        let Some(all) = self.backend.engine_time(None, node) else {
            return self.refuse_statistics(message, "this card keeps no count of the time work runs", out);
        };
        if query.kind == NODE {
            return node_statistics(self.node_time_kept(node, all) / RUNNING_TIME_TICK_NANOS, out);
        }
        let Some(process) = self.process_asked(message, query) else {
            return self.refuse_statistics(message, "the process isn't one known here", out);
        };
        // A process without an address space has sent nothing. For a live space,
        // a shared device counter alone cannot say how long this process ran.
        let Some(&space) = self.spaces.get(&process) else {
            return node_statistics(0, out);
        };
        let Some(ran) = self.backend.engine_time(Some(space), node) else {
            return self.refuse_statistics(message, "no per-process engine time is available", out);
        };
        node_statistics(ran / RUNNING_TIME_TICK_NANOS, out);
    }

    /// A node's time with what ended processes ran still in it. The backend counts the spaces that
    /// are open, so its sum drops when one closes, and a guest that saw time go backwards would
    /// draw nonsense. What a drop took away is added back from then on.
    fn node_time_kept(&mut self, node: u32, now: u64) -> u64 {
        let (last, gone) = self.node_times.entry(node).or_insert((now, 0));
        *gone = gone.saturating_add(last.saturating_sub(now));
        *last = now;
        now.saturating_add(*gone)
    }

    /// A segment as a whole, with its size, or one process's part of it, with the process's
    /// budget in the segment's group.
    fn segment_use(&self, segment: u32, process: Option<u32>) -> SegmentUse {
        let shared = segment == SYSTEM_SEGMENT;
        let limits = self.config.limits;
        let limit = match (shared, process) {
            (true, _) => limits.system_budget,
            (false, None) => limits.video_told,
            (false, Some(_)) => self.video_budget_now(),
        };
        let (held, allocations) = self.memory_held(process, shared);
        SegmentUse { limit, held, allocations, shared }
    }

    /// The process a query is about: the one named, where it is a process of this guest's by the
    /// handle this side gave it, or the asker where none is named.
    fn process_asked(&self, message: &[u8], query: &StatisticsQuery) -> Option<u32> {
        if query.process == 0 {
            return MessageHeader::process_of(message).ok();
        }
        u32::try_from(query.process).ok().filter(|process| self.guest_pids.contains_key(process))
    }

    /// Says no, which is the honest answer for numbers nothing here keeps. A tool that polls would
    /// fill the log, so each kind refused is said once, with what the guest named.
    fn refuse_statistics(&mut self, message: &[u8], why: &str, out: &mut Vec<u8>) {
        let kind = StatisticsQuery::kind_of(message);
        if self.statistics_refused.len() < MOST_KINDS_SAID && self.statistics_refused.insert(kind) {
            let name = kind.and_then(|kind| KINDS.get(kind as usize)).copied().unwrap_or("not known");
            let (process, index) =
                StatisticsQuery::parse(message).map_or((0, 0), |query| (query.process, query.index));
            log::warn!(
                "the guest asked for statistics of kind {} ({name}), process {process:#x}, index {index}, \
                 and was refused: {why}",
                kind.map_or("none".to_owned(), |kind| kind.to_string())
            );
        }
        put_u32(out, Status::NOT_SUPPORTED.0);
    }
}
