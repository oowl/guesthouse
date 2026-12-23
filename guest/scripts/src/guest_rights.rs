//! guest-rights.ps1, sent as the host sends it, over real files and links. On Windows the rules are
//! Windows' own and this has to run as an administrator, as CI does. Elsewhere [`RULES`] stands in for them:
//! it keeps each file's rules by the file and not by its name, and passes a folder's on to what is in it,
//! as Windows does, so a second name of a file outside shows what happened to that file.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use std::fs;
use std::path::Path;

const RULES: &str = r#"
$global:kept = @{}
function Get-Id([string]$Path) { & stat -c '%i %W' -- $Path }
function Get-Passed($Rules, [bool]$ToFolder) {
    foreach ($rule in @($Rules.Own) + @($Rules.Passed)) {
        if ($rule -match '^\(A;OICI(ID)?;(?<rest>.*)$') { "(A;$(if ($ToFolder) { 'OICI' })ID;$($Matches['rest'])" }
    }
}
function Get-Kept([string]$Path) {
    $id = Get-Id $Path
    if (-not $global:kept[$id]) {
        $above = $global:kept[(Get-Id (Split-Path -Parent $Path))]
        $passed = if ($above) { @(Get-Passed $above ([IO.Directory]::Exists($Path))) } else { @() }
        $global:kept[$id] = [pscustomobject]@{ Owner = 'SY'; Closed = $false; Own = @(); Passed = $passed; Refuses = $false }
    }
    $global:kept[$id]
}
function Set-Kept([string]$Path, [string]$Owner, [string[]]$Own, [bool]$Closed) {
    $kept = Get-Kept $Path
    $kept.Owner = $Owner; $kept.Own = $Own; $kept.Closed = $Closed
    if ($Closed) { $kept.Passed = @() }
}
function Pass-On([string]$Folder) {
    $rules = Get-Kept $Folder
    foreach ($item in [IO.DirectoryInfo]::new($Folder).GetFileSystemInfos()) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
        $inside = Get-Kept $item.FullName
        if ($inside.Closed) { continue }
        $isFolder = $item -is [IO.DirectoryInfo]
        $inside.Passed = @(Get-Passed $rules $isFolder)
        if ($item.Name -like 'token.txt*' -and "$($inside.Passed)" -like '*;BU)*') { [Console]::Out.WriteLine("opened $($item.Name)") }
        if ($isFolder) { Pass-On $item.FullName }
    }
}
function Get-Acl {
    [CmdletBinding()] param([string]$LiteralPath)
    $kept = Get-Kept $LiteralPath
    if ($kept.Refuses) { throw "Attempted to perform an unauthorized operation on $LiteralPath" }
    [pscustomobject]@{ Sddl = "O:$($kept.Owner)G:SYD:$(if ($kept.Closed) { 'P' })AI$(@($kept.Own) + @($kept.Passed) -join '')" } |
        Add-Member -PassThru ScriptMethod SetSecurityDescriptorSddlForm {
            param($Text, $Sections)
            if ($Sections -ne 'Owner, Access') { throw "sections $Sections" }
            $this.Sddl = $Text
        }
}
function Set-Acl {
    [CmdletBinding()] param([string]$LiteralPath, $AclObject)
    $text = [regex]::Match($AclObject.Sddl, '^O:(?<owner>\w\w)D:(?<closed>P?)(?<own>(\([^)]*\))*)$')
    if (-not $text.Success) { throw "no rules: $($AclObject.Sddl)" }
    [Console]::Out.WriteLine("set $(Split-Path -Leaf $LiteralPath)")
    $own = @([regex]::Matches($text.Groups['own'].Value, '\([^)]*\)') | ForEach-Object { $_.Value })
    Set-Kept $LiteralPath $text.Groups['owner'].Value $own ($text.Groups['closed'].Value -eq 'P')
    $kept = Get-Kept $LiteralPath
    if (-not $kept.Closed) { $kept.Passed = @(Get-Passed (Get-Kept (Split-Path -Parent $LiteralPath)) ([IO.Directory]::Exists($LiteralPath))) }
    if ([IO.Directory]::Exists($LiteralPath)) { Pass-On $LiteralPath }
}
function takeown.exe { [Console]::Out.WriteLine("takeown $args") }
function icacls.exe { [Console]::Out.WriteLine("icacls $args") }
# What a folder from before had: anyone may write in it, and the account owns what it made.
function Set-Loose([string]$Path) {
    Set-Kept $Path 'S-1-5-21-7-1001' @('(A;OICI;FA;;;SY)', '(A;OICI;FA;;;S-1-5-21-7-1001)', '(A;OICI;0x1200a9;;;BU)') $true
    Pass-On $Path
}
# Rules of its own, for the account that made it, and none from above.
function Set-Own([string]$Path) { Set-Kept $Path 'S-1-5-21-7-1001' @('(A;;FA;;;S-1-5-21-7-1001)') $true }
function Set-Refusing([string]$Path) { (Get-Kept $Path).Refuses = $true }
"#;

