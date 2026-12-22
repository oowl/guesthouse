//! Statistics from the session's memory records and the backend's engine counters.

use super::*;
use guesthouse_backend::SpaceId;
use guesthouse_messages::statistics::{
    ADAPTER, NODE, PROCESS_NODE, PROCESS_SEGMENT, PROCESS_SEGMENT_GROUP, SEGMENT,
};
use std::collections::HashMap;
use std::collections::HashSet;

const OTHER: u32 = 0x4000_3000;
const RESULT: usize = 8;

fn ask(session: &mut TestSession, kind: u32, process: u64, index: u32) -> Vec<u8> {
    let mut asked = message(Command::QueryStatistics, HEADER_SIZE + 0x328);
    set_u32(&mut asked, HEADER_SIZE, kind);
    set_u64(&mut asked, HEADER_SIZE + 0x10, process);
    set_u32(&mut asked, HEADER_SIZE + 0x320, index);
    send(session, &asked)
}

fn u64_of(reply: &[u8], at: usize) -> u64 {
    assert_eq!((status_of(reply), reply.len()), (SUCCESS, 0x310));
    u64_at(reply, RESULT + at).unwrap()
}

#[test]
fn the_adapter_has_two_segments_and_its_nodes() {
    let mut session = session();
    let reply = ask(&mut session, ADAPTER, 0, 0);
    assert_eq!(reply.len(), 0x310);
    assert_eq!(u32_at(&reply, RESULT), Ok(2));
    assert_eq!(u32_at(&reply, RESULT + 4), Ok(session.backend().facts().node_count));
}

#[test]
fn a_segment_says_its_size_and_what_is_held_in_it() {
    let mut session = session();
    allocate(&mut session, private(0x3000));
    session.backend_mut().spill_allowed = true;
    session.backend_mut().fail_next_allocation = true;
    allocate(&mut session, private(0x2000));
    let card = ask(&mut session, SEGMENT, 0, 0);
    assert_eq!(u64_of(&card, 0), session.config.limits.video_told);
    assert_eq!((u64_of(&card, 8), u32_at(&card, RESULT + 0x28)), (0x3000, Ok(0)));
    let system = ask(&mut session, SEGMENT, 0, 1);
    assert_eq!(u64_of(&system, 0), session.config.limits.system_budget);
    assert_eq!((u64_of(&system, 8), u32_at(&system, RESULT + 0x28)), (0x2000, Ok(1)));
    assert_eq!(ask(&mut session, SEGMENT, 0, 2), Status::INVALID_PARAMETER.0.to_le_bytes());
}

#[test]
fn a_process_is_told_what_it_holds_and_not_what_another_does() {
    let mut session = session();
    session.guest_pids.insert(PROCESS, 100);
    session.guest_pids.insert(OTHER, 200);
    allocate(&mut session, private(0x3000));
    // With no process named, it is the asker's.
    assert_eq!(u64_of(&ask(&mut session, PROCESS_SEGMENT, 0, 0), 0), 0x3000);
    assert_eq!(u64_of(&ask(&mut session, PROCESS_SEGMENT, u64::from(PROCESS), 0), 0), 0x3000);
    assert_eq!(u64_of(&ask(&mut session, PROCESS_SEGMENT, u64::from(OTHER), 0), 0), 0);
    let group = ask(&mut session, PROCESS_SEGMENT_GROUP, 0, 0);
    assert_eq!((u64_of(&group, 0), u64_of(&group, 0x10)), (session.config.limits.video_budget, 0x3000));
    assert_eq!(
        u64_of(&ask(&mut session, PROCESS_SEGMENT_GROUP, 0, 1), 0),
        session.config.limits.system_budget
    );
}

#[test]
fn a_process_nothing_here_knows_is_refused() {
    let mut session = session();
    let reply = ask(&mut session, PROCESS_SEGMENT, 0x1234, 0);
    assert_eq!(reply, Status::NOT_SUPPORTED.0.to_le_bytes());
    assert_eq!(session.statistics_refused, HashSet::from([Some(PROCESS_SEGMENT)]));
}

