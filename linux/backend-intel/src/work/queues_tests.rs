use super::*;
use crate::protocol::command_header::tests::compact as compact_header;
use crate::stage::Stage;
use crate::work::testing::{Pages, Rig, WorkBuilder, map_request};
use crate::xe::abi;
use crate::xe::fake::Call;

/// A space with a batch of one store, then the end, and the fence block: [`Rig::new`].
fn ready(stage: Stage) -> Rig {
    let mut rig = Rig::new(stage);
    let mut dwords = batch::store_qword(rig.data_address() + 0x40, 0xC0FFEE).to_vec();
    dwords.push(batch::BATCH_END);
    rig.write_batch(&dwords);
    rig
}

#[test]
fn a_batch_that_ends_runs_and_the_card_writes_the_guests_fence() {
    let mut rig = ready(Stage::Everything);
    let work = rig.submission(1, 7);
    let start = rig.start(&work);
    let WorkStart::Started { doorbell, work: 1 } = start else { panic!("{start:?}") };
    assert!(rig.xe.calls_named("exec").is_empty(), "nothing is sent before the doorbell");
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::Rung);
    let Some(Call::Exec { batch, syncs, .. }) = rig.xe.calls_named("exec").pop() else { panic!() };
    assert_eq!(batch, rig.batch_address());
    // The last bind is waited for, the guest's fence is the user fence, and the queue's own
    // timeline is signalled.
    assert!(matches!(syncs[0], Sync::After { .. }));
    assert_eq!(syncs[1], Sync::UserFence { address: rig.fence_gpu_address(), value: 7 });
    assert!(matches!(syncs[2], Sync::Signal { point: 1, .. }));
    assert_eq!(rig.fence(), 7, "written by the card, not by the host");
    assert_eq!(rig.data_qword(0x40), 0xC0FFEE);
    rig.poll();
    assert!(!rig.work.space_failed(rig.space));
    assert!(rig.host.written.is_empty(), "the host stood in for nothing");
}

#[test]
fn a_queue_gets_one_xe_queue_on_its_nodes_engine_at_its_first_work() {
    let mut rig = ready(Stage::Everything);
    for value in 1..=3 {
        let work = rig.submission(1, value);
        let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
        rig.work.ring_doorbell(doorbell).unwrap();
    }
    let made = rig.xe.calls_named("create_queue");
    assert_eq!(made.len(), 1);
    let Call::CreateQueue { engine, .. } = &made[0] else { panic!() };
    assert_eq!(engine.class, crate::xe_query::Engine::COMPUTE, "node 5");
    assert_eq!(rig.fence(), 3);
    rig.work.close_queue(1);
    assert_eq!(rig.work.live_queues(), 0);
    assert_eq!(rig.xe.calls_named("destroy_queue").len(), 1);
}

#[test]
fn work_that_may_not_run_or_that_the_stage_leaves_out_is_finished_unrun() {
    let mut rig = ready(Stage::Compute);
    let mut work = rig.submission(1, 1);
    work.may_run = false;
    assert_eq!(rig.start(&work), WorkStart::Finished);
    let mut work = rig.submission(1, 1);
    work.queue_failed = true;
    assert_eq!(rig.start(&work), WorkStart::Finished);
    // Direct3D 12's context type, at the stage that runs compute only.
    let work = rig.submission(1, 1).context_type(7);
    assert_eq!(rig.start(&work), WorkStart::Finished);
    // A context's submission names no commands yet.
    let mut work = rig.submission(1, 1);
    work.commands = None;
    assert_eq!(rig.start(&work), WorkStart::Finished);
    assert!(rig.xe.calls_named("create_queue").is_empty() && rig.xe.calls_named("exec").is_empty());
    let work = rig.submission(1, 1);
    assert!(matches!(rig.start(&work), WorkStart::Started { .. }), "OpenCL's does run");
}

#[test]
fn a_batch_of_no_bytes_runs_nothing_and_does_not_stop_its_queue() {
    // As Direct3D 12's copy queue sends it: node 2, no address, no length.
    let mut rig = ready(Stage::Everything);
    let mut work = rig.submission(1, 1);
    work.commands = Some(CommandBuffer { address: 0, length: 0 });
    assert_eq!(rig.start(&work), WorkStart::Finished);
    assert!(rig.xe.calls_named("create_queue").is_empty() && rig.xe.calls_named("exec").is_empty());
}

