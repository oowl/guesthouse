//! uninstall.ps1, run from the folder it deletes in a guest that has everything Guesthouse ever put
//! there, beside things that aren't Guesthouse's.

use super::*;

/// The display driver, the firewall, certificates and who runs this, over the stand-in for the rest.
/// Windows keeps its own SystemRoot, as .NET loads parts of itself by it, and may do so at any time.
const MORE_WINDOWS: &str = r#"
if (-not $env:SystemRoot) { $env:SystemRoot = Split-Path -Parent $people }
$global:level = 12288
$global:pnputil = 0
$global:devices = [ordered]@{ 'ROOT\DISPLAY\0000' = 'Root\GuesthouseDisplay'; 'PCI\VEN_10DE' = 'PCI\VEN_10DE&DEV_2B85' }
$global:rulesOfFirewall = New-Object System.Collections.ArrayList
foreach ($rule in 'gpupv-agent', 'gpupv-files', 'Remote Desktop') { [void]$global:rulesOfFirewall.Add($rule) }
function whoami.exe {
    $global:LASTEXITCODE = 0
    if ("$args" -ne '/groups /fo csv /nh') { throw "whoami doesn't know $args" }
    '"Jeder","Bekannte Gruppe","S-1-1-0","Verbindliche Gruppe"'
    "`"Verbindliche Beschriftung`",`"Bezeichnung`",`"S-1-16-$global:level`",`"`""
}
function Start-Process {
    [CmdletBinding()] param([string]$FilePath, [string]$Verb, [string[]]$ArgumentList)
    Change "asked Windows with $Verb for $FilePath $($ArgumentList -join ' ')"
}
function Get-PnpDevice {
    [CmdletBinding()] param([string]$Class)
    if ($Class -ne 'Display') { throw "no class $Class" }
    @($global:devices.Keys) | ForEach-Object { [pscustomobject]@{ InstanceId = $_ } }
}
function Get-PnpDeviceProperty {
    [CmdletBinding()] param([string]$InstanceId, [string]$KeyName)
    if ($KeyName -ne 'DEVPKEY_Device_HardwareIds') { throw "no property $KeyName" }
    [pscustomobject]@{ Data = @($global:devices[$InstanceId]) }
}
function pnputil.exe {
    Change "pnputil $args"
    $global:LASTEXITCODE = $global:pnputil
    'Microsoft PnP Utility'
    if ($args[0] -eq '/remove-device') { $global:devices.Remove($args[1]) } else { [IO.File]::Delete((Join-Path $infs $args[1])) }
}
function Get-NetFirewallRule {
    [CmdletBinding()] param([string]$DisplayName)
    if ($global:rulesOfFirewall -contains $DisplayName) { [pscustomobject]@{ DisplayName = $DisplayName } } else { Write-Error "no rule $DisplayName" }
}
function Remove-NetFirewallRule {
    [CmdletBinding()] param($InputObject)
    Change "took away the rule $($InputObject.DisplayName)"
    $global:rulesOfFirewall.Remove($InputObject.DisplayName)
}
foreach ($certificate in @(
        @('Root', 'AA', 'CN=Guesthouse display driver, this machine only'), @('Root', 'AB', 'CN=Some root'),
        @('My', 'AA', 'CN=Guesthouse display driver, this machine only'),
        @('TrustedPublisher', '0123456789ABCDEF0123456789ABCDEF01234567', 'CN=RUXN LLC'), @('TrustedPublisher', 'AC', 'CN=Another'))) {
    $key = "Cert:\LocalMachine\$($certificate[0])\$($certificate[1])"
    Add-Key $key
    $global:registry[$key]['Subject'] = $certificate[2]
}
Add-Key 'HKLM:\SOFTWARE\Guesthouse\Session'
Add-Key 'HKLM:\SOFTWARE\Guesthouse\Session\inner'
Add-Key 'HKLM:\SOFTWARE\Guesthouse\Other'
foreach ($hive in 'S-1-5-21-7-1001', 'S-1-5-18') { Add-Key "Registry::HKEY_USERS\$hive\Software\Guesthouse\GuestApp" }
Add-Key 'Registry::HKEY_USERS\S-1-5-19\Software\Another'
$global:registry[$runKey]['Another'] = 'x'
foreach ($made in @(
        @('gpupv-lean', 'conhost.exe', ''), @('guesthouse-share', 'conhost.exe', ''),
        @('Guesthouse screen helper', "$programs/guesthouse-screen-helper.exe", ''),
        @('of a script', 'powershell.exe', "-File `"$data/x.ps1`""),
        @('Guesthouse Clipboard', "$programs/guesthouse-clipboard.exe", ''),
        @('of the Mac', 'powershell.exe', "-File `"$programs/guesthouse-start.ps1`""),
        @('Another', 'powershell.exe', "-File `"${programs}2/x.ps1`""))) {
    Add-Task $made[0] ([pscustomobject]@{ Execute = $made[1]; Arguments = $made[2] })
}
[void](New-Process "$programs/guesthouse-guest-app.exe" "`"$programs/guesthouse-guest-app.exe`" --tray" 4)
[void](New-Process 'powershell.exe' "powershell.exe -File `"$data/x.ps1`"" 4)
[void](New-Process 'powershell.exe' "powershell.exe -Command `"& '$programs/console.ps1'`"" 4)
[void](New-Process 'powershell.exe' "powershell.exe -Command `"notepad '$programs/console.ps1'`"" 4)
[void](New-Process "$programs/guesthouse-clipboard.exe" "$programs/guesthouse-clipboard.exe" 4)
# The uninstaller, which is in the folder, runs the PowerShell this is.
$uninstaller = New-Process "$programs/uninstall.exe" "`"$programs/uninstall.exe`" --uninstall" 4
$this = New-Process 'powershell.exe' "powershell.exe -File `"$programs/uninstall.ps1`" -Quiet" $uninstaller.ProcessId
$this.ProcessId = $PID
"#;

const DONE: &str = "Guesthouse guest tools are uninstalled";
const RESTART: &str = "Windows has to restart to finish taking the display driver out";

fn full_guest(tools: &Tools) -> Guest {
    tools.run(&Guest::default(), &FIRST);
    tools.write(&[
        ("Program Files/Guesthouse/publisher.txt", "0123456789abcdef0123456789abcdef01234567\r\n"),
        ("Program Files/Guesthouse/idd/pkg/GuesthouseDisplay.inf", "ours"),
        ("Program Files/Guesthouse2/keep.txt", "another's"),
        ("ProgramData/Guesthouse/token.txt", "0011"),
        ("ProgramData/Guesthouse/take-over.txt", "1920 1080 60"),
        ("ProgramData/Guesthouse/keys/files.key", "key"),
        ("gpupv/left.txt", "left"),
        ("Users/me/AppData/Local/Guesthouse/recipe/run.pid", "1"),
        ("Users/me/AppData/Local/Another/keep.txt", "keep"),
        ("Users/other/Documents/keep.txt", "keep"),
        ("INF/oem1.inf", "[Version]\r\nCatalogFile = GuesthouseDisplay.cat ; ours\r\n"),
        ("INF/oem2.inf", "[Version]\r\nCatalogFile=nv_disp.cat\r\n; not GuesthouseDisplay.cat\r\n"),
        ("INF/oem3.inf", "[Version]\r\nCatalogFile.NTamd64=\"GuesthouseDisplay.cat\"\r\n"),
        ("INF/display.inf", "CatalogFile=GuesthouseDisplay.cat"),
    ]);
    Guest { service: true, entry_version: Some("0.22.0"), more: MORE_WINDOWS, ..Guest::default() }
}

#[test]
fn everything_of_ours_goes_and_nothing_else() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = full_guest(&tools);
    let said = tools.story(&guest, &[Uninstall("@{ Quiet = $true }")]);
    let lines = facts(&said, 0, "said");
    assert_eq!(*lines.last().unwrap(), DONE, "{said}");
    assert!(!said.stdout.contains(RESTART), "{said}");
    for folder in [tools.program(), tools.data(), tools.old()] {
        assert!(!folder.exists(), "{} {said}", folder.display());
        assert!(lines.contains(&format!("{} is removed", folder.display()).as_str()), "{said}");
    }
    let left = crate::names(&tools.scratch.path(""));
    let left: Vec<&str> =
        left.iter().map(String::as_str).filter(|name| !name.starts_with("story-")).collect();
    assert_eq!(
        left,
        [
            "INF/display.inf",
            "INF/oem2.inf",
            "Program Files/Guesthouse2/keep.txt",
            "Users/me/AppData/Local/Another/keep.txt",
            "Users/other/Documents/keep.txt",
        ],
        "{said}"
    );
    assert!(facts(&said, 0, "service").is_empty() && facts(&said, 0, "sign-in").is_empty(), "{said}");
    let tasks: Vec<&str> =
        facts(&said, 0, "task").iter().map(|task| task.split_once(" Ready").unwrap().0).collect();
    assert_eq!(tasks, ["Guesthouse Clipboard", "of the Mac", "Another"], "{said}");
    let running = facts(&said, 0, "process");
    assert_eq!(running.len(), 4, "the notepad, the Mac's, the uninstaller and this: {said}");

    let did = did(&said);
    let at = |what: &str| {
        did.iter().position(|line| line.starts_with(what)).unwrap_or_else(|| panic!("never {what}: {said}"))
    };
    assert!(at("stopped the service GuesthouseAgent") < at("deleted the service GuesthouseAgent"));
    assert!(!did.iter().any(|line| line.starts_with("stopped the task")), "it may be what runs this: {said}");
    // The device before its package, and both after what would bring its display back.
    assert!(at("took away the task gpupv-lean") < at("pnputil /remove-device ROOT\\DISPLAY\\0000"));
    assert!(at("ended guesthouse-guest-app.exe") < at("pnputil /remove-device"));
    assert!(at("pnputil /remove-device") < at("pnputil /delete-driver oem1.inf /uninstall /force"));
    at("pnputil /delete-driver oem3.inf /uninstall /force");
    assert_eq!(did.iter().filter(|line| line.starts_with("pnputil")).count(), 3, "{said}");
    let certificates: Vec<&str> =
        did.iter().filter_map(|line| line.strip_prefix("took away Cert:\\LocalMachine\\")).collect();
    assert_eq!(
        certificates,
        ["TrustedPublisher\\0123456789ABCDEF0123456789ABCDEF01234567", "Root\\AA", "My\\AA and its key"],
        "{said}"
    );
    let rules: Vec<&str> = did.iter().filter_map(|line| line.strip_prefix("took away the rule ")).collect();
    assert_eq!(rules, ["gpupv-agent", "gpupv-files"], "{said}");
    at("took away HKLM:\\SOFTWARE\\Guesthouse\\Session");
    at("took away Registry::HKEY_USERS\\S-1-5-21-7-1001\\Software\\Guesthouse\\GuestApp");
    let entry =
        "took away HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\GuesthouseGuestTools";
    assert_eq!(*did.last().unwrap(), entry, "the entry goes last: {said}");
}

/// What windows-tools' setup.ps1 turns into exit code 3010, and a step that fails and isn't the end.
#[test]
fn a_restart_is_said_last_and_a_failed_step_is_said() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = full_guest(&tools);
    let said =
        tools.story(&guest, &[Uninstall("@{ Quiet = $true; Asked = $($global:pnputil = 3010; $true) }")]);
    let lines = facts(&said, 0, "said");
    assert_eq!(lines[lines.len() - 2..], [DONE, RESTART], "{said}");
    // The setup looks for the line whole.
    let setup = fs::read_to_string(guest_script("../windows-tools/setup.ps1")).unwrap();
    assert!(setup.contains(&format!("'{RESTART}'")));

    let tools = Tools::new();
    let guest = full_guest(&tools);
    let said = tools.story(&guest, &[Uninstall("@{ Quiet = $($global:pnputil = 5; $true) }")]);
    let lines = facts(&said, 0, "said");
    assert!(lines.iter().any(|line| line.ends_with(": pnputil said 5: Microsoft PnP Utility")), "{said}");
    assert_eq!(*lines.last().unwrap(), DONE, "{said}");
    assert!(!tools.program().exists(), "{said}");
}

/// The host of a Mac has two files in the program folder.
#[test]
fn the_macs_files_stay() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = full_guest(&tools);
    tools.write(&[
        ("Program Files/Guesthouse/guesthouse-clipboard.exe", "the Mac's"),
        ("Program Files/Guesthouse/guesthouse-start.ps1", "the Mac's"),
    ]);
    let said = tools.story(&guest, &[Uninstall("@{ Quiet = $true }")]);
    assert_eq!(
        crate::names(&tools.program()),
        ["guesthouse-clipboard.exe", "guesthouse-start.ps1"],
        "{said}"
    );
    let line = format!("{} stays with the Mac's files in it", tools.program().display());
    assert!(facts(&said, 0, "said").contains(&line.as_str()), "{said}");
    assert!(!tools.data().exists(), "{said}");
}

