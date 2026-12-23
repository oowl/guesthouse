//! Whole updates, start by start: from the program an older release left to the one a start brings, and
//! from the task that ran the agent before the service. After each step the guest has to have exactly
//! one agent, whatever the new program does and wherever the power goes.

use super::*;

const OLD_AGENT: &str = "guesthouse-agent-000000000000.exe";

/// A guest as 0.20 to 0.22 left it: the service with a copy of that release's program, its helper, and the
/// script that was the agent before still beside it.
pub(super) fn older_guest(tools: &Tools) -> Guest {
    tools.write(&[
        ("Program Files/Guesthouse/guesthouse-guest.exe", "program 0"),
        ("Program Files/Guesthouse/guesthouse-agent-000000000000.exe", "program 0"),
        ("Program Files/Guesthouse/guesthouse-session-000000000000.exe", "program 0"),
        ("Program Files/Guesthouse/agent.ps1", "the script agent"),
        ("Program Files/Guesthouse/session.ps1", "throw 'the older session.ps1'"),
        ("Program Files/Guesthouse/handover.ps1", "throw 'the older handover.ps1'"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    Guest { service: true, entry_version: Some("0.22.0"), ..Guest::default() }
}

/// The step ends with one agent, and it is this one's.
fn one_agent(said: &Said, number: usize, whose: &str) {
    let agents = facts(said, number, "agent");
    assert!(
        agents.len() == 1 && agents[0].starts_with(&format!("of {whose}")),
        "step {number}: {agents:?} {said}"
    );
}

fn has_file(said: &Said, number: usize, name: &str) -> bool {
    facts(said, number, "file").iter().any(|file| file.ends_with(&format!("/{name}")))
}

#[test]
fn an_older_release_goes_over_to_the_new_program() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = older_guest(&tools);
    let said = tools.story(&guest, &[Start(&FIRST), HandOver, Start(&FIRST), Start(&FIRST), Restart]);

    // The start only gets things ready: the older service runs on.
    assert!(answer(&said).starts_with("handing over (agent "), "{said}");
    assert_eq!(
        facts(&said, 0, "service"),
        [format!("GuesthouseAgent {OLD_AGENT} Automatic Running")],
        "{said}"
    );
    one_agent(&said, 0, &format!("GuesthouseAgent {OLD_AGENT}"));
    assert!(has_file(&said, 0, "agent.ps1") && has_file(&said, 0, OLD_AGENT), "{said}");
    let task = did(&said).into_iter().find(|line| line.starts_with("made the task")).unwrap();
    let wanted = "made the task guesthouse-handover for S-1-5-18 ServiceAccount Highest, batteries True True, 10 minutes";
    assert_eq!(task, wanted, "{said}");

    let new = made(&tools, "guesthouse-agent").remove(0);
    assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
    assert_eq!(facts(&said, 1, "service"), [format!("GuesthouseAgent {new} Automatic Running")], "{said}");
    one_agent(&said, 1, &format!("GuesthouseAgent {new}"));
    assert!(!has_file(&said, 1, OLD_AGENT) && has_file(&said, 1, "agent.ps1"), "{said}");
    assert!(facts(&said, 1, "task").is_empty(), "the host waits for its task to go: {said}");
    // The older program goes only once the disk has the service naming the new one.
    let did = facts(&said, 1, "did");
    let flushed =
        did.iter().find(|line| line.starts_with("flushed")).unwrap_or_else(|| panic!("no flush: {said}"));
    assert_eq!(*flushed, format!("flushed with GuesthouseAgent running {new} and there: {OLD_AGENT} {new}"));
    assert_eq!(*did.last().unwrap(), "took away the task guesthouse-handover", "{said}");

    let third = answer_of(&said, 2);
    assert!(
        third.starts_with("tools current; took away agent.ps1; the session helper is new (agent "),
        "{said}"
    );
    assert!(facts(&said, 2, "did").contains(&"asked the session's helper to quit"), "{said}");
    assert!(!has_file(&said, 2, "guesthouse-session-000000000000.exe"), "{said}");
    assert!(answer_of(&said, 3).starts_with("tools current (agent "), "{said}");
    one_agent(&said, 4, &format!("GuesthouseAgent {new}"));
}

/// A program that doesn't work leaves the older one running, as often as it is tried, and a good one is
/// taken after it.
#[test]
fn a_program_that_never_listens_leaves_the_older_one_running() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = older_guest(&tools);
    let broken = with_program("broken program 1");
    let good = with_program("program 2");
    let steps =
        [Start(&broken), HandOver, Start(&broken), HandOver, Restart, Start(&good), HandOver, Start(&good)];
    let said = tools.story(&guest, &steps);
    for number in 0..5 {
        one_agent(&said, number, &format!("GuesthouseAgent {OLD_AGENT}"));
        assert_eq!(
            facts(&said, number, "service"),
            [format!("GuesthouseAgent {OLD_AGENT} Automatic Running")],
            "{said}"
        );
        assert!(has_file(&said, number, "agent.ps1"), "{said}");
    }
    for number in [0, 2] {
        assert!(answer_of(&said, number).starts_with("handing over"), "{said}");
        assert!(
            answer_of(&said, number + 1).ends_with(
                " FAILED: the new program's agent did not listen within 1 s; the service runs the program it had"
            ),
            "{said}"
        );
    }
    assert!(answer_of(&said, 6).ends_with(" handed over"), "{said}");
    let new = made(&tools, "guesthouse-agent");
    assert_eq!(new.len(), 1, "the broken one's copy is gone too: {new:?}");
    one_agent(&said, 6, &format!("GuesthouseAgent {}", new[0]));
    assert!(
        answer_of(&said, 7).starts_with("tools current; took away agent.ps1; the session helper is new"),
        "{said}"
    );
}

/// A guest from before the service, whose task runs a script.
#[test]
fn the_task_that_ran_a_script_gives_way_to_the_service() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.write(&[
        ("Program Files/Guesthouse/agent.ps1", "the script agent"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    let arguments = r#"-NoProfile -ExecutionPolicy Bypass -File "PROGRAMS/agent.ps1""#;
    let guest = Guest { task: Some(("powershell.exe", arguments)), ..Guest::default() };
    let broken = with_program("broken program 1");
    let said = tools
        .story(&guest, &[Start(&broken), HandOver, Restart, Start(&FIRST), HandOver, Start(&FIRST), Restart]);
    assert!(answer(&said).starts_with("handing over (agent "), "{said}");
    assert!(
        facts(&said, 0, "service")[0].ends_with(" Manual Stopped"),
        "only one starts with Windows: {said}"
    );
    one_agent(&said, 0, "gpupv-agent");

    let failed = answer_of(&said, 1);
    let why = " FAILED: the new program's agent did not listen within 1 s; the task runs the agent";
    assert!(failed.ends_with(why), "{said}");
    assert!(facts(&said, 1, "service")[0].ends_with(" Disabled Stopped"), "{said}");
    let task = facts(&said, 1, "task")[0].to_owned();
    assert!(
        task.starts_with("gpupv-agent Running: powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "),
        "{said}"
    );
    assert!(
        task.contains(".StartType -eq 'Automatic') { exit }; & '") && task.ends_with("agent.ps1'\""),
        "{said}"
    );
    for number in 1..4 {
        one_agent(&said, number, "gpupv-agent");
    }

    assert!(answer_of(&said, 4).ends_with(" handed over"), "{said}");
    assert!(facts(&said, 4, "task").is_empty(), "{said}");
    assert!(!facts(&said, 4, "process").iter().any(|line| line.contains("agent.ps1")), "{said}");
    assert!(facts(&said, 4, "service")[0].ends_with(" Automatic Running"), "{said}");
    one_agent(&said, 4, "GuesthouseAgent");
    assert!(has_file(&said, 4, "agent.ps1") && !has_file(&said, 5, "agent.ps1"), "{said}");
    assert!(
        answer_of(&said, 5).starts_with("tools current; took away agent.ps1; the session helper is new"),
        "{said}"
    );
    one_agent(&said, 6, "GuesthouseAgent");
}

/// An install in which the service couldn't be made has a task that runs the program itself.
#[test]
fn the_task_that_ran_the_program_gives_way_or_comes_back() {
    if shell().is_none() {
        return;
    }
    // setup.ps1 is another part of the install. Where it is there, it has to make the task this expects.
    if let Ok(setup) = fs::read_to_string(guest_script("setup.ps1")) {
        assert!(
            setup.contains("-Argument 'agent'"),
            "the task setup.ps1 makes runs the program as the agent"
        );
    }
    let tools = Tools::new();
    tools.write(&[
        ("Program Files/Guesthouse/guesthouse-guest.exe", "program 0"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    let guest = Guest {
        task: Some(("PROGRAMS/guesthouse-guest.exe", "agent")),
        // The same program runs as other things than the agent, which are nobody's to end.
        more: "$own = Join-Path $programs 'guesthouse-guest.exe'
            [void](New-Process $own \"`\"$own`\" viewer files\" 4)",
        ..Guest::default()
    };
    let broken = with_program("broken program 2");
    let good = with_program("program 2");
    let steps =
        [Start(&broken), HandOver, Start(&broken), HandOver, Start(&good), HandOver, Start(&good), Restart];
    let said = tools.story(&guest, &steps);
    // The program that failed never had the older one's place, which the task runs again.
    for number in [1, 3] {
        assert!(answer_of(&said, number).ends_with("; the task runs the agent"), "{said}");
        let task = facts(&said, number, "task")[0];
        assert!(task.starts_with("gpupv-agent Running") && task.ends_with(" agent | Out-Null\""), "{said}");
        assert!(facts(&said, number, "service")[0].ends_with(" Disabled Stopped"), "{said}");
        one_agent(&said, number, "gpupv-agent");
    }
    assert!(answer_of(&said, 5).ends_with(" handed over"), "{said}");
    assert!(facts(&said, 5, "task").is_empty(), "{said}");
    one_agent(&said, 5, "GuesthouseAgent");
    let running = facts(&said, 5, "process");
    assert!(running.iter().any(|line| line.ends_with(" viewer files")), "{said}");
    assert_eq!(
        running.iter().filter(|line| line.contains("guesthouse-guest.exe\" agent")).count(),
        1,
        "{said}"
    );
    assert!(answer_of(&said, 6).starts_with("tools current; the session helper is new"), "{said}");
    one_agent(&said, 7, "GuesthouseAgent");
    assert_eq!(fs::read_to_string(tools.program().join("guesthouse-guest.exe")).unwrap(), "program 2");
}

/// A task this can't read, or a service that is gone, leaves things as they are.
#[test]
fn a_task_nobody_knows_is_left_alone() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.write(&[
        ("Program Files/Guesthouse/agent.ps1", "the script agent"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
    ]);
    let guest = Guest {
        task: Some(("powershell.exe", "-File \"PROGRAMS/agent.ps1\"")),
        more: "$global:tasks['gpupv-agent'].Actions[0].Arguments = '-EncodedCommand AAAA'",
        ..Guest::default()
    };
    let said = tools.story(&guest, &[Start(&FIRST), HandOver]);
    let why = "can't be told what the task gpupv-agent runs; the task runs the agent";
    assert!(answer_of(&said, 1).ends_with(why), "{said}");
    assert_eq!(facts(&said, 1, "did"), ["took away the task guesthouse-handover"], "{said}");
    one_agent(&said, 1, "gpupv-agent");
}

/// Anyone may make a task of the older agent's name. Only SYSTEM's counts.
#[test]
fn somebodys_own_task_of_that_name_is_not_the_agents() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.run(&Guest::default(), &FIRST);
    let more =
        "Add-Task 'gpupv-agent' ([pscustomobject]@{ Execute = 'evil.exe'; Arguments = '' }) 'Interactive'";
    let said = tools.run(&Guest { service: true, more, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("tools current (agent "), "{said}");
}

/// While a hand-over runs, or after one that was cut off.
#[test]
fn a_start_waits_for_a_hand_over_and_clears_up_after_one_that_ended() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = older_guest(&tools);
    let said = tools.story(&guest, &[Start(&FIRST), Start(&FIRST)]);
    assert!(answer_of(&said, 1).starts_with("handover running (agent "), "{said}");
    assert!(facts(&said, 1, "did").is_empty(), "{said}");
    let left = Guest {
        more: "Add-Task 'guesthouse-handover' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
            Add-Service 'GuesthouseAgentTrial' '\"x\" \"y\"' 'Manual'",
        ..guest
    };
    let said = tools.story(&left, &[Start(&FIRST), HandOver]);
    assert!(answer(&said).starts_with("handing over"), "{said}");
    assert!(did(&said).contains(&"deleted the service GuesthouseAgentTrial"), "{said}");
    assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
}

/// The power goes before any one change of a start or of the hand-over after it. Windows then starts
/// one agent, with a program that is there and works, whether or not its registry got to the disk.
#[test]
fn a_power_cut_anywhere_leaves_one_agent() {
    if shell().is_none() {
        return;
    }
    let from_service = |tools: &Tools| older_guest(tools);
    let from_task = |tools: &Tools| {
        tools.write(&[
            ("Program Files/Guesthouse/agent.ps1", "the script agent"),
            ("ProgramData/Guesthouse/token.txt", "0011"),
        ]);
        let arguments = r#"-NoProfile -File "PROGRAMS/agent.ps1""#;
        Guest { task: Some(("powershell.exe", arguments)), ..Guest::default() }
    };
    let from_program = |tools: &Tools| {
        tools.write(&[
            ("Program Files/Guesthouse/guesthouse-guest.exe", "program 0"),
            ("ProgramData/Guesthouse/token.txt", "0011"),
        ]);
        Guest { task: Some(("PROGRAMS/guesthouse-guest.exe", "agent")), ..Guest::default() }
    };
    let guests: [&(dyn Fn(&Tools) -> Guest + Sync); 3] = [&from_service, &from_task, &from_program];
    std::thread::scope(|scope| {
        for guest in guests {
            for program in ["program 1", "broken program 1"] {
                scope.spawn(move || cut_everywhere(guest, program));
            }
        }
    });
}

fn cut_everywhere(guest: &(dyn Fn(&Tools) -> Guest + Sync), program: &'static str) {
    let files = with_program(program);
    for cut_at in 1..200 {
        let tools = Tools::new();
        let guest = guest(&tools);
        let said = tools.story_cut(&guest, &[Start(&files), HandOver, Start(&files)], cut_at);
        if !said.stdout.contains("cut before: ") {
            assert!(cut_at > 10, "this cut nothing: {said}");
            return;
        }
        let starts: Vec<&str> =
            said.lines().into_iter().filter(|line| line.starts_with("next start ")).collect();
        assert_eq!(starts.len(), 2, "{said}");
        for start in starts {
            let agents = start.split_once(": ").map_or("", |(_, agents)| agents);
            assert!(!agents.contains(',') && agents.ends_with(" works"), "cut {cut_at}: {start} {said}");
        }
    }
    panic!("the story never ended");
}