#[test]
fn a_batch_of_no_bytes_behind_a_run_brings_its_fence_up_after_it() {
    let mut rig = ready(Stage::Everything);
    rig.write_batch(&[batch::BATCH_END]);
    let WorkStart::Started { doorbell, .. } = rig.start(&rig.submission(1, 1)) else { panic!() };
    let mut empty = rig.submission(1, 2);
    empty.commands = Some(CommandBuffer { address: 0, length: 0 });
    let WorkStart::Started { doorbell: waiting, .. } = rig.start(&empty) else {
        panic!("it waits for the run before it")
    };
    rig.work.ring_doorbell(doorbell).unwrap();
    assert_eq!(rig.work.ring_doorbell(waiting).unwrap(), Doorbell::Rung);
    rig.poll_later();
    assert_eq!(rig.fence(), 2);
}

#[test]
fn a_submission_the_kernel_driver_would_refuse_stops_its_queue() {
    let mut rig = ready(Stage::Everything);
    let mut work = rig.submission(1, 1);
    work.private.truncate(100);
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "no header's size");
    let work = rig.submission(1, 1).patch_list();
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    let mut work = rig.submission(1, 1);
    work.node = 9;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "a node with no engine");
    assert!(rig.xe.calls_named("exec").is_empty());
}

#[test]
fn a_batch_that_is_not_mapped_or_does_not_end_is_refused_before_xe_sees_it() {
    let mut rig = ready(Stage::Everything);
    let mut work = rig.submission(1, 1);
    work.commands = Some(CommandBuffer { address: 0x9_0000_0000, length: 64 });
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "nothing is mapped there");
    let mut work = rig.submission(1, 1);
    work.commands = Some(CommandBuffer { address: rig.batch_address() + 0x1000 - 8, length: 64 });
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "it runs past its mapping's end");
    rig.write_batch(&[0x7A00_0004, 0x1234, 0x5678]);
    let work = rig.submission(1, 1);
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "no end");
    assert!(rig.xe.calls_named("create_queue").is_empty());
}

#[test]
fn a_batch_in_guest_pages_is_read_through_the_core() {
    let mut rig = ready(Stage::Everything);
    // The data pages are guest pages: put a batch there.
    let dwords = [batch::NOOP, batch::BATCH_END];
    rig.write_data(0x800, &batch::bytes(&dwords));
    let mut work = rig.submission(1, 1);
    work.commands = Some(CommandBuffer { address: rig.data_address() + 0x800, length: 8 });
    assert!(matches!(rig.start(&work), WorkStart::Started { .. }));
    rig.write_data(0x800, &batch::bytes(&[batch::NOOP, batch::NOOP]));
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
}

#[test]
fn a_full_queue_is_not_yet_and_the_same_doorbell_rings_again() {
    let mut rig = ready(Stage::Everything);
    let work = rig.submission(1, 4);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.xe.fail("exec", libc::EAGAIN);
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::NotYet);
    assert_eq!(rig.fence(), 0);
    rig.xe.heal();
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::Rung);
    assert_eq!(rig.fence(), 4);
    assert!(rig.work.ring_doorbell(doorbell).is_err(), "sent once");
}

#[test]
fn a_cancelled_submission_fails_its_process_and_another_refusal_only_the_call() {
    let mut rig = ready(Stage::Everything);
    let work = rig.submission(1, 1);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.xe.fail("exec", libc::EINVAL);
    assert!(rig.work.ring_doorbell(doorbell).is_err());
    assert!(!rig.work.space_failed(rig.space), "a refusal that is our own fault bans nothing");
    let work = rig.submission(1, 2);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.xe.fail("exec", libc::ECANCELED);
    assert!(rig.work.ring_doorbell(doorbell).is_err());
    assert!(rig.work.space_failed(rig.space));
    rig.xe.heal();
    let work = rig.submission(1, 3);
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "nothing more of this process runs");
}

