//! The scripts that start, stop and ask the viewer's helpers in the session, as the agent runs them.

use crate::{Scratch, guest_script, quote, shell};

/// What the host puts above helper-stop.ps1 is all it needs. The app windows' helper finds the file that
/// asks it to put the user's windows back while it is stopped, with two seconds for that, and the file is
/// gone after. The others are just stopped. It says nothing, and leaves the deadline for the start.
#[test]
fn a_stop_gives_the_app_windows_time_to_put_windows_back() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    std::fs::create_dir_all(scratch.path("Guesthouse")).unwrap();
    std::fs::write(
        scratch.path("Guesthouse/session.ps1"),
        "function New-HelperDeadline([double]$Seconds) { \"in $Seconds s\" }
        function Stop-ViewerHelper([string]$Name, [int]$GraceMilliseconds, $Deadline) {
            $asked = Test-Path -LiteralPath (Join-Path $env:ProgramData 'Guesthouse/app-windows.quit')
            [Console]::Out.WriteLine(\"stop $Name $GraceMilliseconds $Deadline, asked by the file: $asked\")
            'something nobody reads'
        }",
    )
    .unwrap();
    let said = crate::run(
        shell,
        &format!(
            "$env:ProgramFiles = $env:ProgramData = {folder}
            foreach ($name in 'clipboard', 'files', 'window-size', 'app-windows') {{
                & {{
                    $helperName = $name
                    $helperSeconds = 10
                    $said = . {stop}
                    \"said '$said', on with $helperDeadline\"
                }}
            }}
            \"left: $((Get-ChildItem -LiteralPath {folder} -Recurse -File -Name) -join ' ')\"",
            folder = quote(scratch.path("").as_path()),
            stop = quote(&guest_script("helper-stop.ps1")),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    let lines = said.lines();
    for (at, (name, grace, asked)) in [
        ("clipboard", 0, "False"),
        ("files", 0, "False"),
        ("window-size", 0, "False"),
        ("app-windows", 2000, "True"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            lines[at * 2],
            format!("stop {name} {grace} in 10 s, asked by the file: {asked}"),
            "{said}"
        );
        assert_eq!(lines[at * 2 + 1], "said '', on with in 10 s", "{said}");
    }
    assert!(lines[8].starts_with("left: ") && lines[8].ends_with("session.ps1"), "{said}");
    assert!(!lines[8].contains("quit"), "{said}");
}

#[test]
fn a_start_clears_the_quit_file_and_keeps_to_the_hosts_wait() {
    let start = std::fs::read_to_string(guest_script("helper-start.ps1")).unwrap();
    let clear_at = start
        .find("if ($helperName -eq 'app-windows') { Remove-Item -LiteralPath 'C:\\ProgramData\\Guesthouse\\app-windows.quit'")
        .unwrap();
    let task_start_at = start.find("Start-ViewerHelper -Name $helperName").unwrap();
    assert!(clear_at < task_start_at, "helper-start must remove app-windows.quit before starting the helper");
    assert!(start.contains("-Deadline $helperDeadline"), "helper-start must keep to the host's wait");
}

#[test]
fn helper_start_and_stop_scripts_parse_cleanly() {
    let Some(shell) = shell() else { return };
    for name in ["helper-stop.ps1", "helper-start.ps1", "clipboard-ask.ps1", "window-size-ask.ps1"] {
        let script = guest_script(name);
        let command = format!(
            "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$errors); \
             if ($errors.Count -gt 0) {{ $errors | ForEach-Object {{ $_.Message }}; exit 1 }}; 'parsed'",
            quote(&script)
        );
        let said = crate::run(shell, &command);
        assert_eq!(said.last(), "parsed", "{name}: {said}");
        assert_eq!(said.code, Some(0), "{name}: {said}");
    }
}

/// A start names the helper and nothing else: Guesthouse's program is the helper. A guest whose
/// session's helper isn't that program, as one whose tools couldn't be brought up to date, says so
/// and starts nothing; one whose is starts it, opens the port only for the helpers the host reaches
/// itself, and takes away what hosts sent for the helpers before.
#[test]
fn a_helper_starts_only_where_the_program_is_the_session_s_helper() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let program = scratch.path("Guesthouse");
    std::fs::create_dir_all(&program).unwrap();
    std::fs::write(program.join("guesthouse-guest.exe"), "program 1").unwrap();
    std::fs::write(
        program.join("session.ps1"),
        "function Start-ViewerHelper([string]$Name, [int]$Port, $Deadline, [switch]$Tell) { \"start $Name $Port $Deadline tell $Tell\" }",
    )
    .unwrap();
    for sent in ["clipboard.ps1", "app-windows.cs", "helper-proof.cs"] {
        std::fs::write(program.join(sent), "from before").unwrap();
    }
    let said = crate::run(
        shell,
        &format!(
            "$env:ProgramFiles = {folder}
            $helperDeadline = 'the deadline'
            $global:rules = @()
            function Get-NetFirewallRule($DisplayName, $ErrorAction) {{ $global:rules | Where-Object {{ $_ -like \"$DisplayName *\" }} }}
            function New-NetFirewallRule($DisplayName, $Direction, $Protocol, $LocalPort, $RemoteAddress, $Action) {{
                $global:rules += \"$DisplayName $LocalPort $RemoteAddress\"
            }}
            $global:runs = $null
            function Get-ItemProperty($LiteralPath, $Name, $ErrorAction) {{ if ($global:runs) {{ [pscustomobject]@{{ GuesthouseSession = $global:runs }} }} }}
            function Start-Helper([string]$Name) {{ $helperName = $Name; & {{ . {start} }} }}
            $program = [IO.Path]::Combine($env:ProgramFiles, 'Guesthouse')
            \"none: $(Start-Helper files)\"
            $global:runs = '\"{{0}}\"' -f (Join-Path $program 'guesthouse-session-0123456789ab.exe')
            \"before: $(Start-Helper files)\"
            \"left: $((Get-ChildItem -LiteralPath $program -Name | Sort-Object) -join ' ')\"
            $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $program 'guesthouse-guest.exe')).Hash.Substring(0, 12).ToLowerInvariant()
            $global:runs = '\"{{0}}\"' -f (Join-Path $program \"guesthouse-session-$hash.exe\")
            \"files: $(Start-Helper files)\"
            \"again: $(Start-Helper files)\"
            \"clipboard: $(Start-Helper clipboard)\"
            \"app windows: $(Start-Helper app-windows)\"
            \"window size: $(Start-Helper window-size)\"
            \"other: $(Start-Helper lean)\"
            \"rules: $($global:rules -join ', ')\"
            \"left: $((Get-ChildItem -LiteralPath $program -Name | Sort-Object) -join ' ')\"",
            folder = quote(scratch.path("").as_path()),
            start = quote(&guest_script("helper-start.ps1")),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(
        said.lines(),
        [
            "none: not available: update Guesthouse Tools",
            "before: not available: update Guesthouse Tools",
            "left: app-windows.cs clipboard.ps1 guesthouse-guest.exe helper-proof.cs session.ps1",
            "files: start files 8767 the deadline tell True",
            "again: start files 8767 the deadline tell True",
            "clipboard: start clipboard 8766 the deadline tell False",
            "app windows: start app-windows 8769 the deadline tell True",
            "window size: start window-size 8768 the deadline tell False",
            "other: not started: no helper lean",
            "rules: gpupv-files 8767 10.0.2.2, gpupv-app-windows 8769 10.0.2.2",
            "left: guesthouse-guest.exe session.ps1",
        ],
        "{said}"
    );
}
