//! guest-tools.ps1 and handover.ps1, run for real over files in a folder of the test's own and a Windows
//! that stands in for a guest's ([`stand_in`]). A test tells a story: starts of a machine, the
//! hand-overs they begin and restarts, one after another in one shell, each saying how it left the guest.

mod handover;
mod old_folder;
mod setup_tools;
mod stand_in;
mod uninstall;

use crate::{Said, Scratch, guest_script, quote, run, shell};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

/// The helper's end of session.ps1 as far as these scripts use it.
const SESSION: &str = "function Send-SessionRequest([string]$Request) {
    Change \"asked the session's helper to $Request\"
    foreach ($process in @($global:processes | Where-Object { $_.Name -like 'guesthouse-session-*' })) { End-Process $process.ProcessId }
}";

/// The files a start sends, the program first.
const FIRST: [(&str, &str); 6] = [
    ("guesthouse-guest.exe", "program 1"),
    ("session.ps1", SESSION),
    ("helper-link.ps1", "# the link to a helper"),
    ("console.ps1", "# the console's work"),
    ("handover.ps1", include_str!("../../windows/handover.ps1")),
    ("uninstall.ps1", include_str!("../../windows/uninstall.ps1")),
];

type Files = [(&'static str, &'static str); 6];

/// The same files with another program.
fn with_program(content: &'static str) -> Files {
    let mut files = FIRST;
    files[0].1 = content;
    files
}

/// What a story's guest has at its beginning, beside its files.
#[derive(Clone, Copy, Default)]
struct Guest {
    /// The agent's service runs, with the agent copy that is in the folder, and the helper of the
    /// session copy starts at sign-in.
    service: bool,
    entry_version: Option<&'static str>,
    host_version: Option<&'static str>,
    /// What the task from before the service runs, and its arguments. `PROGRAMS` and `OLD` in them
    /// stand for the two folders.
    task: Option<(&'static str, &'static str)>,
    /// PowerShell that adds to the guest before the story starts.
    more: &'static str,
    /// It is on a drive of the PC and also starts the PC itself.
    starts_pc: bool,
}