#[test]
fn a_run_xe_ended_early_is_stood_in_for_and_a_banned_queue_fails_only_its_own_process() {
    let mut rig = ready(Stage::Everything);
    let other = rig.second_space();
    rig.xe.hold_runs();
    let work = rig.submission(1, 9);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    rig.poll();
    assert!(rig.host.written.is_empty(), "still running: nothing to stand in for");
    rig.xe.lose_held_runs();
    rig.poll();
    assert_eq!(rig.host.written, [(rig.fence_guest_address(), 9)], "the host wrote the fence");
    assert_eq!(rig.fence(), 9);
    assert!(rig.work.space_failed(rig.space));
    let work = rig.submission(1, 10);
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    // Another process of the same guest goes on.
    assert!(!rig.work.space_failed(other));
    let work = rig.submission_in(other, 2, 1);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::Rung);
}

#[test]
fn a_batch_that_faults_is_found_the_same_way() {
    let mut rig = Rig::new(Stage::Everything);
    let mut dwords = batch::store_qword(0x9_0000_0000, 1).to_vec();
    dwords.push(batch::BATCH_END);
    rig.write_batch(&dwords);
    let work = rig.submission(1, 5);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    assert_eq!(rig.fence(), 0, "the card wrote no fence");
    rig.poll();
    assert_eq!(rig.fence(), 5);
    assert!(rig.work.space_failed(rig.space));
    assert_eq!(rig.xe.faults(), [0x9_0000_0000]);
}

#[test]
fn a_fence_that_is_not_mapped_is_written_by_the_host_when_the_run_ends() {
    let mut rig = ready(Stage::Everything);
    let mut work = rig.submission(1, 6);
    work.fence_gpu_address = 0x8_0000_0000;
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    let Some(Call::Exec { syncs, .. }) = rig.xe.calls_named("exec").pop() else { panic!() };
    assert!(!syncs.iter().any(|sync| matches!(sync, Sync::UserFence { .. })));
    rig.poll();
    assert_eq!(rig.fence(), 6);
    assert!(!rig.work.space_failed(rig.space), "the run went through: nothing was banned");
}

#[test]
fn runs_are_looked_at_no_more_often_than_every_fifty_milliseconds() {
    let mut rig = ready(Stage::Everything);
    let work = rig.submission(1, 1);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.xe.hold_runs();
    rig.work.ring_doorbell(doorbell).unwrap();
    let now = Instant::now();
    rig.work.poll(&mut rig.host, now);
    rig.work.poll(&mut rig.host, now + Duration::from_millis(10));
    assert_eq!(rig.xe.calls_named("point_reached").len(), 1);
    rig.work.poll(&mut rig.host, now + Duration::from_millis(60));
    assert_eq!(rig.xe.calls_named("point_reached").len(), 2);
}

#[test]
fn a_run_counts_as_on_the_card_until_its_timeline_says_it_ended() {
    let mut rig = ready(Stage::Everything);
    rig.xe.hold_runs();
    let work = rig.submission(1, 9);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    assert_eq!(rig.work.runs_sent(), 1);
    assert_eq!(rig.work.runs_ended(), 0);
    rig.xe.release_runs();
    assert_eq!(rig.work.runs_ended(), 1);
}

#[test]
fn a_closed_queues_runs_count_until_they_end() {
    let mut rig = ready(Stage::Everything);
    rig.xe.hold_runs();
    let work = rig.submission(1, 9);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    rig.work.close_queue(1);
    assert_eq!(rig.work.live_queues(), 0);
    assert_eq!(rig.work.runs_ended(), 0, "xe may still be running it");
    assert!(rig.xe.calls_named("destroy_syncobj").is_empty(), "its timeline is still asked about");
    rig.xe.release_runs();
    assert_eq!(rig.work.runs_ended(), 1);
    assert_eq!(rig.xe.calls_named("destroy_syncobj").len(), 1);
}

#[test]
fn a_failed_spaces_runs_count_until_they_end() {
    let mut rig = ready(Stage::Everything);
    rig.xe.hold_runs();
    let work = rig.submission(1, 9);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    rig.work.fail_space(rig.space, "a test");
    assert_eq!(rig.start(&rig.submission(1, 10)), WorkStart::QueueFailed);
    assert_eq!(rig.work.runs_ended(), 0);
    rig.xe.release_runs();
    assert_eq!(rig.work.runs_ended(), 1);
}

