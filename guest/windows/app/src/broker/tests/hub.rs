//! The helpers, and the requests that wait for one, over connections that only write down what was
//! sent.

use super::super::hub::{Found, Hub, NoHelper};
use super::super::link::{Asked, Link, Sent, Wire};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LONG: Duration = Duration::from_secs(20);
const SHORT: Duration = Duration::from_millis(80);

struct Written {
    lines: Mutex<Sender<String>>,
    is_closed: AtomicBool,
}

impl Wire for Written {
    fn send(&self, line: &str, begin_by: Instant) -> Sent {
        if self.is_closed.load(Ordering::SeqCst) {
            return Sent::Gone;
        }
        if Instant::now() >= begin_by {
            return Sent::Late;
        }
        self.lines.lock().unwrap().send(line.to_owned()).map_or(Sent::Cut, |()| Sent::Whole)
    }
    fn close(&self) {
        self.is_closed.store(true, Ordering::SeqCst);
    }
}

type Helper = Arc<Link<Written>>;

fn helper(session: u32) -> (Helper, Receiver<String>) {
    let (send, receive) = channel();
    let wire = Written { lines: Mutex::new(send), is_closed: AtomicBool::new(false) };
    (Arc::new(Link::new(session, r"PC\Al".to_owned(), Some(7), wire)), receive)
}

fn hub(launch_wait: Duration, console_wait: Duration) -> Hub<Written> {
    Hub::new(launch_wait, console_wait)
}

fn soon() -> Instant {
    Instant::now() + LONG
}

fn no_start() -> Result<(), String> {
    panic!("a helper is there or on its way")
}

fn done(code: i32, output: &str) -> Asked {
    Asked::Done { code, output: output.to_owned() }
}

fn because(why: &str) -> Option<NoHelper> {
    Some(NoHelper::Because(why.to_owned()))
}

#[test]
fn answers_go_to_whoever_asked_in_any_order() {
    let (link, sent) = helper(1);
    std::thread::scope(|scope| {
        let one = scope.spawn(|| link.ask("run 5 - -", LONG, soon()));
        assert_eq!(sent.recv().unwrap(), "run 1 5 - -");
        let two = scope.spawn(|| link.ask("stop files 0", LONG, soon()));
        assert_eq!(sent.recv().unwrap(), "stop 2 files 0");
        for line in ["hello again", "done 9 0 -", "done 2 0 c3RvcHBlZA==", "done 2 5 -", "", "done 1 -3 "] {
            link.take_line(line);
        }
        assert_eq!(two.join().unwrap(), done(0, "c3RvcHBlZA=="));
        assert_eq!(one.join().unwrap(), done(-3, ""));
    });
}

#[test]
fn an_ask_ends_with_its_time_or_its_helper() {
    let (link, sent) = helper(1);
    assert_eq!(link.ask("quit", SHORT, soon()), Asked::NoAnswer);
    assert_eq!(link.ask("quit", LONG, Instant::now() + SHORT), Asked::NoAnswer, "never past its caller's");
    assert_eq!(link.ask("quit", LONG, Instant::now()), Asked::Late);
    link.take_line("done 1 0 -");
    assert_eq!(sent.try_iter().count(), 2, "what was late never went out");
    std::thread::scope(|scope| {
        let asked = scope.spawn(|| link.ask("quit", LONG, soon()));
        sent.recv().unwrap();
        link.end();
        assert_eq!(asked.join().unwrap(), Asked::Lost);
    });
    assert_eq!(link.ask("quit", LONG, soon()), Asked::NotThere);
}

#[test]
fn a_new_helper_takes_the_place_of_the_one_before() {
    let hub = hub(LONG, LONG);
    let ((old, _sent), (new, _new_sent)) = (helper(1), helper(1));
    assert!(hub.take(&old, true, false).0);
    assert!(hub.take(&new, false, false).0);
    assert!(old.wire.is_closed.load(Ordering::SeqCst) && !new.wire.is_closed.load(Ordering::SeqCst));
    assert!(!hub.gone(&old), "it wasn't the session's any more");
    assert_eq!(hub.sessions(), [1]);
    assert!(Arc::ptr_eq(&hub.reach(1, soon(), no_start).unwrap(), &new));
    assert!(hub.gone(&new));
    assert!(hub.all().is_empty());
}