enum Step<'a> {
    /// A start of the machine, with the files the host sends.
    Start(&'a Files),
    /// The hand-over the start before began.
    HandOver,
    /// Windows restarts.
    Restart,
    /// The uninstall.ps1 in the folder, with these parameters as a PowerShell hashtable.
    Uninstall(&'static str),
}
use Step::{HandOver, Restart, Start, Uninstall};

/// A guest's folders.
struct Tools {
    scratch: Scratch,
}

impl Tools {
    fn new() -> Self {
        Self { scratch: Scratch::new() }
    }

    fn program(&self) -> PathBuf {
        self.scratch.path("Program Files/Guesthouse")
    }

    fn data(&self) -> PathBuf {
        self.scratch.path("ProgramData/Guesthouse")
    }

    /// Stands for `C:\gpupv`.
    fn old(&self) -> PathBuf {
        self.scratch.path("gpupv")
    }

    /// Writes files by their path from the folder that holds a guest's three.
    fn write(&self, files: &[(&str, &str)]) {
        for (name, content) in files {
            let path = self.scratch.path(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    /// One start.
    fn run(&self, guest: &Guest, files: &Files) -> Said {
        self.story(guest, &[Start(files)])
    }

    fn story(&self, guest: &Guest, steps: &[Step]) -> Said {
        self.story_cut(guest, steps, 0)
    }

    /// A story in which the power goes right before the change of this number, counted from 1, or
    /// never for 0.
    fn story_cut(&self, guest: &Guest, steps: &[Step], cut_at: u32) -> Said {
        let old = quote(&self.old());
        let mut text = format!(
            "{}\n$env:ProgramFiles = {}\n$env:ProgramData = {}\n$old = {old}\n$people = {}\n$infs = {}\n{}\n",
            stand_in::WINDOWS,
            quote(&self.scratch.path("Program Files")),
            quote(&self.scratch.path("ProgramData")),
            quote(&self.scratch.path("Users")),
            quote(&self.scratch.path("INF")),
            stand_in::STORY,
        );
        let (runs, arguments) = guest.task.unwrap_or_default();
        let programs = self.program().display().to_string();
        let placed = |words: &str| {
            // As Windows writes the path of a program, which the scripts compare with the one they know.
            let inside = format!("{programs}{}", std::path::MAIN_SEPARATOR);
            words.replace("PROGRAMS/", &inside).replace("OLD", &self.old().display().to_string())
        };
        writeln!(
            text,
            "Set-Guest ${} '{}' '{}' '{}'\n{}\n$global:cutAt = {cut_at}",
            guest.service,
            guest.entry_version.unwrap_or(""),
            placed(runs),
            placed(arguments).replace('\'', "''"),
            guest.more,
        )
        .unwrap();
        let script = fs::read_to_string(guest_script("guest-tools.ps1")).unwrap();
        assert!(script.contains(r"'C:\gpupv'"), "the old folder has to be moved into the test's own");
        let script = script.replace(r"'C:\gpupv'", &old);
        for step in steps {
            match step {
                Start(files) => {
                    let version = guest.host_version.unwrap_or("9.9.9");
                    // As linux/app-core's guest_tools.rs writes it.
                    let mut sent = String::from(if guest.starts_pc { "$alsoStartsPc = $true\n" } else { "" });
                    sent.push_str("$files = @{\n");
                    for (name, content) in *files {
                        writeln!(sent, "'{name}' = [Text.Encoding]::UTF8.GetBytes({})", quoted(content))
                            .unwrap();
                    }
                    write!(sent, "}}\n$refresh = @{{ 'setmode.ps1' = [Text.Encoding]::UTF8.GetBytes('new setmode') }}\n$version = '{version}'\n{script}").unwrap();
                    writeln!(text, "Invoke-Start {}", quoted(&sent)).unwrap();
                }
                HandOver => text.push_str("Invoke-Handover\n"),
                Restart => text.push_str("Invoke-Restart\n"),
                Uninstall(more) => writeln!(text, "Invoke-Uninstall {more}").unwrap(),
            }
        }
        // By a file, as it is longer than a command line may be.
        let file = self.scratch.path(&format!("story-{cut_at}.ps1"));
        fs::write(&file, text).unwrap();
        let said = run(shell().unwrap(), &format!("& {}", quote(&file)));
        assert_eq!(said.code, Some(0), "{said}");
        assert_eq!(said.stderr.trim(), "", "{said}");
        said
    }
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// What a step of a story said of itself, counted from 0.
fn step(said: &Said, number: usize) -> Vec<&str> {
    said.stdout
        .split("== ")
        .nth(number + 1)
        .unwrap_or_else(|| panic!("no step {number}: {said}"))
        .lines()
        .map(str::trim_end)
        .collect()
}

/// The facts of one kind a step gave, without the kind.
fn facts<'a>(said: &'a Said, number: usize, kind: &str) -> Vec<&'a str> {
    step(said, number).into_iter().filter_map(|line| line.strip_prefix(kind)?.strip_prefix(' ')).collect()
}

/// What a step answered: a start's line for the host, or the last one of the hand-over's log.
fn answer_of(said: &Said, number: usize) -> &str {
    facts(said, number, "said").first().copied().unwrap_or_else(|| panic!("no answer: {said}"))
}

fn answer(said: &Said) -> &str {
    answer_of(said, 0)
}

fn did(said: &Said) -> Vec<&str> {
    facts(said, 0, "did")
}

/// The copies of the program for a part, by name.
fn made(tools: &Tools, part: &str) -> Vec<String> {
    let mut names = crate::names(&tools.program());
    names.retain(|name| name.starts_with(part));
    names
}

/// A guest whose tools were never there gets all of them, and the next start has nothing left to do.
#[test]
fn a_new_guest_gets_the_service_the_helper_and_the_files() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let said = tools.run(&Guest::default(), &FIRST);
    assert!(answer(&said).starts_with("tools installed; the session helper is new (agent "), "{said}");
    let (agent, session) = (made(&tools, "guesthouse-agent"), made(&tools, "guesthouse-session"));
    assert_eq!((agent.len(), session.len()), (1, 1), "{said}");
    // Not started: the install's last step does that, or the hand-over.
    assert_eq!(
        facts(&said, 0, "service"),
        [format!("GuesthouseAgent {} Automatic Stopped", agent[0])],
        "{said}"
    );
    assert!(facts(&said, 0, "task").is_empty(), "{said}");
    let mut files: Vec<String> = FIRST.iter().map(|(name, _)| (*name).to_owned()).collect();
    files.extend([agent[0].clone(), session[0].clone()]);
    files.sort();
    assert_eq!(crate::names(&tools.program()), files, "{said}");
    for copy in [&agent[0], &session[0]] {
        assert_eq!(fs::read_to_string(tools.program().join(copy)).unwrap(), "program 1");
    }
    // The name helper-start.ps1 works out from the program: the start of its SHA-256.
    assert_eq!(session[0], "guesthouse-session-93f5f3d4602a.exe");
    let helper = format!("sign-in GuesthouseSession=\"{}\"", tools.program().join(&session[0]).display());
    assert!(did(&said).contains(&helper.as_str()), "{said}");

    let said = tools.run(&Guest { service: true, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("tools current (agent "), "{said}");
}

/// A new program with the service as it should be: the copies change by a hand-over, so this is only
/// the case of a program that was damaged or taken away.
#[test]
fn a_program_that_went_missing_comes_back() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.run(&Guest::default(), &FIRST);
    fs::remove_file(tools.program().join("guesthouse-guest.exe")).unwrap();
    // A copy cut short has the name of one that is whole.
    let session = made(&tools, "guesthouse-session").remove(0);
    fs::write(tools.program().join(&session), "").unwrap();
    let said = tools.run(&Guest { service: true, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("agent updated (agent "), "{said}");
    assert_eq!(fs::read_to_string(tools.program().join(&session)).unwrap(), "program 1");
}

/// Every start: files set aside go, a read-only one is written, the app starts at sign-in, setmode.ps1 is
/// brought up to date only where it is, and what older guests ran on their own is ended.
#[test]
fn a_start_clears_up_after_older_tools() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.run(&Guest::default(), &FIRST);
    tools.write(&[
        ("Program Files/Guesthouse/guesthouse-guest.exe.old-123", "set aside"),
        ("Program Files/Guesthouse/part-guesthouse-guest.exe", "half a prog"),
        ("Program Files/Guesthouse/guesthouse-agent-000000000000.exe.txt", "somebody's"),
        ("Program Files/Guesthouse/guesthouse-guest-app.exe", "the app"),
        ("Program Files/Guesthouse/setmode.ps1", "old setmode"),
        ("Program Files/Guesthouse/console.ps1", "old console"),
    ]);
    let console = tools.program().join("console.ps1");
    let mut rights = fs::metadata(&console).unwrap().permissions();
    rights.set_readonly(true);
    fs::set_permissions(&console, rights).unwrap();
    let more = r#"
        Add-Task 'guesthouse-display' ([pscustomobject]@{ Execute = 'powershell.exe'; Arguments = "-File `"C:\gone\take-over-display.ps1`" 2560 1440 120" })
        Add-Task 'gpupv-clipboard' ([pscustomobject]@{ Execute = 'powershell.exe'; Arguments = '-File x' })
        $global:tasks['gpupv-clipboard'].State = 'Running'
        Add-Task 'somebodys' ([pscustomobject]@{ Execute = 'powershell.exe'; Arguments = '-File y' })
        [void](New-Process 'powershell.exe' 'powershell.exe -File "C:\Program Files\Guesthouse\clipboard.ps1"' 4)
        [void](New-Process 'powershell.exe' 'powershell.exe -File C:\gpupv\files.ps1 -Port 8767' 4)
        [void](New-Process 'powershell.exe' 'powershell.exe -File "C:\Users\me\Guesthouse\clipboard.ps1.txt"' 4)
        [void](New-Process 'powershell.exe' 'powershell.exe -File "C:\Program Files\Guesthouse\window-size.ps1"' @($global:processes | Where-Object { $_.Name -like 'guesthouse-session-*' })[0].ProcessId)
    "#;
    let guest = Guest { service: true, more, ..Guest::default() };
    let said = tools.run(&guest, &FIRST);
    assert!(
        answer(&said).starts_with(
            "tools current; refreshed setmode.ps1; took away the task guesthouse-display; \
             took away the task gpupv-clipboard; ended 2 helper(s) from before; the window app starts at sign-in (agent "
        ),
        "{said}"
    );
    assert_eq!(fs::read_to_string(tools.data().join("take-over.txt")).unwrap(), "2560 1440 120\r\n");
    assert_eq!(fs::read_to_string(tools.program().join("setmode.ps1")).unwrap(), "new setmode");
    assert_eq!(fs::read_to_string(&console).unwrap(), FIRST[3].1);
    let left = crate::names(&tools.program());
    assert!(!left.iter().any(|name| name.contains(".old-") || name.starts_with("part-")), "{left:?}");
    assert!(left.contains(&"guesthouse-agent-000000000000.exe.txt".to_owned()), "{left:?}");
    assert_eq!(facts(&said, 0, "task").len(), 1, "{said}");
    assert_eq!(facts(&said, 0, "process").iter().filter(|line| line.contains(".ps1")).count(), 2, "{said}");
    let app =
        format!("GuesthouseApp=\"{}\" --tray", tools.program().join("guesthouse-guest-app.exe").display());
    assert!(facts(&said, 0, "sign-in").contains(&app.as_str()), "{said}");
}

/// What can't be done is an answer too, and leaves the guest as it was.
#[test]
fn a_start_that_fails_says_why_and_changes_nothing() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.run(&Guest::default(), &FIRST);
    let before = crate::names(&tools.program());
    let mut files = with_program("");
    files[1].1 = "another session.ps1";
    let guest = Guest { service: true, ..Guest::default() };
    let said = tools.run(&guest, &files);
    assert!(
        answer(&said).starts_with("FAILED: guesthouse-guest.exe came with nothing in it (agent "),
        "{said}"
    );
    assert_eq!(crate::names(&tools.program()), before);
    assert_eq!(fs::read_to_string(tools.program().join("session.ps1")).unwrap(), SESSION);
    assert!(did(&said).is_empty(), "{said}");

    // An answer never gets longer than the agent's line, and its end stays whole.
    let more = r#"
        Add-Task 'gpupv-setmode' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
        Add-Task 'guesthouse-display' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
        Add-Task 'gpupv-clipboard' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
        Add-Task 'gpupv-files' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
        Add-Task 'gpupv-window-size' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
        Add-Task 'gpupv-app-windows' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
        Add-Task 'gpupv-idle-input' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
        Add-Task 'gpupv-share' ([pscustomobject]@{ Execute = 'x'; Arguments = '' })
    "#;
    let said = tools.run(&Guest { service: true, more, ..Guest::default() }, &FIRST);
    let line = answer(&said);
    assert!(line.len() < 220 && line.contains(" more (agent ") && line.ends_with(')'), "{said}");
}