/// A ring as Intel's compute driver submits it: work, then a semaphore wait, and no end.
fn ring(rig: &mut Rig) {
    let mut dwords = batch::store_qword(rig.data_address() + 0x40, 0xBEEF).to_vec();
    dwords.extend([batch::SEMAPHORE_WAIT_HEADER | 1 << 15 | 1 << 12, 1, 0x4000_1000, 0, 0]);
    rig.write_batch(&dwords);
}

#[test]
fn a_ring_runs_on_a_long_running_queue_and_its_fence_is_for_when_it_ends() {
    let mut rig = Rig::new(Stage::Everything);
    ring(&mut rig);
    let work = rig.submission(1, 3);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::RungToStay);
    let Some(Call::Exec { queue, syncs, .. }) = rig.xe.calls_named("exec").pop() else { panic!() };
    assert_eq!(
        syncs,
        [Sync::UserFence { address: rig.fence_gpu_address(), value: 3 }],
        "the card writes the fence after the batch, and nothing is signalled"
    );
    assert_eq!(rig.fence(), 0, "a parked ring has not reached it");
    let Some(Call::CreateQueue { vm, .. }) = rig.xe.calls_named("create_queue").pop() else { panic!() };
    assert_eq!(rig.xe.vm_flags(vm), Some(abi::VM_LONG_RUNNING));
    assert_eq!(rig.data_qword(0x40), 0xBEEF, "the work before the wait ran");
    rig.poll();
    assert!(!rig.work.space_failed(rig.space) && rig.host.written.is_empty());
    // xe bans the ring's queue: the host stands in at the fence and the process stops.
    rig.xe.ban(queue);
    rig.poll_later();
    assert_eq!(rig.host.written, [(rig.fence_guest_address(), 3)]);
    assert!(rig.work.space_failed(rig.space));
}

#[test]
fn a_ring_whose_fence_is_not_mapped_runs_with_none() {
    let mut rig = Rig::new(Stage::Everything);
    ring(&mut rig);
    let mut work = rig.submission(1, 3);
    work.fence_gpu_address = 0x8_0000_0000;
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::RungToStay);
    let Some(Call::Exec { syncs, .. }) = rig.xe.calls_named("exec").pop() else { panic!() };
    assert!(syncs.is_empty(), "{syncs:?}");
}

#[test]
fn a_ring_xe_refuses_with_a_fence_is_sent_again_with_none() {
    let mut rig = Rig::new(Stage::Everything);
    ring(&mut rig);
    let work = rig.submission(1, 3);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.xe.fail_call(rig.xe.calls().len(), libc::EOPNOTSUPP);
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::RungToStay);
    let execs = rig.xe.calls_named("exec");
    let [Call::Exec { syncs: first, .. }, Call::Exec { syncs: second, .. }] = &execs[..] else {
        panic!("{execs:?}")
    };
    assert!(!first.is_empty() && second.is_empty());
}

#[test]
fn a_queue_can_carry_a_ring_and_batches_that_end_side_by_side() {
    let mut rig = Rig::new(Stage::Everything);
    ring(&mut rig);
    let work = rig.submission(1, 1);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    rig.write_batch(&[batch::BATCH_END]);
    let work = rig.submission(1, 2);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    assert_eq!(rig.fence(), 2);
    let vms: Vec<u32> = rig
        .xe
        .calls_named("create_queue")
        .iter()
        .map(|call| match call {
            Call::CreateQueue { vm, .. } => *vm,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(vms.len(), 2);
    assert_ne!(vms[0], vms[1], "one in each of the process's two address spaces");
    rig.work.close_queue(1);
    assert_eq!(rig.xe.calls_named("destroy_queue").len(), 2);
}

/// The node numbers of the render, copy and compute engines.
const RENDER_NODE: u32 = 0;
const COPY_NODE: u32 = 2;
const COMPUTE_NODE: u32 = 5;

/// How each xe queue made so far was keyed, with its engine class.
fn keyings(rig: &Rig) -> Vec<(u16, Keying)> {
    rig.xe
        .calls_named("create_queue")
        .iter()
        .map(|call| match call {
            Call::CreateQueue { engine, keying, .. } => (engine.class, *keying),
            _ => unreachable!(),
        })
        .collect()
}

/// Sends one batch that ends from each of the three nodes, each as its own queue.
fn one_on_each_node(rig: &mut Rig) {
    for (queue, node) in [(1, RENDER_NODE), (2, COPY_NODE), (3, COMPUTE_NODE)] {
        let mut work = rig.submission(queue, 1);
        work.node = node;
        let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!("node {node}") };
        assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::Rung, "node {node}");
    }
}