/// The same words over Windows' own rules.
const WINDOWS_RULES: &str = r#"
function Set-Acl {
    [CmdletBinding()] param([string]$LiteralPath, $AclObject)
    [Console]::Out.WriteLine("set $(Split-Path -Leaf $LiteralPath)")
    Microsoft.PowerShell.Security\Set-Acl @PSBoundParameters
}
function Set-Loose([string]$Path) { & icacls.exe $Path /grant '*S-1-5-11:(OI)(CI)F' /T /Q | Out-Null }
function Set-Own([string]$Path) { & icacls.exe $Path /inheritance:d /Q | Out-Null }
"#;

/// What of the registry the script looks at, and a way to say each file's rules.
const COMMON: &str = r#"
$global:setup = @{ SystemSetupInProgress = 0; OOBEInProgress = 0 }
function Get-ItemProperty {
    [CmdletBinding()] param([string]$LiteralPath, [string]$Name)
    if ($LiteralPath -eq 'HKLM:\SYSTEM\Setup') { return [pscustomobject]$global:setup }
    Write-Error "no $LiteralPath"
}
function Show-Rules([string]$Path) {
    $text = (Get-Acl -LiteralPath $Path).Sddl -replace 'G:.*?D:', 'D:' -replace 'D:(P?)[A-Z]*', 'D:$1'
    $rules = @([regex]::Matches($text, '\([^)]*\)') | ForEach-Object { $_.Value } | Sort-Object) -join ''
    $name = '{0}/{1}' -f (Split-Path -Leaf (Split-Path -Parent $Path)), (Split-Path -Leaf $Path)
    [Console]::Out.WriteLine('rules {0} {1}{2}', $name, ($text -replace '\(.*$', ''), $rules)
}
"#;

const FOLDER: &str = "D:P(A;OICI;0x1200a9;;;BU)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)";
const FILE_INSIDE: &str = "D:(A;ID;0x1200a9;;;BU)(A;ID;FA;;;BA)(A;ID;FA;;;SY)";
const FOLDER_INSIDE: &str = "D:(A;OICIID;0x1200a9;;;BU)(A;OICIID;FA;;;BA)(A;OICIID;FA;;;SY)";
const TOKEN: &str = "D:P(A;;FA;;;BA)(A;;FA;;;SY)";
const KEYS: &str = "D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)";
const KEY: &str = "D:(A;ID;FA;;;BA)(A;ID;FA;;;SY)";

struct Guest(Scratch);

