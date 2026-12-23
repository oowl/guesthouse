//! The guest's scripts, read as they are in the repo: that every one the app sends is there, and rules
//! that hold for all of them. What each script does is tested by running it, in guest/scripts.

#![cfg(target_os = "linux")]

use guesthouse_remote_view_core::install::TAKE_OVER_MARK;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const TAKE_OVER_SCRIPTS: &str = "guest/drivers/windows-display/setup";

fn repo(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(path)
}

fn read(path: &str) -> String {
    fs::read_to_string(repo(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn guest(name: &str) -> String {
    read(&format!("guest/windows/{name}"))
}

/// Every PowerShell file in a folder of the repo, by name.
fn scripts_in(folder: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = fs::read_dir(repo(folder))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".ps1"))
        .map(|name| (name.clone(), read(&format!("{folder}/{name}"))))
        .collect();
    found.sort();
    found
}

/// All that gets into a guest: what the app sends and what is on the install disc.
fn sent() -> Vec<(String, String)> {
    ["guest/windows", TAKE_OVER_SCRIPTS, "linux/app-core/data"].into_iter().flat_map(scripts_in).collect()
}

/// A script's lines that do something, without the ones that are only a comment.
fn working_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.trim_start().starts_with('#'))
}

fn rust_files(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ending| ending == "rs") {
            found.push(path);
        }
    }
}

