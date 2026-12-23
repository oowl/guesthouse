//! What the agent's scripts ask on the control pipe.

use super::super::hub::NoHelper;
use super::super::limits::Place;
use super::super::lines::{Lines, NoLine};
use super::super::link::{Asked, Wire};
use super::super::{Answer, MOST_ANSWER, Request, SYSTEM_SID, parse_request, sessions_answer, target};
use super::launch::start_helper;
use super::pipe::Pipe;
use super::running::{FIRST_LINE, Running};
use super::who::{Token, console, sessions};
use std::time::{Duration, Instant};

/// The longest request: a script of the host's, in Base64.
const MOST_REQUEST: usize = 4 << 20;
/// How long the caller has to take its answer, and then to read the last of it.
const ANSWER_OUT: Duration = Duration::from_secs(10);
/// How much longer than a command's own time a helper's answer is waited for.
const SPARE: Duration = Duration::from_secs(5);

/// Takes one request and answers it.
pub fn serve(running: &Running, pipe: &Pipe, _place: Place) {
    let mut lines = Lines::new(MOST_REQUEST);
    let line = match lines.next(pipe, Some(Instant::now() + FIRST_LINE)) {
        Ok(line) => line,
        Err(NoLine::Gone) => return,
        Err(NoLine::Late) => return (running.log)("a request was dropped: it didn't come in time"),
        Err(NoLine::TooLong) => return (running.log)("a request was dropped: it is too long"),
    };
    let since = Instant::now();
    // The pipe's rules let nobody else in. This is in case they ever should.
    if !Token::of_client(pipe).and_then(|caller| caller.account()).is_ok_and(|sid| sid == SYSTEM_SID) {
        return (running.log)("a request was dropped: it isn't SYSTEM's");
    }
    let answer = answer(running, &line, since);
    drop(line);
    pipe.send(&answer, Instant::now() + ANSWER_OUT);
    pipe.let_read(ANSWER_OUT);
}

fn answer(running: &Running, line: &str, since: Instant) -> String {
    let Some(request) = parse_request(line) else { return "refused".to_owned() };
    match request.verb.as_str() {
        "sessions" => sessions_answer(&sessions(), console(), &running.hub.sessions()),
        "stop" => format!("stopped {}", tell_all(running, &request.command, time_of(&request))),
        "quit" => format!("quit {}", tell_all(running, "quit", time_of(&request))),
        _ => work(running, &request, since).line(),
    }
}

/// How long a helper has to answer a request once it has it.
fn time_of(request: &Request) -> Duration {
    in_ms(request.wait) + SPARE
}

fn in_ms(time: i32) -> Duration {
    Duration::from_millis(u64::try_from(time).unwrap_or(0))
}

/// Tells every helper at once, and counts the ones that answered in time.
fn tell_all(running: &Running, command: &str, time: Duration) -> usize {
    let until = Instant::now() + time;
    let helpers = running.hub.all();
    std::thread::scope(|scope| {
        let asking: Vec<_> = helpers
            .iter()
            .filter_map(|helper| {
                let ask = move || matches!(helper.ask(command, time, until), Asked::Done { .. });
                std::thread::Builder::new().spawn_scoped(scope, ask).ok()
            })
            .collect();
        asking.into_iter().filter_map(|asked| asked.join().ok()).filter(|&has_answered| has_answered).count()
    })
}

/// Passes a `run` or a `start` on to the helper of the session it means, all within the time its
/// caller waits. Once that is up nothing is passed on: a viewer's helper started then would go on
/// with a key that nobody keeps.
fn work(running: &Running, request: &Request, since: Instant) -> Answer {
    let until = since + in_ms(request.within);
    let Ok(session) = u32::try_from(target(&request.target, &sessions(), console())) else {
        return Answer::Nobody;
    };
    let start = || {
        let started = start_helper(session, &running.program);
        match &started {
            Ok(process) => running.say(session, &format!("its helper was started, process {process}")),
            Err(why) => running.say(session, why),
        }
        started.map(|_| ())
    };
    let helper = match running.hub.reach(session, until, start) {
        Ok(helper) => helper,
        Err(NoHelper::Late) => return Answer::Late,
        Err(NoHelper::Because(why)) => return Answer::Unreached(why),
    };
    match helper.ask(&request.command, time_of(request), until) {
        Asked::Done { code, output } => {
            Answer::Ran { session, account: helper.account.clone(), code, output }
        }
        Asked::Late => Answer::Late,
        Asked::NotThere => Answer::Unreached("its helper went away".to_owned()),
        Asked::NoAnswer | Asked::Lost => Answer::Lost,
    }
}

/// The longest line a helper answers with: its output, and the words before it.
pub const MOST_DONE: usize = MOST_ANSWER + 128;