#[test]
fn the_other_kinds_are_refused_each_time_and_each_noted_once() {
    let mut session = session();
    for kind in [7, 7, 8, 40] {
        assert_eq!(status_of(&ask(&mut session, kind, 0, 0)), Status::NOT_SUPPORTED.0);
    }
    // A message too short to name a kind is refused like the rest.
    let reply = send(&mut session, &message(Command::QueryStatistics, HEADER_SIZE));
    assert_eq!(status_of(&reply), Status::NOT_SUPPORTED.0);
    assert_eq!(session.statistics_refused, HashSet::from([Some(7), Some(8), Some(40), None]));
}

#[test]
fn a_node_s_time_is_every_process_s_and_a_process_s_is_its_own() {
    let mut session = session();
    session.guest_pids.insert(PROCESS, 100);
    session.guest_pids.insert(OTHER, 200);
    session.spaces.insert(PROCESS, SpaceId(1));
    session.backend_mut().engine_times =
        Some(HashMap::from([((SpaceId(1), 0), 5_000), ((SpaceId(2), 0), 3_000), ((SpaceId(1), 1), 700)]));
    // The guest counts in ticks of 100 ns.
    assert_eq!(u64_of(&ask(&mut session, NODE, 0, 0), 0), 80);
    assert_eq!(u64_of(&ask(&mut session, PROCESS_NODE, 0, 0), 0), 50);
    assert_eq!(u64_of(&ask(&mut session, PROCESS_NODE, u64::from(PROCESS), 1), 0), 7);
    // A process with no address space has run nothing.
    assert_eq!(u64_of(&ask(&mut session, PROCESS_NODE, u64::from(OTHER), 0), 0), 0);
    let nodes = session.backend().facts().node_count;
    assert_eq!(ask(&mut session, NODE, 0, nodes), Status::INVALID_PARAMETER.0.to_le_bytes());
}

#[test]
fn shared_engine_counters_answer_node_queries_without_assigning_time_to_processes() {
    // These are the physical-adapter queries sent by the Windows desktop.
    const NODE2: u32 = 18;
    const PROCESS_NODE2: u32 = 19;
    let mut session = session();
    session.guest_pids.insert(PROCESS, 100);
    session.guest_pids.insert(OTHER, 200);
    session.spaces.insert(PROCESS, SpaceId(1));
    session.backend_mut().engine_times =
        Some(HashMap::from([((SpaceId(1), 0), 1_500), ((SpaceId(2), 0), 800), ((SpaceId(1), 1), 700)]));
    session.backend_mut().engine_totals_only = true;
    assert_eq!(u64_of(&ask(&mut session, NODE2, 0, 0), 0), 23);
    assert_eq!(u64_of(&ask(&mut session, NODE2, 0, 1 << 16), 0), 7);
    for kind in [PROCESS_NODE, PROCESS_NODE2] {
        assert_eq!(ask(&mut session, kind, 0, 0), Status::NOT_SUPPORTED.0.to_le_bytes());
        assert_eq!(u64_of(&ask(&mut session, kind, u64::from(OTHER), 0), 0), 0);
    }
    assert_eq!(u64_of(&ask(&mut session, NODE, 0, 0), 0), 23);
}

#[test]
fn a_node_s_time_does_not_go_back_when_a_process_ends() {
    let mut session = session();
    session.backend_mut().engine_times =
        Some(HashMap::from([((SpaceId(1), 0), 5_000), ((SpaceId(2), 0), 3_000)]));
    assert_eq!(u64_of(&ask(&mut session, NODE, 0, 0), 0), 80);
    session.backend_mut().engine_times.as_mut().unwrap().remove(&(SpaceId(1), 0));
    assert_eq!(u64_of(&ask(&mut session, NODE, 0, 0), 0), 80);
    *session.backend_mut().engine_times.as_mut().unwrap().get_mut(&(SpaceId(2), 0)).unwrap() = 4_000;
    assert_eq!(u64_of(&ask(&mut session, NODE, 0, 0), 0), 90);
}

#[test]
fn a_card_that_keeps_no_count_of_running_time_refuses_the_node_kinds() {
    let mut session = session();
    assert_eq!(ask(&mut session, NODE, 0, 0), Status::NOT_SUPPORTED.0.to_le_bytes());
    assert_eq!(ask(&mut session, PROCESS_NODE, 0, 0), Status::NOT_SUPPORTED.0.to_le_bytes());
}
