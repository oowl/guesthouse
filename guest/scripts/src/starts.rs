//! The scripts the host sends to have something run on: a recipe's steps, lean Windows and the shared
//! folder. Windows' own commands are stood in for and say what they were given; the guest's two folders
//! are a scratch folder's.

use crate::{Said, Scratch, guest_script, moved, quote, run, shell};
use std::fs;
use std::path::PathBuf;

/// `steps` and `runner`, as the host sends them.
const SENT: &str = "$data = 'c3RlcHM='\n$runner = 'cnVubmVy'\n";

const TASKS: &str = r#"
function Stop-ScheduledTask($TaskName, $ErrorAction) { "stop $TaskName" }
function New-ScheduledTaskAction($Execute, $Argument) { "$Execute $Argument" }
function New-ScheduledTaskPrincipal($UserId, $LogonType, $RunLevel) { "$UserId $LogonType $RunLevel" }
function New-ScheduledTaskSettingsSet([switch]$AllowStartIfOnBatteries, [switch]$DontStopIfGoingOnBatteries, $ExecutionTimeLimit) {
    "batteries $($AllowStartIfOnBatteries -and $DontStopIfGoingOnBatteries) limit $([int]$ExecutionTimeLimit.TotalMinutes)"
}
function Register-ScheduledTask($TaskName, $Action, $Principal, $Settings, [switch]$Force) {
    if ($global:refuses) { throw 'Access is denied.' }
    $Action, $Principal, $Settings | ForEach-Object { "$TaskName`: $_" | Out-Host }
}
function Start-ScheduledTask($TaskName) { "start $TaskName" | Out-Host }
"#;

struct Guest(Scratch);

impl Guest {
    fn new(session: &str) -> Self {
        let guest = Self(Scratch::new());
        fs::create_dir_all(guest.programs()).unwrap();
        fs::create_dir_all(guest.data()).unwrap();
        fs::write(guest.programs().join("session.ps1"), session).unwrap();
        guest
    }

    fn programs(&self) -> PathBuf {
        self.0.path("Program Files").join("Guesthouse")
    }

    fn data(&self) -> PathBuf {
        self.0.path("ProgramData").join("Guesthouse")
    }

    /// Runs `before` and then the script, with this guest's folders in place of Windows'.
    fn run(&self, script: &str, before: &str) -> Said {
        let text = moved(
            &fs::read_to_string(guest_script(script)).unwrap(),
            &[
                (r"C:\Program Files\Guesthouse", &self.programs()),
                (r"C:\ProgramData\Guesthouse", &self.data()),
            ],
        );
        let said = run(shell().unwrap(), &format!("{before}\n{text}"));
        assert_eq!(said.code, Some(0), "{said}");
        said
    }
}