impl Guest {
    fn new() -> Self {
        let guest = Self(Scratch::new());
        for (name, content) in [
            ("Program Files/Guesthouse/guesthouse-guest.exe", "program"),
            ("Program Files/Guesthouse/idd/take-over-display.ps1", "take over"),
            ("ProgramData/Guesthouse/token.txt", "0011"),
            ("ProgramData/Guesthouse/token.txt.new", ""),
            ("ProgramData/Guesthouse/keys/files.key", "key"),
            ("ProgramData/Guesthouse/logs/a log.txt", "log"),
            ("Windows/Panther/unattend.xml", "password"),
            ("elsewhere/secret.txt", "secret"),
        ] {
            let path = guest.0.path(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        guest
    }

    /// Runs the script `times` times after `before`, and says the rules of these files after it.
    fn run(&self, before: &str, times: usize, show: &[&str]) -> Said {
        let text = |name| fs::read_to_string(guest_script(name)).unwrap();
        // As linux/app-core's install.rs puts them together.
        let sent = format!("{}\n{}", text("logon-secret.ps1"), text("guest-rights.ps1"));
        assert!(sent.contains(r"'C:\gpupv'"), "the old folder has to be moved into the test's own");
        let sent = sent.replace(r"'C:\gpupv'", &quote(&self.0.path("gpupv")));
        let sent_file = self.0.path("sent.ps1");
        fs::write(&sent_file, sent).unwrap();
        let folders = ["Program Files", "ProgramData", "Windows"].map(|name| quote(&self.0.path(name)));
        let show: String =
            show.iter().map(|name| format!("Show-Rules {}\n", quote(&self.0.path(name)))).collect();
        let once = format!(
            "'== run'\n(& {{ Invoke-Expression ([IO.File]::ReadAllText({})) 2>&1 }} | Out-String -Width 220).Trim()\n",
            quote(&sent_file)
        );
        let file = self.0.path("test.ps1");
        fs::write(
            &file,
            format!(
                "$env:ProgramFiles = {}\n$env:ProgramData = {}\n$env:windir = {}\n{}\n{COMMON}\n{}\n{before}\n{}{show}",
                folders[0],
                folders[1],
                folders[2],
                if cfg!(windows) { WINDOWS_RULES } else { RULES },
                "foreach ($folder in $env:ProgramFiles, $env:ProgramData) { 
                    $made = New-Object System.IO.DirectoryInfo \"$folder/Guesthouse\"
                    if (-not ($made.Attributes -band [IO.FileAttributes]::ReparsePoint)) { Set-Loose $made.FullName }
                }",
                once.repeat(times),
            ),
        )
        .unwrap();
        let said = run(shell().unwrap(), &format!("& {}", quote(&file)));
        assert_eq!(said.code, Some(0), "{said}");
        assert_eq!(said.stderr.trim(), "", "{said}");
        said
    }

    fn folder(&self, name: &str) -> String {
        self.0.path(name).display().to_string().replace('/', std::path::MAIN_SEPARATOR_STR)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.path(name)).unwrap_or_else(|e| format!("{name}: {e}"))
    }
}

/// The rules said of a file, whose owner has to be SYSTEM or administrators.
fn rules<'a>(said: &'a Said, name: &str) -> &'a str {
    let start = format!("rules {name} O:");
    let line = said.lines().into_iter().find_map(|line| line.strip_prefix(&start));
    let line = line.unwrap_or_else(|| panic!("nothing said of {name}: {said}"));
    let (owner, rules) = line.split_at(2);
    assert!(["BA", "SY"].contains(&owner), "{name} is {owner}'s: {said}");
    rules
}

/// What a run said, counted from 0.
fn said_in(said: &Said, number: usize) -> Vec<&str> {
    said.stdout
        .split("== run")
        .nth(number + 1)
        .unwrap()
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect()
}

fn hard_link(of: &Path, name: &Path) {
    fs::hard_link(of, name).unwrap();
}

#[test]
fn loose_folders_become_systems_and_stay_so() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new();
    let shown = [
        "Program Files/Guesthouse",
        "Program Files/Guesthouse/guesthouse-guest.exe",
        "Program Files/Guesthouse/idd",
        "Program Files/Guesthouse/idd/take-over-display.ps1",
        "ProgramData/Guesthouse",
        "ProgramData/Guesthouse/logs/a log.txt",
        "ProgramData/Guesthouse/cap",
        "ProgramData/Guesthouse/token.txt",
        "ProgramData/Guesthouse/token.txt.new",
        "ProgramData/Guesthouse/keys",
        "ProgramData/Guesthouse/keys/files.key",
    ];
    let own =
        "foreach ($name in 'guesthouse-guest.exe', 'idd') { Set-Own \"$env:ProgramFiles/Guesthouse/$name\" }
        Set-Own \"$env:ProgramData/Guesthouse/keys/files.key\"";
    let said = guest.run(own, 2, &shown);
    for (name, wanted) in [
        ("Program Files/Guesthouse", FOLDER),
        ("Guesthouse/guesthouse-guest.exe", FILE_INSIDE),
        ("Guesthouse/idd", FOLDER_INSIDE),
        ("idd/take-over-display.ps1", FILE_INSIDE),
        ("ProgramData/Guesthouse", FOLDER),
        ("logs/a log.txt", FILE_INSIDE),
        ("Guesthouse/cap", FOLDER_INSIDE),
        ("Guesthouse/token.txt", TOKEN),
        ("Guesthouse/token.txt.new", TOKEN),
        ("Guesthouse/keys", KEYS),
        ("keys/files.key", KEY),
    ] {
        assert_eq!(rules(&said, name), wanted, "{name}: {said}");
    }
    assert!(
        !said_in(&said, 0).iter().any(|line| line.starts_with("opened ")),
        "the token was open to users for a moment: {said}"
    );
    let words = [
        format!("{}: SYSTEM and administrators only", guest.folder("Program Files/Guesthouse")),
        format!("{}: SYSTEM and administrators only", guest.folder("ProgramData/Guesthouse")),
    ];
    // What is right already is left alone, and there is no old folder to speak of.
    let second = said_in(&said, 1);
    let second = &second[..second.iter().position(|line| line.starts_with("rules ")).unwrap()];
    assert_eq!(second, [words[0].as_str(), words[1].as_str(), "sign-in password: none"], "{said}");
    assert!(said_in(&said, 0).contains(&"took away the answer file"), "{said}");
    assert!(!guest.0.path("Windows/Panther/unattend.xml").exists());
    assert!(!guest.0.path("gpupv").exists());
}