#[test]
fn with_the_keying_decided_every_render_queue_and_no_other_is_keyed_by_binding_table() {
    let mut rig = Rig::keyed(Stage::Everything, Keying::BindingTableAndIndex);
    rig.write_batch(&[batch::BATCH_END]);
    one_on_each_node(&mut rig);
    let table = Keying::BindingTableAndIndex;
    assert_eq!(
        keyings(&rig),
        [
            (Engine::RENDER, table),
            (Engine::COPY, Keying::BindingIndex),
            (Engine::COMPUTE, Keying::BindingIndex)
        ]
    );
    // A ring on the render engine is a render queue like any other; one on compute is not.
    ring(&mut rig);
    for (queue, node) in [(4, RENDER_NODE), (5, COMPUTE_NODE)] {
        let mut work = rig.submission(queue, 1);
        work.node = node;
        let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!("node {node}") };
        assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::RungToStay, "node {node}");
    }
    assert_eq!(keyings(&rig)[3..], [(Engine::RENDER, table), (Engine::COMPUTE, Keying::BindingIndex)]);
    assert!(!rig.work.space_failed(rig.space));
}

#[test]
fn without_it_no_queue_is_keyed_by_binding_table() {
    let mut rig = Rig::new(Stage::Everything);
    rig.write_batch(&[batch::BATCH_END]);
    one_on_each_node(&mut rig);
    ring(&mut rig);
    let mut work = rig.submission(4, 1);
    work.node = RENDER_NODE;
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.work.ring_doorbell(doorbell).unwrap();
    let made = keyings(&rig);
    assert_eq!(made.len(), 4);
    assert!(made.iter().all(|(_, keying)| *keying == Keying::BindingIndex), "{made:?}");
}

#[test]
fn a_render_queue_xe_wont_key_stops_and_is_not_made_any_other_way() {
    let mut rig = Rig::keyed(Stage::Everything, Keying::BindingTableAndIndex);
    rig.write_batch(&[batch::BATCH_END]);
    rig.xe.refuse_keying(libc::EINVAL);
    let mut work = rig.submission(1, 1);
    work.node = RENDER_NODE;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    assert_eq!(keyings(&rig), [(Engine::RENDER, Keying::BindingTableAndIndex)], "no plain queue after");
    assert!(rig.xe.calls_named("exec").is_empty());
    // The ring of a render queue is refused the same way.
    ring(&mut rig);
    let mut work = rig.submission(2, 1);
    work.node = RENDER_NODE;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    assert_eq!(keyings(&rig).len(), 2);
    assert!(keyings(&rig).iter().all(|(_, keying)| *keying == Keying::BindingTableAndIndex));
    // The process's other engines go on.
    rig.write_batch(&[batch::BATCH_END]);
    let work = rig.submission(3, 1);
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::Rung);
    assert_eq!(rig.fence(), 1);
    assert!(!rig.work.space_failed(rig.space));
}

#[test]
fn the_header_used_in_these_tests_is_a_compact_one() {
    assert_eq!(Header::read(&compact_header()).verdict, Length::Compact);
}

const SHARED_BYTES: usize = 256 << 10;
const RENDER_OFFSET: usize = 0x1_0000;