/// A second run, and a guest that has none of it: nothing to do and nothing wrong.
#[test]
fn a_guest_with_nothing_left_has_nothing_to_say() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.write(&[("Program Files/Guesthouse/uninstall.ps1", FIRST[5].1)]);
    let more = "function whoami.exe { $global:LASTEXITCODE = 0; 'S-1-16-16384' }
        function Get-PnpDevice { [CmdletBinding()] param([string]$Class) Write-Error 'none' }
        function Get-NetFirewallRule { [CmdletBinding()] param([string]$DisplayName) Write-Error 'none' }
        if (-not $env:SystemRoot) { $env:SystemRoot = Split-Path -Parent $people }";
    let said = tools.story(&Guest { more, ..Guest::default() }, &[Uninstall("@{ Quiet = $true }")]);
    let removed = format!("{} is removed", tools.program().display());
    assert_eq!(facts(&said, 0, "said"), [removed.as_str(), DONE], "{said}");
}

/// Without an administrator's rights it asks Windows for them, once, and does nothing else.
#[test]
fn an_ordinary_user_is_asked_for_an_administrator() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = full_guest(&tools);
    let before = crate::names(&tools.program());
    let said = tools.story(
        &guest,
        &[
            Uninstall("@{ Quiet = $($global:level = 8192; $true) }"),
            Uninstall("@{ Quiet = $false }"),
            Uninstall("@{ Quiet = $true; Asked = $true }"),
        ],
    );
    let own = tools.program().join("uninstall.ps1").display().to_string();
    let asks = format!(
        "asked Windows with RunAs for powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{own}\" -Asked"
    );
    assert_eq!(facts(&said, 0, "did"), [format!("{asks} -Quiet")], "{said}");
    assert_eq!(facts(&said, 1, "did"), [asks], "{said}");
    assert!(facts(&said, 2, "did").is_empty(), "{said}");
    assert_eq!(crate::names(&tools.program()), before);
}