/// Setup still reads its answers until the first sign-in is through.
#[test]
fn the_answer_file_stays_while_windows_is_set_up() {
    if shell().is_none() {
        return;
    }
    for still in ["SystemSetupInProgress", "OOBEInProgress"] {
        let guest = Guest::new();
        guest.run(&format!("$global:setup['{still}'] = 1"), 1, &[]);
        assert_eq!(guest.read("Windows/Panther/unattend.xml"), "password", "{still}");
    }
}

/// A second name of a file elsewhere would carry the folder's rules to that file, so it goes before any
/// rules are set. The token under one gets a file of its own, as the host has no way to send another.
#[test]
fn second_names_of_files_elsewhere_go_first() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new();
    let elsewhere = guest.0.path("elsewhere/secret.txt");
    hard_link(&elsewhere, &guest.0.path("Program Files/Guesthouse/idd/second.txt"));
    fs::rename(guest.0.path("ProgramData/Guesthouse/token.txt"), guest.0.path("elsewhere/token.txt"))
        .unwrap();
    hard_link(&guest.0.path("elsewhere/token.txt"), &guest.0.path("ProgramData/Guesthouse/token.txt"));
    let shown = ["elsewhere/secret.txt", "elsewhere/token.txt", "ProgramData/Guesthouse/token.txt"];
    let before = format!(
        "foreach ($name in 'secret.txt', 'token.txt') {{ Show-Rules (Join-Path {} $name) }}",
        quote(&guest.0.path("elsewhere"))
    );
    let said = guest.run(&before, 1, &shown);
    let told = |name: &str| -> Vec<&str> {
        let start = format!("rules elsewhere/{name} ");
        said.lines().into_iter().filter(|line| line.starts_with(&start)).collect()
    };
    for name in ["secret.txt", "token.txt"] {
        let told = told(name);
        assert_eq!(told.len(), 2, "{said}");
        assert_eq!(told[0], told[1], "the file elsewhere has other rules now: {said}");
    }
    assert!(!guest.0.path("Program Files/Guesthouse/idd/second.txt").exists(), "{said}");
    assert_eq!(guest.read("elsewhere/secret.txt"), "secret");
    assert_eq!(guest.read("ProgramData/Guesthouse/token.txt"), "0011");
    assert_eq!(rules(&said, "Guesthouse/token.txt"), TOKEN, "{said}");
    let link = format!("took away the link {}", guest.folder("Program Files/Guesthouse/idd/second.txt"));
    assert!(said_in(&said, 0).contains(&link.as_str()), "{said}");
}