fn recipe(guest: &Guest, more: &str) -> Said {
    // Only Windows knows accounts by number.
    let profile = quote(&guest.0.path("Users/Zoe B"));
    let before = format!(
        "{SENT}{TASKS}
        function Get-ItemProperty($LiteralPath, $Name, $ErrorAction) {{ [pscustomobject]@{{ ProfileImagePath = {profile} }} }}
        function Get-CimInstance($Class, $Filter, $ErrorAction) {{ if ($Filter -eq 'ProcessId = 4711') {{ [pscustomobject]@{{ CommandLine = $global:runs }} }} }}
        function taskkill.exe {{ \"taskkill $args\" | Out-Host }}
        {more}"
    );
    let text = fs::read_to_string(guest_script("recipe-start.ps1")).unwrap();
    let number =
        "([Security.Principal.NTAccount]$account).Translate([Security.Principal.SecurityIdentifier]).Value";
    assert!(text.contains(number));
    let patched = guest.0.path("recipe-start.ps1");
    fs::write(&patched, text.replace(number, "'S-1-5-21-1'")).unwrap();
    guest.run(patched.to_str().unwrap(), &before)
}

#[test]
fn a_recipe_s_steps_start_as_the_account_in_a_folder_of_its_own() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new(r"function Get-SessionUser { 'WIN\Zoe B' }");
    let folder = guest.data().join("recipe");
    fs::create_dir_all(folder.join("old")).unwrap();
    fs::write(folder.join("old").join("left"), "").unwrap();
    let said = recipe(&guest, "");
    assert!(said.stderr.is_empty(), "{said}");
    assert_eq!(said.last(), "started", "{said}");
    assert_eq!(crate::names(&folder), ["data.json", "work.txt"]);
    assert_eq!(fs::read_to_string(folder.join("data.json")).unwrap(), "steps");
    assert_eq!(fs::read_to_string(guest.programs().join("recipe-run.ps1")).unwrap(), "runner");
    let work = fs::read_to_string(folder.join("work.txt")).unwrap();
    let work = work.strip_prefix('\u{feff}').expect("the host's Get-Content needs the mark").trim_end();
    assert!(work.contains("Zoe B"), "{work}");
    assert!(!std::path::Path::new(work).exists(), "SYSTEM makes nothing in the profile");
    let runner = guest.programs().join("recipe-run.ps1");
    let runs = format!(
        "gpupv-recipe: conhost.exe --headless powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{}\" -Work \"{work}\"",
        runner.display()
    );
    let lines = said.lines();
    assert!(lines.contains(&runs.as_str()), "{runs}{said}");
    assert!(lines.contains(&r"gpupv-recipe: WIN\Zoe B Interactive Highest"), "{said}");
    assert!(lines.contains(&"gpupv-recipe: batteries True limit 0"), "{said}");

    // The next run has a folder of its own.
    recipe(&guest, "");
    assert!(!fs::read_to_string(folder.join("work.txt")).unwrap().contains(work));
}

/// The number the earlier run left can be any program's by now.
#[test]
fn only_an_earlier_run_of_the_steps_is_ended() {
    if shell().is_none() {
        return;
    }
    let runner = |guest: &Guest| guest.programs().join("recipe-run.ps1").display().to_string();
    for (left, command, ends) in [
        ("4711\r\n", "powershell.exe -File \"RUNNER\" -Work \"x\"", true),
        ("4711\r\n", "notepad.exe RUNNER", false),
        ("4711 /IM x\r\n", "powershell.exe -File \"RUNNER\" -Work \"x\"", false),
        ("99\r\n", "powershell.exe -File \"RUNNER\" -Work \"x\"", false),
    ] {
        let guest = Guest::new(r"function Get-SessionUser { 'WIN\Al' }");
        let work = guest.0.path("earlier work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("run.pid"), left).unwrap();
        fs::create_dir_all(guest.data().join("recipe")).unwrap();
        fs::write(guest.data().join("recipe").join("work.txt"), work.display().to_string()).unwrap();
        let said =
            recipe(&guest, &format!("$global:runs = '{}'", command.replace("RUNNER", &runner(&guest))));
        assert_eq!(said.lines().contains(&"taskkill /PID 4711 /T /F"), ends, "{left} {command}{said}");
        assert_eq!(said.last(), "started", "{said}");
    }
}

/// The host takes any answer with "started" in it.
#[test]
fn steps_that_did_not_start_do_not_say_so() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new("function Get-SessionUser { }");
    assert_eq!(recipe(&guest, "").lines(), ["nobody is logged in"]);
    assert!(!guest.data().join("recipe").exists());
    let guest = Guest::new(r"function Get-SessionUser { 'WIN\Al' }");
    let said = recipe(&guest, "function Get-ItemProperty { }");
    assert_eq!(said.lines(), [r"no profile folder for WIN\Al"], "{said}");
    let said = recipe(&guest, "$global:refuses = $true");
    assert_eq!(said.last(), "the steps' task could not be made: Access is denied.", "{said}");
    assert!(!said.stdout.contains("started"), "{said}");
}

#[test]
fn lean_windows_runs_as_system_and_writes_where_the_host_reads() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new("");
    let folder = guest.data().join("lean");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("status.txt"), "end 0").unwrap();
    let said = guest.run("lean-start.ps1", &format!("{SENT}{TASKS}"));
    assert!(said.stderr.is_empty(), "{said}");
    assert_eq!(crate::names(&folder), ["data.json"], "the last run's end isn't this one's");
    assert_eq!(fs::read_to_string(guest.programs().join("lean.ps1")).unwrap(), "runner");
    let quoted = |path: PathBuf| format!("\"{}\"", path.display());
    let runs = format!(
        "gpupv-lean: conhost.exe --headless powershell.exe -NoProfile -ExecutionPolicy Bypass -File {} -Data {} -Status {}",
        quoted(guest.programs().join("lean.ps1")),
        quoted(folder.join("data.json")),
        quoted(folder.join("status.txt"))
    );
    let settings = "gpupv-lean: batteries True limit 30";
    let user = "gpupv-lean: S-1-5-18 ServiceAccount Highest";
    let slashes = |text: &str| text.replace('\\', "/");
    let lines: Vec<String> = said.lines().into_iter().map(slashes).collect();
    assert_eq!(
        lines,
        ["stop gpupv-lean", &slashes(&runs), user, settings, "start gpupv-lean", "started"],
        "{said}"
    );
}