/// A link a person put where their own Guesthouse folder would be leads an administrator's run nowhere,
/// and neither does one inside Guesthouse's folders.
#[cfg(unix)]
#[test]
fn links_are_taken_away_and_not_followed() {
    use std::os::unix::fs::symlink;
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = full_guest(&tools);
    tools.write(&[("elsewhere/Guesthouse/keep.txt", "keep"), ("Users/evil/AppData/keep.txt", "x")]);
    let elsewhere = tools.scratch.path("elsewhere");
    symlink(&elsewhere, tools.scratch.path("Users/evil/AppData/Local")).unwrap();
    symlink(&elsewhere, tools.data().join("linked")).unwrap();
    let said = tools.story(&guest, &[Uninstall("@{ Quiet = $true }")]);
    assert!(elsewhere.join("Guesthouse/keep.txt").exists(), "{said}");
    assert!(!tools.data().exists(), "{said}");
}

/// What is in use goes at the next restart, the deepest first, and the folders after what is in them.
#[cfg(unix)]
#[test]
fn what_is_in_use_goes_when_windows_restarts() {
    use std::os::unix::fs::PermissionsExt;
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = full_guest(&tools);
    // Here a file can't be deleted from a folder that can't be written.
    let held = tools.program().join("idd/pkg");
    let rights = |mode| fs::set_permissions(&held, fs::Permissions::from_mode(mode)).unwrap();
    rights(0o555);
    if fs::write(held.join("as root"), "").is_ok() {
        return;
    }
    let said = tools.story(
        &guest,
        &[Uninstall(
            "@{ Quiet = $(Add-Type -TypeDefinition 'namespace Guesthouse { public static class AtRestart {
                public static void Delete(string path) { System.Console.WriteLine(\"at restart \" + path); } } }'; $true) }",
        )],
    );
    rights(0o755);
    let asked: Vec<String> =
        said.lines().iter().filter_map(|line| line.strip_prefix("at restart ")).map(str::to_owned).collect();
    let folder = tools.program();
    let wanted =
        [folder.join("idd/pkg/GuesthouseDisplay.inf"), held.clone(), folder.join("idd"), folder.clone()];
    assert_eq!(asked, wanted.map(|path| path.display().to_string()), "{said}");
    let line = format!("{} goes when Windows restarts", folder.display());
    assert!(facts(&said, 0, "said").contains(&line.as_str()), "{said}");
}