/// Links are taken away and never gone through, and a folder that is one itself becomes a real one.
#[cfg(unix)]
#[test]
fn links_to_other_places_go_and_the_places_stay() {
    use std::os::unix::fs::symlink;
    if shell().is_none() {
        return;
    }
    let guest = Guest::new();
    let elsewhere = guest.0.path("elsewhere");
    let data = guest.0.path("ProgramData/Guesthouse");
    symlink(&elsewhere, data.join("logs/there")).unwrap();
    symlink(elsewhere.join("secret.txt"), data.join("secret.txt")).unwrap();
    symlink(elsewhere.join("nothing"), data.join("nowhere.txt")).unwrap();
    fs::remove_dir_all(guest.0.path("Program Files/Guesthouse")).unwrap();
    symlink(&elsewhere, guest.0.path("Program Files/Guesthouse")).unwrap();
    let said = guest.run("", 1, &["Program Files/Guesthouse", "elsewhere/secret.txt"]);
    assert_eq!(crate::names(&elsewhere), ["secret.txt"], "{said}");
    assert_eq!(rules(&said, "elsewhere/secret.txt"), "D:", "{said}");
    assert!(!guest.0.path("Program Files/Guesthouse").is_symlink(), "{said}");
    assert_eq!(rules(&said, "Program Files/Guesthouse"), FOLDER, "{said}");
    let left = crate::names(&data);
    assert_eq!(left, ["keys/files.key", "logs/a log.txt", "token.txt", "token.txt.new"], "{said}");
    assert_eq!(
        said_in(&said, 0).iter().filter(|line| line.starts_with("took away the link ")).count(),
        4,
        "{said}"
    );
}

/// A file that keeps SYSTEM out is somebody's own, and goes. A folder is said, and the rest goes on.
#[cfg(unix)]
#[test]
fn what_keeps_its_rules_goes_or_is_said() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new();
    let before = "Set-Refusing \"$env:ProgramFiles/Guesthouse/guesthouse-guest.exe\"
        Set-Refusing \"$env:ProgramData/Guesthouse/logs\"";
    let said = guest.run(before, 1, &["Program Files/Guesthouse/idd", "ProgramData/Guesthouse/token.txt"]);
    let lines = said_in(&said, 0);
    let file = guest.folder("Program Files/Guesthouse/guesthouse-guest.exe");
    assert!(lines.contains(&format!("took away {file}, whose rules can't be changed").as_str()), "{said}");
    assert!(!Path::new(&file).exists());
    let folder = guest.folder("ProgramData/Guesthouse/logs");
    assert!(lines.contains(&format!("takeown /F {folder} /A").as_str()), "{said}");
    assert!(lines.iter().any(|line| line.starts_with(&format!("{folder} keeps its rules: "))), "{said}");
    let done = format!("{}: SYSTEM and administrators only", guest.folder("ProgramData/Guesthouse"));
    assert!(lines.contains(&done.as_str()), "{said}");
    assert_eq!(rules(&said, "Guesthouse/idd"), FOLDER_INSIDE, "{said}");
    assert_eq!(rules(&said, "Guesthouse/token.txt"), TOKEN, "{said}");
}

/// The folder from before 0.18, where it is, gets the same.
#[test]
fn the_older_folder_is_kept_too() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new();
    fs::create_dir_all(guest.0.path("gpupv")).unwrap();
    fs::write(guest.0.path("gpupv/token.txt"), "0011").unwrap();
    fs::write(guest.0.path("gpupv/agent.ps1"), "agent").unwrap();
    let said = guest.run("", 1, &["gpupv", "gpupv/token.txt", "gpupv/agent.ps1"]);
    assert_eq!(rules(&said, "gpupv/token.txt"), TOKEN, "{said}");
    assert_eq!(rules(&said, "gpupv/agent.ps1"), FILE_INSIDE, "{said}");
    let line = format!("{}: SYSTEM and administrators only", guest.folder("gpupv"));
    assert!(said_in(&said, 0).contains(&line.as_str()), "{said}");
}

/// The name the token's new file has for a moment may be planted as well.
#[test]
fn a_planted_name_for_the_tokens_new_file_leads_nowhere() {
    if shell().is_none() {
        return;
    }
    let guest = Guest::new();
    let token = guest.0.path("ProgramData/Guesthouse/token.txt");
    hard_link(&token, &guest.0.path("elsewhere/token.txt"));
    hard_link(&guest.0.path("elsewhere/secret.txt"), &guest.0.path("ProgramData/Guesthouse/token.txt.own"));
    let said = guest.run("", 1, &["ProgramData/Guesthouse/token.txt"]);
    assert_eq!(guest.read("elsewhere/secret.txt"), "secret", "{said}");
    assert_eq!(guest.read("ProgramData/Guesthouse/token.txt"), "0011", "{said}");
    assert_eq!(rules(&said, "Guesthouse/token.txt"), TOKEN, "{said}");
}