/// Each script the app names in its code is in the repo, where the packages take it from.
#[test]
fn every_script_the_app_names_is_there() {
    let mut sources = Vec::new();
    rust_files(&repo("linux/app-core/src"), &mut sources);
    let mut named: BTreeSet<String> = sources
        .iter()
        .flat_map(|path| fs::read_to_string(path).unwrap().split('"').map(str::to_owned).collect::<Vec<_>>())
        .filter(|word| word.ends_with(".ps1") || word.ends_with(".cmd"))
        .filter(|word| !word.starts_with('.'))
        .filter(|word| word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
        .collect();
    // Named by the helper it asks.
    named.extend(["clipboard-ask.ps1".to_owned(), "window-size-ask.ps1".to_owned()]);
    for expected in
        ["guest-tools.ps1", "guest-rights.ps1", "helper-stop.ps1", "setup.ps1", "SetupComplete.cmd"]
    {
        assert!(named.contains(expected), "this test no longer finds {expected} in the code");
    }
    assert!(named.len() >= 35, "this test finds too few: {named:?}");
    let missing: Vec<&String> = named
        .iter()
        .filter(|name| {
            let folders = ["guest/windows", TAKE_OVER_SCRIPTS, "linux/app-core/data"];
            !folders.iter().any(|folder| repo(folder).join(name).is_file())
        })
        .collect();
    assert!(missing.is_empty(), "the app names these and they are not there: {missing:?}");
}

/// Windows PowerShell reads a file without a mark in the guest's own code page.
#[test]
fn the_tools_scripts_are_plain_ascii() {
    for name in ["guest-tools.ps1", "handover.ps1", "uninstall.ps1", "guest-rights.ps1", "helper-stop.ps1"] {
        assert!(guest(name).is_ascii(), "{name}");
    }
}

/// The agent's token opens all of the guest. The viewer's helpers run as the user and have keys of their own,
/// which the program makes.
#[test]
fn no_helper_gets_the_token() {
    let start = guest("helper-start.ps1");
    assert!(!start.contains("icacls") && !start.contains("token"));
    for (name, text) in sent() {
        for line in working_lines(&text) {
            let gives = ["icacls", "Set-Acl", "AccessRule", "/grant"].iter().any(|word| line.contains(word));
            assert!(!(gives && line.contains("token.txt")), "{name} gives rights on the token: {line}");
        }
    }
}

/// The two scripts that ask a helper show it the key and never touch the token, and session.ps1 leaves
/// the keys to the program.
#[test]
fn the_ask_scripts_go_by_the_helpers_keys() {
    for (name, port) in [("clipboard-ask.ps1", 8766), ("window-size-ask.ps1", 8768)] {
        let text = guest(name);
        assert!(text.contains(&format!("Connect-ViewerHelper {port}")), "{name}");
        assert!(!text.contains("token.txt"), "{name}");
    }
    let session = guest("session.ps1");
    assert!(session.contains("in-session") && !session.contains("RandomNumberGenerator"));
}

/// The helper's key reaches it on its input, where no other program can read it as it could a command
/// line, and a helper that can't have its port ends, so that the next start can try again.
#[test]
fn a_helper_reads_its_key_and_ends_without_its_port() {
    let viewer = read("guest/windows/app/src/viewer/windows.rs");
    assert!(viewer.contains("std::io::stdin()"));
    assert!(viewer.contains("let Ok(listener) = TcpListener::bind(address) else { return 1 };"));
}

/// Folders and the token are guest-rights.ps1's, by the accounts' numbers, and it knows nobody's name.
#[test]
fn the_folders_rules_name_no_account() {
    let rights = guest("guest-rights.ps1");
    assert!(rights.contains("token.txt") && rights.contains("'keys'"));
    // S-1-5-4 is whoever is signed in.
    for word in ["@USER@", "S-1-5-4'", "$env:USERNAME"] {
        assert!(!rights.contains(word), "{word}");
    }
}

/// Windows' groups have other names in other languages.
#[test]
fn no_script_goes_by_a_groups_english_name() {
    for (name, text) in sent() {
        if let Some(line) = working_lines(&text).find(|line| line.contains("Administrators")) {
            panic!("{name}: {line}");
        }
    }
}

#[test]
fn the_install_check_goes_by_numbers_and_finds_either_agent() {
    let check = guest("check.ps1");
    for text in [
        "$administrators = 'S-1-5-32-544'",
        "-SID $administrators",
        "'GuesthouseAgent'",
        "'Automatic'",
        "gpupv-agent",
        "$user = '@USER@'",
    ] {
        assert!(check.contains(text), "{text}");
    }
    assert!(!check.contains("gpupv$"));
}

/// The install lets only the host's end of the network reach the agent, and leaves a task that runs it
/// where the service couldn't be made.
#[test]
fn the_install_opens_the_agent_to_the_host_alone() {
    let setup = guest("setup.ps1");
    assert!(setup.contains("-RemoteAddress 10.0.2.2"));
    assert!(setup.contains("Register-ScheduledTask -TaskName 'gpupv-agent'"));
}

/// The work at the console is the helper's to start, by console.ps1, and no task's.
#[test]
fn the_consoles_work_needs_no_task() {
    let install = read(&format!("{TAKE_OVER_SCRIPTS}/install-take-over.ps1"));
    let console = guest("console.ps1");
    for text in [&guest("finish.ps1"), &install] {
        assert!(!text.contains("Register-ScheduledTask"));
    }
    assert!(install.contains("take-over.txt") && console.contains("take-over.txt"));
    assert!(console.contains("setmode.ps1"));
    assert!(guest("report.ps1").contains(r"cap\console.log"));
    let take_over = read(&format!("{TAKE_OVER_SCRIPTS}/take-over-display.ps1"));
    assert!(take_over.contains(TAKE_OVER_MARK), "remote view takes a script without it for an old one");
    assert!(!take_over.contains("$Log") && !take_over.contains("Out-File"));
}

/// A task in a person's session shows no window: Windows Terminal ignores a hidden window style, so it
/// goes through conhost. The three that make tasks for SYSTEM have no desktop to show one on.
#[test]
fn no_task_opens_a_window_in_somebodys_session() {
    for (name, text) in sent() {
        if ["setup.ps1", "guest-tools.ps1", "handover.ps1"].contains(&name.as_str()) {
            continue;
        }
        for line in working_lines(&text).filter(|line| line.contains("New-ScheduledTaskAction")) {
            assert!(line.contains("-Execute conhost.exe -Argument "), "{name}: {line}");
            assert!(
                line.contains("--headless powershell.exe") && !line.contains("WindowStyle"),
                "{name}: {line}"
            );
        }
    }
}

/// The registry entries are Windows' own to share with other programs, so the script may only ever
/// touch the ones under its own name, and never names a folder the user didn't make or install into.
#[test]
fn the_window_speed_script_removes_only_its_own_entries() {
    let script = guest("window-speed.ps1");
    assert!(script.contains("$ours = 'guesthouse-window-speed-'"));
    let removals: Vec<&str> = script.lines().filter(|line| line.contains("Remove-Item")).collect();
    assert_eq!(removals.len(), 2, "{removals:?}");
    assert!(removals[0].trim_start().starts_with("Our-Entries $key |"), "{}", removals[0]);
    assert!(removals[1].contains("SubKeyCount -eq 0") && removals[1].contains("ValueCount -eq 0"));
    assert!(script.contains("$_.FullName -ne $windows"), "Windows' own folder gets no entry");
    assert!(script.contains("WOW6432Node"), "a 32-bit program reads its own copy of the key");
}

/// Which transforms NVIDIA's driver has for a card, what they're called and which files they're in
/// is the driver's to say, and the user brings the driver. The script holds none of that: it reads
/// the INF in the guest, for the card the host names, and writes only through the one function that
/// takes an entry read from it.
#[test]
fn the_transforms_script_registers_only_what_the_drivers_inf_asks_for() {
    let script = guest("nv-media-foundation.ps1");
    let code: Vec<&str> = script.lines().filter(|line| !line.trim_start().starts_with('#')).collect();
    let id = regex::Regex::new("[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}").unwrap();
    for line in &code {
        assert!(!id.is_match(line), "a transform's ID is in the script: {line}");
        assert!(!line.to_lowercase().contains(".dll"), "a driver file is named in the script: {line}");
    }
    assert!(script.contains("[IO.File]::ReadAllLines($inf,"));
    assert!(script.trim_end().ends_with("\nRegister-Transforms $store $card"));
    assert!(!script.contains("$card ="), "the card is the host's to name");
    let writes: Vec<&&str> = code.iter().filter(|line| line.contains(".SetValue(")).collect();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert!(writes.iter().all(|line| line.contains("$key.SetValue($entry.Name, ")), "{writes:?}");
    assert_eq!(script.matches("Write-Entry $entry").count(), 1, "only an entry from the INF is written");
    for removal in ["Remove-Item", "DeleteSubKey", "DeleteValue"] {
        assert!(!script.contains(removal), "nothing in the registry is removed: {removal}");
    }
}

/// The switch for hardware transforms is Windows' own, and every maker's transforms go by it, so one
/// that someone set otherwise has to last through every start. A transform's own entries follow the
/// INF, as that is how a changed driver's are taken.
#[test]
fn the_transforms_script_leaves_the_switch_as_someone_set_it() {
    let script = guest("nv-media-foundation.ps1");
    let left = "if ($has -eq 'other' -and $entry.Key -match $switchKey) {";
    let (before, after) = script.split_once(left).expect("a switch value with other data is left");
    assert!(!before.contains("Write-Entry $entry"), "it is left before anything is written");
    assert!(after.trim_start().starts_with("$left++"), "and counted, so the start says so");
    assert!(script.contains("if (-not ($written -or $failed -or $left)) { return \"kept $all in "));
}

#[test]
fn the_amd_transforms_script_holds_no_ids_deletes_nothing_and_leaves_the_switch_alone() {
    let script = guest("amd-media-foundation.ps1");
    let code: Vec<&str> = script.lines().filter(|line| !line.trim_start().starts_with('#')).collect();
    let id = regex::Regex::new("[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}").unwrap();
    for line in &code {
        assert!(!id.is_match(line), "a transform's ID is in the script: {line}");
        assert!(!line.to_lowercase().contains(".dll"), "a driver file is named in the script: {line}");
    }
    for removal in ["Remove-Item", "DeleteSubKey", "DeleteValue"] {
        assert!(!script.contains(removal), "nothing in the registry is removed: {removal}");
    }
    let left = "if ($has -eq 'other' -and $entry.key -match $switchKey) {";
    let (before, after) = script.split_once(left).expect("a switch value with other data is left");
    assert!(!before.contains("Write-Entry $entry"), "it is left before anything is written");
    assert!(after.trim_start().starts_with("$left++"), "and counted, so the start says so");
    assert!(script.contains("if (-not ($written -or $failed -or $left)) { \"kept $all in "));
}

#[test]
fn the_answer_file_holds_no_password() {
    let answers = guest("autounattend.xml");
    assert_eq!(answers.matches("<Value>@PASSWORD@</Value>").count(), 2);
    assert_eq!(answers.matches("<PlainText>true</PlainText>").count(), 2);
}

#[test]
fn the_account_is_named_by_the_host_everywhere_the_scripts_need_it() {
    let answers = guest("autounattend.xml");
    assert_eq!(answers.matches("@USER@").count(), 4, "full name, name, display name and the sign-in");
    assert!(!answers.contains(">gpupv<"), "the default name belongs to the app, not the template");
    for name in ["finish.ps1", "check.ps1"] {
        let script = guest(name);
        assert!(script.contains("$user = '@USER@'"), "{name} takes the name from the host");
        assert!(!script.contains("gpupv$"), "{name} still matches the default name by hand");
    }
}

/// Windows is installed without a licence, and the only keys the answer file can carry are Microsoft's
/// KMS client keys, which pick an edition and activate nothing. The template itself carries none: the
/// edition and its key are filled in from the disc the machine installs from.
#[test]
fn the_only_keys_are_the_published_ones_that_activate_nothing() {
    let answers = guest("autounattend.xml");
    assert!(!answers.contains("<ProductKey>"), "the template picks its key when it is filled");
    assert!(answers.contains("<Value>@EDITION@</Value>"));
    assert!(answers.contains("@PRODUCT_KEY@"));
    let keys: Vec<&str> = guesthouse_app_core::iso::WINDOWS_EDITIONS.iter().map(|(_, key)| *key).collect();
    assert_eq!(
        keys,
        ["W269N-WFGWX-YVC9B-4J6C9-T83GX", "KBN8V-HFGQ4-MGXVD-347P6-PDQGT", "MH37W-N47XK-V7XM9-C7227-GCQG9"],
        "adding another key is a decision, and one that would activate Windows is not one this makes"
    );
}