#[test]
fn two_requests_at_once_start_one_helper() {
    let hub = hub(LONG, LONG);
    let started = AtomicUsize::new(0);
    let (link, _sent) = helper(1);
    std::thread::scope(|scope| {
        let reach = || {
            hub.reach(1, soon(), || {
                started.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        };
        let asked = [scope.spawn(reach), scope.spawn(reach)];
        std::thread::sleep(SHORT);
        hub.take(&link, true, false);
        for asked in asked {
            assert!(Arc::ptr_eq(&asked.join().unwrap().unwrap(), &link));
        }
    });
    assert_eq!(started.load(Ordering::SeqCst), 1);
}

#[test]
fn a_helper_that_can_not_be_had_says_why() {
    let hub = hub(SHORT, LONG);
    // A second request waits for the first's helper, and is told the same.
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            hub.reach(1, soon(), || {
                std::thread::sleep(SHORT / 2);
                Err("it is missing".to_owned())
            })
        });
        std::thread::sleep(SHORT / 4);
        let second = scope.spawn(|| hub.reach(1, soon(), || Err("it is missing".to_owned())));
        assert_eq!(first.join().unwrap().err(), because("it is missing"));
        assert_eq!(second.join().unwrap().err(), because("it is missing"));
    });
    let since = Instant::now();
    let never = hub.reach(1, soon(), || Ok(()));
    assert_eq!(never.err(), because("its helper was started and didn't connect"));
    assert!(since.elapsed() >= SHORT && since.elapsed() < LONG / 2);
    // The caller's own time ends first, and its launch is not in the way of a later one.
    let late = hub.reach(2, Instant::now() + SHORT / 4, || Ok(()));
    assert_eq!(late.err(), Some(NoHelper::Late));
    std::thread::sleep(SHORT);
    assert_eq!(hub.reach(2, soon(), || Err("again".to_owned())).err(), because("again"));
}

#[test]
fn a_helper_that_connects_and_goes_is_not_started_over_and_over() {
    let hub = hub(LONG, LONG);
    let started = AtomicUsize::new(0);
    let gone = hub.reach(1, soon(), || {
        started.fetch_add(1, Ordering::SeqCst);
        let (link, _sent) = helper(1);
        hub.take(&link, true, false);
        hub.gone(&link);
        Ok(())
    });
    assert_eq!(gone.err(), because("its helper connected and went away again"));
    assert_eq!(started.load(Ordering::SeqCst), 1);
}

#[test]
fn a_request_waits_for_the_consoles_work_in_its_session_alone() {
    let hub = hub(LONG, LONG);
    let ((one, _sent), (two, _two_sent)) = (helper(1), helper(2));
    let turn = hub.take(&one, true, true).1.expect("a turn");
    hub.take(&two, true, false);
    assert!(matches!(hub.find(&turn), Found::Helper(found) if Arc::ptr_eq(&found, &one)));
    assert!(hub.reach(2, soon(), no_start).is_ok(), "another session doesn't wait");
    assert_eq!(hub.reach(1, Instant::now() + SHORT, no_start).err(), Some(NoHelper::Late));
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| hub.reach(1, soon(), no_start));
        std::thread::sleep(SHORT);
        assert!(!waiting.is_finished());
        assert_eq!(hub.ended(&turn, false, true), None);
        assert!(waiting.join().unwrap().is_ok());
    });
}

#[test]
fn a_request_goes_on_after_the_longest_wait_for_the_console() {
    let hub = hub(LONG, SHORT);
    let (link, _sent) = helper(1);
    assert!(hub.take(&link, true, true).1.is_some());
    let since = Instant::now();
    assert!(hub.reach(1, soon(), no_start).is_ok());
    assert!(since.elapsed() >= SHORT);
}

#[test]
fn a_turn_finds_its_sessions_next_helper() {
    let hub = hub(LONG, LONG);
    let (link, _sent) = helper(1);
    let turn = hub.take(&link, true, true).1.unwrap();
    hub.gone(&link);
    assert!(matches!(hub.find(&turn), Found::Nobody));
    let (next, _next_sent) = helper(1);
    assert_eq!(hub.take(&next, true, true).1, None, "the first is not over yet");
    let turn = hub.ended(&turn, true, true).expect("it goes to the one that came meanwhile");
    assert!(matches!(hub.find(&turn), Found::Helper(found) if Arc::ptr_eq(&found, &next)));
    hub.left(1);
    assert!(matches!(hub.find(&turn), Found::NotDue));
    assert_eq!(hub.ended(&turn, true, true), None);
    assert!(hub.arrived(1, Some(7)).is_some());
}

#[test]
fn a_stop_ends_every_wait_and_every_connection() {
    let hub = hub(LONG, LONG);
    let (link, sent) = helper(1);
    let turn = hub.take(&link, true, true).1.unwrap();
    std::thread::scope(|scope| {
        let asking = scope.spawn(|| link.ask("run 5 - -", LONG, soon()));
        sent.recv().unwrap();
        let for_console = scope.spawn(|| hub.reach(1, soon(), no_start));
        let for_helper = scope.spawn(|| hub.reach(2, soon(), || Ok(())));
        std::thread::sleep(SHORT);
        hub.shut();
        assert_eq!(asking.join().unwrap(), Asked::Lost);
        for waiting in [for_console, for_helper] {
            assert_eq!(waiting.join().unwrap().err(), because("the service is stopping"));
        }
    });
    let (late, _late_sent) = helper(3);
    assert_eq!(hub.take(&late, true, true), (false, None));
    assert!(matches!(hub.find(&turn), Found::NotDue));
    assert!(hub.sessions().is_empty());
}
