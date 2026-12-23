use super::super::turns::{Turn, Turns};

const AL: Option<u64> = Some(0xa1);
const BO: Option<u64> = Some(0xb0);

/// The turn is over, answered or lost, with no helper there.
fn over(turns: &mut Turns, turn: &Turn, is_lost: bool) {
    assert_eq!(turns.ended(turn, is_lost, false, true), None);
}

#[test]
fn a_sign_in_at_the_console_is_a_turn() {
    let mut turns = Turns::default();
    assert!(!turns.is_busy(1));
    let turn = turns.hello(1, AL, true, true).unwrap();
    assert_eq!(turn.session, 1);
    assert!(turns.is_busy(1) && !turns.is_busy(2), "from the moment it is given");
    over(&mut turns, &turn, false);
    assert!(!turns.is_busy(1));
}

/// The service was updated, and the helper was there all along.
#[test]
fn a_helper_that_was_there_brings_none() {
    let mut turns = Turns::default();
    assert_eq!(turns.hello(1, AL, false, true), None);
    assert_eq!(turns.arrived(1, AL, true), None, "the same arrival");
    assert_eq!(turns.hello(1, AL, true, true), None, "a new helper of the same stay");
    turns.left(1);
    assert!(turns.arrived(1, AL, true).is_some());
}

#[test]
fn a_session_that_comes_with_a_helper_has_its_turn_at_once() {
    let mut turns = Turns::default();
    let turn = turns.arrived(2, AL, true).unwrap();
    assert_eq!(turns.hello(2, AL, true, true), None, "the second word of the same arrival");
    over(&mut turns, &turn, false);
    assert_eq!(turns.hello(2, AL, true, true), None);
}

#[test]
fn a_session_that_comes_without_one_waits_for_its_helper() {
    for is_first in [true, false] {
        let mut turns = Turns::default();
        assert_eq!(turns.arrived(2, AL, false), None);
        assert!(!turns.is_busy(2));
        assert_eq!(turns.hello(3, BO, is_first, false), None, "another session's");
        assert!(turns.hello(2, AL, is_first, true).is_some());
        assert_eq!(turns.arrived(2, AL, true), None);
    }
}

#[test]
fn a_hello_before_windows_word_is_the_same_arrival() {
    let mut turns = Turns::default();
    assert!(turns.hello(1, AL, true, true).is_some());
    assert_eq!(turns.arrived(1, AL, true), None);
}

/// At a boot the console's session comes with nobody signed in.
#[test]
fn a_sign_in_after_an_arrival_is_one_turn() {
    let mut turns = Turns::default();
    assert_eq!(turns.arrived(1, None, false), None);
    assert!(turns.hello(1, AL, true, true).is_some());
    assert_eq!(turns.arrived(1, AL, true), None);
    assert!(turns.hello(1, BO, true, true).is_some(), "and another user's is another");
}

#[test]
fn a_session_that_is_not_at_the_console_has_none() {
    let mut turns = Turns::default();
    assert_eq!(turns.hello(3, AL, true, false), None);
    assert_eq!(turns.hello(3, AL, false, false), None);
    assert!(!turns.is_busy(3));
}

#[test]
fn a_session_that_left_comes_anew() {
    let mut turns = Turns::default();
    let first = turns.arrived(1, AL, true).unwrap();
    over(&mut turns, &first, false);
    turns.left(1);
    assert!(turns.arrived(2, BO, true).is_some());
    // Late word of one that another has followed already.
    turns.left(1);
    assert_eq!(turns.arrived(2, BO, true), None);
    turns.left(2);
    let again = turns.arrived(1, AL, true).unwrap();
    assert!(again.number > first.number);
}

#[test]
fn a_turn_that_waits_for_a_helper_is_dropped_when_its_session_leaves() {
    let mut turns = Turns::default();
    assert_eq!(turns.arrived(2, AL, false), None);
    turns.left(2);
    assert_eq!(turns.hello(2, AL, true, false), None);
    assert_eq!(turns.hello(2, AL, false, true), None, "it is there again, and its helper was all along");
}

#[test]
fn a_turn_lost_with_its_helper_goes_to_the_next() {
    let mut turns = Turns::default();
    let turn = turns.hello(1, AL, true, true).unwrap();
    over(&mut turns, &turn, true);
    assert!(!turns.is_busy(1));
    let second = turns.hello(1, AL, false, true).expect("by its hello, the first or not");
    let third = turns.ended(&second, true, true, true).expect("at once with one there");
    assert!(turns.is_busy(1));
    assert_eq!(turns.ended(&third, true, true, false), None, "not away from the console");
    turns.left(1);
    assert_eq!(turns.hello(1, AL, false, true), None);
}

#[test]
fn a_turn_lost_after_a_newer_one_was_given_stays_lost() {
    let mut turns = Turns::default();
    let old = turns.arrived(1, AL, true).unwrap();
    assert!(turns.is_due(&old));
    turns.left(1);
    assert!(!turns.is_due(&old), "one that still waited is not run any more");
    let new = turns.arrived(1, AL, true).unwrap();
    assert_eq!(turns.ended(&old, true, true, true), None);
    assert!(turns.is_busy(1), "the newer one is still under way");
    assert!(turns.is_due(&new));
    over(&mut turns, &new, false);
    assert!(!turns.is_busy(1));
    assert_eq!(turns.hello(1, AL, true, true), None);
}