/// What the host takes from the answer (linux/app-core/src/actions/desktop.rs).
fn shared(said: &Said) -> bool {
    said.stdout.replace("not mapped", "").contains("mapped")
}

#[test]
fn the_shared_folder_is_mapped_in_the_session() {
    if shell().is_none() {
        return;
    }
    let service = "function Get-ItemProperty($LiteralPath, $Name, $ErrorAction) { [pscustomobject]@{ FileSizeLimitInBytes = $global:limit } }
        function Set-ItemProperty($LiteralPath, $Name, $Value, $Type, $ErrorAction) { \"$Name $Type $('{0:x}' -f $Value)\" }
        function Stop-Service($Name, [switch]$Force, $ErrorAction, $WarningAction) { \"stop $Name\" }
        function Start-Service($Name, $ErrorAction, $WarningAction) { \"start $Name\" }";
    let session = |result: &str| {
        Guest::new(&format!(
            "function Invoke-SessionCommand([string]$Command, [int]$Seconds) {{ \"$Seconds $Command\" | Out-Host; [pscustomobject]@{{ {result} }} }}"
        ))
    };
    let guest = session("Ran = $true; Nobody = $false; Trouble = ''; Code = 0");
    let script = fs::read_to_string(guest_script("share-start.ps1")).unwrap();
    assert_eq!(script.matches("@SHARE_ADDRESS@").count(), 1);
    let sent = guest.0.path("share-start.ps1");
    fs::write(&sent, script.replace("@SHARE_ADDRESS@", "http://10.0.2.4/0a1b/")).unwrap();
    let share = |guest: &Guest, limit: &str| {
        let said = guest.run(sent.to_str().unwrap(), &format!("{service}\n$global:limit = {limit}"));
        assert!(said.stderr.is_empty(), "{said}");
        said
    };
    let said = share(&guest, "50000000");
    let lines = said.lines();
    assert_eq!(
        lines[..3],
        ["FileSizeLimitInBytes DWord ffffffff", "stop WebClient", "start WebClient"],
        "{said}"
    );
    assert!(lines[3].starts_with("20 ") && lines[3].contains("Contains('0a1b')"), "{said}");
    assert!(lines[3].contains("net.exe use * 'http://10.0.2.4/0a1b/' /persistent:no"), "{said}");
    assert!(said.last() == "mapped" && shared(&said), "{said}");
    // Windows PowerShell reads the value as a number of either kind.
    for limit in ["4294967295", "-1"] {
        assert_eq!(share(&guest, limit).lines()[0], "start WebClient");
    }
    for (result, answer) in [
        ("Ran = $true; Nobody = $false; Trouble = ''; Code = 2", "not mapped"),
        (
            "Ran = $false; Nobody = $true; Trouble = 'nobody is logged in'; Code = $null",
            "nobody is logged in",
        ),
        (
            "Ran = $false; Nobody = $false; Trouble = 'it was mapped'; Code = $null",
            "not mapped: it was connected",
        ),
    ] {
        let said = share(&session(result), "-1");
        assert!(said.last() == answer && !shared(&said), "{said}");
    }
}

/// The command for the session, over a net.exe that lists one drive.
#[test]
fn a_folder_that_is_mapped_already_is_not_mapped_again() {
    let Some(shell) = shell() else { return };
    let script = fs::read_to_string(guest_script("share-start.ps1")).unwrap();
    let line = script.lines().find(|line| line.trim_start().starts_with("$map = ")).unwrap();
    let net = r"function net.exe { if ($args.Count -gt 1) { $global:LASTEXITCODE = 0; 'maps ' + ($args -join ' ') } else { 'OK  Z:  \\10.0.2.4\0a1b  Web Client Network' } }";
    for (key, maps) in [("0a1b", false), ("ffff", true)] {
        let address = format!("http://10.0.2.4/{key}/");
        let said = run(
            shell,
            &format!(
                "{net}\n$key = '{key}'\n$address = '{address}'\n{line}\n& ([scriptblock]::Create($map))"
            ),
        );
        assert_eq!(said.code, Some(0), "{said}");
        let wanted = format!("maps use * {address} /persistent:no");
        assert_eq!(said.lines(), if maps { vec![wanted.as_str()] } else { vec![] }, "{said}");
    }
}
