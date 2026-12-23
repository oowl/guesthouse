//! Guests from before 0.18, which have their programs and data together in `C:\gpupv`, and what a normal
//! user can put there in a guest that isn't one of them.

use super::*;

/// Its token, driver files, logs and own scripts, a task that runs one of them, and an agent run
/// from there.
fn guest_in_old_folder(tools: &Tools) -> Guest {
    tools.write(&[
        ("gpupv/agent.ps1", "the script agent"),
        ("gpupv/token.txt", "0011"),
        ("gpupv/setmode.ps1", "old setmode"),
        ("gpupv/idd/take-over-display.ps1", "take over"),
        ("gpupv/cap/a result.txt", "a result"),
        ("gpupv/setup.log", "setup done"),
        ("ProgramData/Guesthouse/setup.log", ""),
    ]);
    Guest {
        task: Some(("powershell.exe", "-NoProfile -File OLD/agent.ps1")),
        more: r#"
            foreach ($made in @(
                @('bare', "-File $old/setmode.ps1 -Quiet"),
                @('quoted', "-File `"$old/setmode.ps1`" 1 2"),
                @('command', "-Command `"& '$old/setmode.ps1'; & '$old/cap/a result.txt'`""),
                @('inside', "-Command `"$old/setmode.ps1 -Quiet`""),
                @('folder', "-Folder $old"),
                @('another', "-File ${old}2/setmode.ps1"))) {
                Add-Task $made[0] ([pscustomobject]@{ Execute = 'powershell.exe'; Arguments = $made[1] })
            }"#,
        ..Guest::default()
    }
}

#[test]
fn the_old_folder_moves_and_goes_after_the_hand_over() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = guest_in_old_folder(&tools);
    let broken = with_program("broken program");
    let said = tools.story(&guest, &[Start(&broken), HandOver, Start(&FIRST), HandOver, Start(&FIRST)]);
    let old = tools.old().display().to_string();
    assert!(answer(&said).starts_with(&format!("handing over; moved 6 from {old}; ")), "{said}");
    for name in ["bare", "quoted", "command"] {
        assert!(did(&said).contains(&format!("changed what the task {name} runs").as_str()), "{said}");
    }

    // The token is empty until it has its rules, and is moved into its place with them.
    let rules = did(&said).into_iter().find(|line| line.starts_with("rules of ")).unwrap();
    let wanted =
        "rules of token.txt.new with 0 bytes in it: /inheritance:r /grant:r *S-1-5-18:F *S-1-5-32-544:F";
    assert_eq!(rules.trim_end(), wanted, "{said}");
    let read = |path: PathBuf| {
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e} {said}", path.display()))
    };
    assert_eq!(read(tools.data().join("token.txt")), "0011");
    assert_eq!(read(tools.data().join("setup.log")), "setup done", "an empty one is filled");
    assert_eq!(read(tools.data().join("cap/a result.txt")), "a result");
    assert_eq!(read(tools.program().join("idd/take-over-display.ps1")), "take over");
    assert!(!crate::names(&tools.data()).iter().any(|name| name.contains("token.txt.")), "{said}");

    // A path gets quotes where it has none, and a place that has none for them is said.
    let new = tools.program().join("setmode.ps1").display().to_string();
    let result = tools.data().join("cap/a result.txt").display().to_string();
    let tasks = facts(&said, 0, "task");
    for task in [
        format!("bare Ready: powershell.exe -File \"{new}\" -Quiet"),
        format!("quoted Ready: powershell.exe -File \"{new}\" 1 2"),
        format!("command Ready: powershell.exe -Command \"& '{new}'; & '{result}'\""),
        format!("inside Ready: powershell.exe -Command \"{old}/setmode.ps1 -Quiet\""),
        format!("folder Ready: powershell.exe -Folder {old}"),
        format!("another Ready: powershell.exe -File {old}2/setmode.ps1"),
    ] {
        assert!(
            tasks.contains(&task.replace('/', std::path::MAIN_SEPARATOR_STR).as_str())
                || tasks.contains(&task.as_str()),
            "{task} {said}"
        );
    }

    // The older agent still runs from its folder until a program works.
    let in_old =
        |number| facts(&said, number, "file").iter().filter(|file| file.contains("/agent.ps1")).count();
    assert!(answer_of(&said, 1).ends_with("; the task runs the agent"), "{said}");
    assert_eq!(in_old(1), 2, "{said}");
    assert!(facts(&said, 1, "agent")[0].starts_with("of gpupv-agent"), "{said}");
    assert!(answer_of(&said, 3).ends_with(" handed over"), "{said}");
    assert!(!tools.old().exists(), "{said}");
    assert!(facts(&said, 3, "agent")[0].starts_with("of GuesthouseAgent"), "{said}");
    assert!(answer_of(&said, 4).starts_with("tools current; took away agent.ps1; "), "{said}");
}

/// Anyone may make a folder at the top of the drive. In a guest that has its token elsewhere nothing in
/// it is Guesthouse's, and least of all a DLL beside the program SYSTEM runs.
#[test]
fn a_folder_somebody_made_there_gets_nothing_in() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.write(&[("ProgramData/Guesthouse/token.txt", "0011")]);
    tools.run(&Guest::default(), &FIRST);
    tools.write(&[
        ("gpupv/version.dll", "evil"),
        ("gpupv/uninstall.exe", "evil"),
        ("gpupv/token.txt", "evil"),
        ("gpupv/idd/sign-and-install.ps1", "evil"),
    ]);
    let said = tools.run(&Guest { service: true, ..Guest::default() }, &FIRST);
    let old = tools.old().display().to_string();
    assert!(answer(&said).starts_with(&format!("tools current; took away {old} (agent ")), "{said}");
    assert!(!tools.old().exists(), "{said}");
    assert_eq!(crate::names(&tools.program()).len(), 8, "{said}");
    assert_eq!(fs::read_to_string(tools.data().join("token.txt")).unwrap(), "0011");
}

/// A Windows on a drive of the PC is not only Guesthouse's. The folder stays as it is there, and so does
/// a task that runs from it, whether the tools are new or an older release hands over.
#[test]
fn a_windows_that_also_starts_the_pc_keeps_the_folder() {
    if shell().is_none() {
        return;
    }
    let theirs = "Add-Task 'theirs' ([pscustomobject]@{ Execute = 'powershell.exe'; Arguments = \"-File $old/setmode.ps1\" })";
    for is_older in [false, true] {
        let tools = Tools::new();
        let guest = if is_older { super::handover::older_guest(&tools) } else { Guest::default() };
        let guest = Guest { starts_pc: true, more: theirs, ..guest };
        tools.write(&[("gpupv/token.txt", "0022"), ("gpupv/setmode.ps1", "theirs")]);
        let steps: &[Step] = if is_older {
            &[Start(&FIRST), HandOver, Start(&FIRST)]
        } else {
            &[Start(&FIRST), Start(&FIRST)]
        };
        let said = tools.story(&guest, steps);
        let old = tools.old().display().to_string();
        for number in 0..steps.len() {
            assert!(!answer_of(&said, number).contains(&old), "{said}");
        }
        assert!(answer_of(&said, steps.len() - 1).starts_with("tools current"), "{said}");
        if is_older {
            assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
        }
        assert_eq!(crate::names(&tools.old()), ["setmode.ps1", "token.txt"], "{said}");
        assert!(!said.stdout.contains("changed what the task theirs runs"), "{said}");
        assert_ne!(fs::read_to_string(tools.data().join("token.txt")).unwrap_or_default(), "0022", "{said}");
    }
}

/// A link in it is not followed, neither for the copy nor when it is taken away.
#[cfg(unix)]
#[test]
fn a_link_in_the_old_folder_leads_nowhere() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = guest_in_old_folder(&tools);
    tools.write(&[("elsewhere/secret.txt", "secret")]);
    std::os::unix::fs::symlink(tools.scratch.path("elsewhere"), tools.old().join("linked")).unwrap();
    std::os::unix::fs::symlink(tools.scratch.path("elsewhere/secret.txt"), tools.old().join("secret.txt"))
        .unwrap();
    let said = tools.story(&guest, &[Start(&FIRST), HandOver]);
    assert!(answer_of(&said, 1).ends_with(" handed over"), "{said}");
    assert!(!tools.old().exists(), "{said}");
    assert!(!crate::names(&tools.data()).iter().any(|name| name.contains("secret")), "{said}");
    assert_eq!(fs::read_to_string(tools.scratch.path("elsewhere/secret.txt")).unwrap(), "secret");
}
