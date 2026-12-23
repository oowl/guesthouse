//! What a guest that restarts leaves behind of its last start: nothing that waits, and in the end
//! nothing that can reach its memory.

use super::fences::wait_message;
use super::*;

#[test]
fn a_restart_drops_the_last_starts_waits_and_sync_objects() {
    let mut session = session();
    let (sync, _, fence) = create_fence(&mut session, 0);
    send(&mut session, &wait_message(&[sync], &[9], false, 0xE));
    assert!(!session.pending.is_empty());
    session.guest_reset();
    assert!(session.pending.is_empty(), "no wake-up of the last start reaches the next");
    assert_eq!(session.sync_objects.handles(), 0);
    session.run_deferred();
    let (_, _, next) = create_fence(&mut session, 0);
    assert_eq!(next, fence, "its fence page is given out again");
    assert_eq!(session.take_notices().count(), 0);
}

/// Returns the handle of an allocation of two guest pages, and whether the host took them.
fn guest_pages(session: &mut TestSession) -> (u32, bool) {
    let reply = send(session, &create_message(0x20, &[private(0x2000)]));
    let handle = u32_at(&reply, 0x10).unwrap();
    let mut pages = message(Command::SetGuestPages, 0x28);
    set_u32(&mut pages, 0x1C, handle);
    set_u32(&mut pages, 0x20, 2);
    [7u64, 9].iter().for_each(|page| pages.extend_from_slice(&page.to_le_bytes()));
    let taken = status_of(&send(session, &pages)) == SUCCESS;
    (handle, taken)
}

#[test]
fn a_restarted_guest_is_at_rest_once_its_last_run_has_ended_and_its_pages_are_let_go() {
    let mut session = session();
    session.backend_mut().run_work = true;
    assert!(session.guest_at_rest(), "nothing has come yet");
    let context = create_context(&mut session, 0);
    let (queue, _, _) = create_queue(&mut session, context);
    let (handle, taken) = guest_pages(&mut session);
    assert!(taken);
    map(&mut session, handle, 0, 0, 0);
    submit(&mut session, queue, 1);
    session.backend_mut().runs_ended = Some(0);

    session.guest_reset();
    for _ in 0..3 {
        let _ = session.poll(Instant::now());
        assert!(!session.guest_at_rest(), "the card may still write to the guest's pages");
        assert_eq!(session.memory().views.len(), 1);
    }
    session.backend_mut().runs_ended = None;
    session.backend_mut().needs_polling = true;
    let _ = session.poll(Instant::now());
    assert!(!session.guest_at_rest(), "the backend has something to write itself");
    session.backend_mut().needs_polling = false;
    assert!(session.guest_at_rest());
    assert!(session.memory().views.is_empty());
    assert_eq!(session.backend().live_address_spaces(), 0);
}

#[test]
fn a_restarted_guest_is_not_at_rest_while_a_copy_runs_and_what_the_copy_used_goes_after_it() {
    let mut session = session();
    session.set_copy_order(crate::CopyOrder::Held);
    session.backend_mut().slow_copies = true;
    let mut surface = private(2 << 20);
    set_u32(&mut surface, 8, 640);
    set_u32(&mut surface, 12, 480);
    let (_, source) = allocate(&mut session, surface.clone());
    let (_, target) = allocate(&mut session, surface);
    let (_, taken) = guest_pages(&mut session);
    assert!(taken);
    let mut copy = message(Command::CopyToStaging, 0x50);
    set_u32(&mut copy, 0x20, source);
    set_u32(&mut copy, 0x24, target);
    let answer = session.handle_message(&copy, Some(ReplyTicket::default()), &mut Vec::new());
    assert_eq!(answer, Answer::Held);

    session.guest_reset();
    let _ = session.poll(Instant::now());
    assert!(!session.guest_at_rest());
    assert_eq!(session.allocations.len(), 2, "the copy's own stay for it");
    session.backend_mut().copy_done = true;
    let _ = session.poll(Instant::now());
    assert!(session.guest_at_rest());
    assert!(session.allocations.is_empty());
    assert_eq!(session.backend().freed_during_copy, 0);
    assert_eq!(session.take_replies().count(), 0);
}

#[test]
fn guest_pages_the_card_refuses_are_let_go_at_once() {
    let mut session = session();
    session.backend_mut().fail_next_adoption = true;
    let (_, taken) = guest_pages(&mut session);
    assert!(!taken);
    assert!(session.memory().views.is_empty());
    session.guest_reset();
    assert!(session.guest_at_rest());
}