/// Prepare one ordinary render batch and build a second submission in shared memory.
/// The two views can be backed by different pages to test a disagreement.
fn a380_batches(core: &Pages, bound: &Pages) -> (Rig, u64, WorkBuilder) {
    let mut rig = ready(Stage::Everything);
    let base = 0x3300_0000;
    let length = bound.len() as u64;
    let memory = rig.work.adopt(bound.address(), length).unwrap();
    rig.work.map(&map_request(rig.space, memory, base, 0, length)).unwrap();
    rig.host.show(rig.space, base, core);
    rig.host.shared = Some((rig.space, base, core.len() as u64));
    let mut first = rig.submission(1, 1).context_type(17);
    first.node = RENDER_NODE;
    let WorkStart::Started { doorbell, .. } = rig.start(&first) else { panic!() };
    let mut second = rig.submission(1, 2).context_type(17);
    second.node = RENDER_NODE;
    second.private[8] = 4; // Mid-batch preemption.
    second.private[0x1d] = 0x20; // Performance tag 0x2000.
    second.commands = Some(CommandBuffer { address: base + RENDER_OFFSET as u64, length: 52 });
    (rig, doorbell, second)
}
#[test]
fn a380_prefix_requires_the_exact_submission_on_an_existing_render_queue() {
    let pages = Pages::new(SHARED_BYTES);
    let (mut rig, _, mut work) = a380_batches(&pages, &pages);
    pages.write(RENDER_OFFSET, &prefixed_bytes());
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "the exception is off");
    rig.work.a380_prefix = true;
    work.queue = 2;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "no ordinary queue");
    work.queue = 1;
    work.node = COPY_NODE;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    work.node = RENDER_NODE;
    work.fence_value = 1;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    work.fence_value = 2;
    work.source = WorkSource::Context;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    work.source = WorkSource::HardwareQueue;
    for at in [0x0c, 0x30, work.private.len() - 1] {
        work.private[at] = 1;
        assert_eq!(rig.start(&work), WorkStart::QueueFailed, "changed header at {at:#x}");
        work.private[at] = 0;
    }
    let cmd = work.commands.unwrap();
    work.commands = Some(CommandBuffer { length: 36, ..cmd });
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    work.commands = Some(CommandBuffer { address: cmd.address + 4, ..cmd });
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    work.commands = Some(cmd);
    rig.host.shared = None;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed, "ordinary guest pages");
    assert!(rig.xe.calls_named("exec").is_empty());
}

fn prefixed_bytes() -> Vec<u8> {
    let mut d = vec![batch::NOOP; 37];
    d.extend(batch::load_register(0x6204, 0x2020_2020));
    // Build the two PIPE_CONTROLs independently of the matcher.
    let pipe_control = 0x7a00_0004;
    let flush = (1 << 30) | (1 << 28) | (1 << 20) | (1 << 12) | (1 << 9) | (1 << 5) | 1;
    let invalidate = (1 << 11) | (1 << 10) | (1 << 4) | (1 << 3) | (1 << 2);
    d.extend([pipe_control, flush, 0, 0, 0, 0]);
    d.extend([pipe_control | (1 << 10), invalidate, 0, 0, 0, 0]);
    d.push(batch::BATCH_END);
    batch::bytes(&d)
}

#[test]
fn a380_executes_at_the_submitted_va_and_keeps_the_original_fence() {
    let bytes = prefixed_bytes();
    assert_eq!(bytes.len(), 212);
    assert_eq!(batch::ending(&bytes[..52]), Ending::RunsOn);
    assert_eq!(batch::ending(&bytes[..52 * 4]), Ending::RunsOn);
    assert_eq!(batch::ending(&bytes), Ending::Ends);
    let pages = Pages::new(SHARED_BYTES);
    let (mut rig, first, work) = a380_batches(&pages, &pages);
    pages.write(RENDER_OFFSET, &bytes);
    rig.work.a380_prefix = true;
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    assert!(rig.work.sends(doorbell));
    let run = rig.work.prepared[&doorbell].run.unwrap();
    assert_eq!(run.length, 212);
    assert_eq!(rig.work.prefixed_submissions, 0);
    assert_eq!(run.batch, work.commands.unwrap().address);
    assert!(rig.xe.calls_named("exec").is_empty());
    rig.work.ring_doorbell(first).unwrap();
    assert_eq!(rig.fence(), 1);
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::Rung);
    let calls = rig.xe.calls_named("exec");
    let [_, Call::Exec { batch, syncs, .. }] = &calls[..] else { panic!() };
    assert_eq!(rig.work.prefixed_submissions, 1);
    assert_eq!(*batch, work.commands.unwrap().address);
    assert!(syncs.contains(&Sync::UserFence { address: rig.fence_gpu_address(), value: 2 }));
    assert!(rig.host.written.is_empty());
}

#[test]
fn a380_never_accepts_just_an_end_or_a_different_register_or_flush() {
    let pages = Pages::new(SHARED_BYTES);
    let (mut rig, _, work) = a380_batches(&pages, &pages);
    rig.work.a380_prefix = true;
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    pages.write(RENDER_OFFSET + 208, &batch::BATCH_END.to_le_bytes());
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    let bytes = prefixed_bytes();
    pages.write(RENDER_OFFSET, &bytes);
    for (i, &byte) in bytes.iter().enumerate() {
        pages.write(RENDER_OFFSET + i, &[byte ^ 1]);
        assert_eq!(rig.start(&work), WorkStart::QueueFailed, "changed byte {i}");
        pages.write(RENDER_OFFSET + i, &[byte]);
    }
    assert!(rig.xe.calls_named("exec").is_empty());
}

#[test]
fn a380_must_match_the_bound_bytes_even_when_a_doorbell_is_retried() {
    let core = Pages::new(SHARED_BYTES);
    let bound = Pages::new(SHARED_BYTES);
    let (mut rig, first, work) = a380_batches(&core, &bound);
    rig.work.a380_prefix = true;
    rig.work.ring_doorbell(first).unwrap();
    core.write(RENDER_OFFSET, &prefixed_bytes());
    assert_eq!(rig.start(&work), WorkStart::QueueFailed);
    bound.write(RENDER_OFFSET, &prefixed_bytes());
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    rig.xe.fail("exec", libc::EAGAIN);
    assert_eq!(rig.work.ring_doorbell(doorbell).unwrap(), Doorbell::NotYet);
    rig.xe.heal();
    let calls = rig.xe.calls_named("exec").len();
    bound.write(RENDER_OFFSET + 152, &[0]);
    assert!(rig.work.ring_doorbell(doorbell).is_err());
    assert!(!rig.work.prepared.contains_key(&doorbell));
    assert_eq!(rig.xe.calls_named("exec").len(), calls);
    assert_eq!(rig.work.prefixed_submissions, 0);
    assert_eq!(rig.fence(), 1);
}

#[test]
fn a380_rejects_a_different_binding_even_if_its_bytes_match() {
    let pages = Pages::new(SHARED_BYTES);
    let other = Pages::new(SHARED_BYTES);
    let (mut rig, _, work) = a380_batches(&pages, &pages);
    rig.work.a380_prefix = true;
    pages.write(RENDER_OFFSET, &prefixed_bytes());
    other.write(RENDER_OFFSET, &prefixed_bytes());
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    let address = work.commands.unwrap().address - RENDER_OFFSET as u64;
    let space = rig.space;
    let length = SHARED_BYTES as u64;
    let (memory, _) = rig.work.spaces[&space].holding(address, length).unwrap();
    rig.work.unmap(&guesthouse_backend::UnmapRequest { space, memory, address, length }).unwrap();
    let replacement = rig.work.adopt(other.address(), length).unwrap();
    rig.work.map(&map_request(space, replacement, address, 0, length)).unwrap();
    assert!(rig.work.ring_doorbell(doorbell).is_err());
    assert!(rig.xe.calls_named("exec").is_empty());
}

#[test]
fn a380_normal_batch_never_looks_for_the_end_of_a_previous_use() {
    let pages = Pages::new(SHARED_BYTES);
    let (mut rig, _, mut work) = a380_batches(&pages, &pages);
    rig.work.a380_prefix = true;
    pages.write(RENDER_OFFSET, &prefixed_bytes());
    pages.write(RENDER_OFFSET + 24, &batch::BATCH_END.to_le_bytes());
    work.commands.as_mut().unwrap().length = 28;
    let WorkStart::Started { doorbell, .. } = rig.start(&work) else { panic!() };
    let prepared = &rig.work.prepared[&doorbell];
    assert!(prepared.prefixed.is_none());
    assert_eq!(prepared.run.unwrap().length, 28);
}
