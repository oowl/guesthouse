//! The install disc's scripts: setup.ps1, which Windows setup runs and which runs Guesthouse Tools'
//! setup, and check.ps1, which the host runs once the install is done. A setup that failed is what the
//! check says first.

use crate::{Scratch, guest_script, quote, run, shell};

/// Both parse, in the shell the guest runs them with.
#[test]
fn its_scripts_parse() {
    let Some(shell) = shell() else { return };
    for name in ["setup.ps1", "check.ps1"] {
        let command = format!(
            "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$errors); \
             if ($errors.Count -gt 0) {{ $errors | ForEach-Object {{ $_.Message }}; exit 1 }}; 'parsed'",
            quote(&guest_script(name))
        );
        let said = run(shell, &command);
        assert_eq!(said.last(), "parsed", "{name}: {said}");
    }
}

/// check.ps1's lines about Guesthouse Tools' setup, reading what setup.ps1 wrote from `result`.
fn tools_check(result: &std::path::Path) -> String {
    let check = std::fs::read_to_string(guest_script("check.ps1")).unwrap();
    let start = check.find("$missing = @()").unwrap();
    let end = check.find("$store = ").unwrap();
    let lines = check[start..end].replace(r"'C:\ProgramData\Guesthouse\tools-setup.txt'", &quote(result));
    assert!(lines.contains(&quote(result)), "check.ps1 reads tools-setup.txt");
    format!("{lines}\n\"missing: $($missing -join '|')\"")
}

/// What setup.ps1 writes of the setup is in check.ps1's answer when it failed or isn't there, and
/// nothing is when it was done.
#[test]
fn the_check_says_a_failed_tools_setup() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let result = scratch.path("tools-setup.txt");
    let check = |written: Option<&str>| {
        if let Some(text) = written {
            std::fs::write(&result, text).unwrap();
        }
        let said = run(shell, &tools_check(&result));
        assert_eq!(said.code, Some(0), "{said}");
        said.last().to_owned()
    };
    assert_eq!(check(None), "missing: Guesthouse Tools' setup: setup.ps1 said nothing of it");
    assert_eq!(
        check(Some("FAILED: Guesthouse Tools' setup: it ended with 1, and tools-setup.log says why\r\n")),
        "missing: Guesthouse Tools' setup: it ended with 1, and tools-setup.log says why"
    );
    assert_eq!(check(Some("Guesthouse Tools' setup: done\r\n")), "missing:");
}

/// Windows' own commands, which say what they were given in `did`, and a registry of a few values.
#[cfg(unix)]
const WINDOWS: &str = r#"
$global:PSDefaultParameterValues = @{}
function Did([string]$What) { [IO.File]::AppendAllText($global:did, "$What`n") }
function Get-NetFirewallRule($DisplayName, $ErrorAction) { }
function New-NetFirewallRule($DisplayName, $Direction, $Protocol, $LocalPort, $RemoteAddress, $Action, $ErrorAction) { Did "rule $DisplayName $Direction $Protocol $LocalPort $RemoteAddress $Action" }
function Get-AuthenticodeSignature($LiteralPath) { [pscustomobject]@{ Status = $global:signed } }
function Get-Service($Name, $ErrorAction) { if ($global:service) { [pscustomobject]@{ StartType = 'Automatic' } } }
function Start-Service($Name, $ErrorAction) { Did "start service $Name" }
function New-ScheduledTaskAction($Execute, $Argument) { "$Execute $Argument" }
function New-ScheduledTaskTrigger([switch]$AtStartup) { "at startup $AtStartup" }
function New-ScheduledTaskSettingsSet([switch]$AllowStartIfOnBatteries, [switch]$DontStopIfGoingOnBatteries, $ExecutionTimeLimit) { "limit $ExecutionTimeLimit" }
function Register-ScheduledTask($TaskName, $Action, $Trigger, $Settings, $User, $RunLevel, [switch]$Force, $ErrorAction) {
    $global:task = $true
    Did "task $TaskName $User $RunLevel, $Action, $Trigger, $Settings"
}
function Get-ScheduledTask($TaskName, $ErrorAction) { if ($global:task) { $TaskName } }
function Start-ScheduledTask($TaskName, $ErrorAction) { Did "start task $TaskName" }
function powercfg.exe { Did "powercfg $args"; Write-Error 'powercfg complains' }
function bcdedit.exe { Did "bcdedit $args" }
function pnputil.exe { Did "pnputil $args"; 'Added driver packages:  1' }
function New-Item($Path, [switch]$Force) { Did "key $Path" }
function Set-ItemProperty($LiteralPath, $Name, $Value, $Type, $ErrorAction) { Did "value $LiteralPath $Name $Value $Type" }
"#;

/// An install disc, and the guest setup.ps1 sets up from it, in a scratch folder.
#[cfg(unix)]
struct Disc(Scratch);

#[cfg(unix)]
impl Disc {
    /// The files every disc has, with Guesthouse Tools' setup ending with `code`.
    fn new(code: i32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let disc = Self(Scratch::new());
        disc.put("token.txt", "token");
        disc.put("setmode.ps1", "mode");
        disc.put("logon-secret.ps1", "function Save-LogonSecret { 'saved' }");
        disc.put("guest-rights.ps1", "Did \"rights $(Save-LogonSecret)\"");
        disc.put("guesthouse-guest.exe", "program");
        let asked = disc.0.path("did");
        disc.put(
            "guesthouse-tools-setup.exe",
            &format!(
                "#!/bin/sh\necho \"tools setup $* driver ${{GUESTHOUSE_DISPLAY_DRIVER:-in}}\" >> '{}'\nexit {code}\n",
                asked.display()
            ),
        );
        let setup = disc.0.path("disc/guesthouse-tools-setup.exe");
        std::fs::set_permissions(setup, std::fs::Permissions::from_mode(0o555)).unwrap();
        disc
    }

    fn put(&self, name: &str, text: &str) {
        let file = self.0.path("disc").join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        let mut rights = std::fs::metadata(&file).unwrap().permissions();
        rights.set_readonly(true);
        std::fs::set_permissions(file, rights).unwrap();
    }

    fn moved(&self, script: &str) -> String {
        let text = std::fs::read_to_string(guest_script(script)).unwrap();
        let folders = [
            (r"C:\Program Files\Guesthouse", self.0.path("Program Files/Guesthouse")),
            (r"C:\ProgramData\Guesthouse", self.data("")),
            (r"C:\Windows\System32\HostDriverStore\FileRepository", self.0.path("store")),
        ];
        crate::moved(&text, &folders.each_ref().map(|(windows, ours)| (*windows, ours.as_path())))
    }

    fn data(&self, name: &str) -> std::path::PathBuf {
        self.0.path("ProgramData/Guesthouse").join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.data(name)).unwrap_or_default().trim_start_matches('\u{feff}').to_owned()
    }

    /// Runs setup.ps1 from the disc and gives what it had Windows do.
    fn set_up(&self, before: &str) -> Vec<String> {
        self.set_up_as(&self.moved("setup.ps1"), before)
    }

    fn set_up_as(&self, text: &str, before: &str) -> Vec<String> {
        let did = self.0.path("did");
        let _ = std::fs::remove_file(&did);
        let setup = self.0.path("disc/setup.ps1");
        std::fs::write(&setup, text).unwrap();
        let said = run(
            shell().unwrap(),
            &format!("{WINDOWS}\n$global:did = {}\n{before}\n& {}", quote(&did), quote(&setup)),
        );
        assert_eq!(said.code, Some(0), "{said}");
        let done = std::fs::read_to_string(did).unwrap();
        assert!(
            self.read("setup.log").trim_end().ends_with("setup done"),
            "{}{said}",
            self.read("setup.log")
        );
        done.lines().map(str::to_owned).collect()
    }
}

/// Everything in its order, the second time as the first, and the agent's service last.
#[cfg(unix)]
#[test]
fn setup_puts_the_tools_in_and_starts_the_service_last() {
    if shell().is_none() {
        return;
    }
    let disc = Disc::new(0);
    disc.put("nvidia/nvlddmkm.sys", "driver");
    disc.put("nvidia/Display.NvContainer/x.dll", "deep");
    let log = disc.data("tools-setup.log");
    for _ in 0..2 {
        let did = disc.set_up("$global:signed = 'Valid'; $global:service = $true");
        assert_eq!(
            did,
            [
                "rights saved",
                "rule gpupv-agent Inbound TCP 8765 10.0.2.2 Allow",
                &format!("tools setup --silent --log {} driver in", log.display()),
                "powercfg /change standby-timeout-ac 0",
                "powercfg /change monitor-timeout-ac 0",
                "powercfg /hibernate off",
                "bcdedit /set {current} highestmode on",
                "start service GuesthouseAgent",
            ]
        );
        assert_eq!(disc.read("tools-setup.txt").trim_end(), "Guesthouse Tools' setup: done");
        let store = disc.0.path("store/nv_dispi.inf_amd64_gpupv");
        assert_eq!(crate::names(&store), ["Display.NvContainer/x.dll", "nvlddmkm.sys"]);
        for copy in
            [store.join("nvlddmkm.sys"), store.join("Display.NvContainer/x.dll"), disc.data("token.txt")]
        {
            assert!(!std::fs::metadata(&copy).unwrap().permissions().readonly(), "{}", copy.display());
        }
    }
    assert!(disc.data("cap").is_dir());
    assert!(!disc.read("setup.log").contains("FAILED"), "{}", disc.read("setup.log"));
}

/// The host still has to reach a guest whose tools didn't go in, and check.ps1 to say why they didn't.
#[cfg(unix)]
#[test]
fn a_setup_that_fails_leaves_an_agent_and_says_why() {
    if shell().is_none() {
        return;
    }
    let disc = Disc::new(1);
    let did = disc.set_up("$global:signed = 'NotSigned'");
    let program = disc.0.path("Program Files/Guesthouse/guesthouse-guest.exe");
    let task = format!(
        "task gpupv-agent SYSTEM Highest, {} agent, at startup True, limit 00:00:00",
        program.display()
    );
    assert!(did.contains(&task), "{did:?}");
    assert_eq!(did.last().unwrap(), "start task gpupv-agent");
    assert_eq!(std::fs::read_to_string(program).unwrap(), "program");
    let why = "FAILED: Guesthouse Tools' setup: it ended with 1, and tools-setup.log says why";
    assert_eq!(disc.read("tools-setup.txt").trim_end(), why);
    let log = disc.read("setup.log");
    assert!(log.contains(why), "{log}");
    assert!(
        log.contains("guesthouse-tools-setup.exe is not validly signed (NotSigned), and runs all the same"),
        "{log}"
    );

    let program = disc.0.path("disc/guesthouse-tools-setup.exe");
    std::fs::remove_file(program).unwrap();
    disc.set_up("$global:signed = 'Valid'");
    let none = "FAILED: Guesthouse Tools' setup: the disc has no guesthouse-tools-setup.exe";
    assert_eq!(disc.read("tools-setup.txt").trim_end(), none);
    disc.put("guesthouse-tools-setup.exe", "not to be run");
    disc.set_up("$global:signed = 'Valid'");
    let not_begun = "FAILED: Guesthouse Tools' setup: it did not start: ";
    let said = disc.read("tools-setup.txt");
    assert!(said.starts_with(not_begun) && said.trim_end().lines().count() == 1, "{said}");
}

/// Windows has to restart, which its own setup does anyway. A program on Linux ends with 194 for 3010.
#[cfg(unix)]
#[test]
fn a_setup_that_wants_a_restart_is_done() {
    if shell().is_none() {
        return;
    }
    let disc = Disc::new(3010);
    let text = disc.moved("setup.ps1");
    assert!(text.contains("3010"));
    disc.set_up_as(&text.replace("3010", "194"), "$global:signed = 'Valid'; $global:service = $true");
    assert_eq!(disc.read("tools-setup.txt").trim_end(), "Guesthouse Tools' setup: done");
}

/// What only some discs have: Intel's files with their list, remote access, the serial port's driver and
/// a display driver that stays out. One that fails stops none after it.
#[cfg(unix)]
#[test]
fn setup_does_what_the_disc_has_and_a_step_that_fails_stops_nothing() {
    if shell().is_none() {
        return;
    }
    let disc = Disc::new(0);
    disc.put("display-driver-off", "");
    disc.put("intel/system-files.txt", "list");
    disc.put("nv-files.ps1", "param($List, $StoreFolder)\n\"$(Split-Path -Leaf $List) to $StoreFolder\"");
    disc.put("remote-desktop.ps1", "throw 'no remote desktop'");
    disc.put("ssh.ps1", "'ssh is in'; Write-Error 'and complains'");
    disc.put("windows-serial-driver/vioser.inf", "inf");
    let did = disc.set_up("$global:signed = 'Valid'; $global:service = $true");
    let tools = did.iter().find(|line| line.starts_with("tools setup")).unwrap();
    assert!(tools.ends_with(" driver off"), "{tools}");
    let value = r"value HKLM:\SOFTWARE\INTEL\IGFX\D3D12 EnableTrinity 2 DWord";
    assert!(did.iter().any(|line| line == value), "{did:?}");
    let inf = disc.data("serial-driver/vioser.inf");
    assert!(did.contains(&format!("pnputil /add-driver {} /install", inf.display())), "{did:?}");
    assert_eq!(did.last().unwrap(), "start service GuesthouseAgent");
    assert_eq!(disc.read("system-files.log").trim_end(), "system-files.txt to iigd_dch.inf_amd64_gpupv");
    assert!(disc.read("serial-driver.log").contains("Added driver packages"));
    let access = disc.read("remote-access.log");
    assert!(access.contains("ssh is in") && access.contains("and complains"), "{access}");
    assert!(disc.read("setup.log").contains("FAILED: remote-desktop.ps1: no remote desktop"));
}

/// check.ps1 whole, over a guest that has everything, and then without each thing in turn.
#[cfg(unix)]
#[test]
fn the_check_says_what_is_missing_in_order() {
    if shell().is_none() {
        return;
    }
    let disc = Disc::new(0);
    let helper = disc.0.path("Program Files/Guesthouse/guesthouse-session-0123.exe");
    for file in [
        disc.data("tools-setup.txt"),
        disc.data("cap/x"),
        disc.0.path("store/some_folder/a/b"),
        disc.0.path("Program Files/Guesthouse/setmode.ps1"),
        disc.0.path("Program Files/Guesthouse/console.ps1"),
        helper.clone(),
    ] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "Guesthouse Tools' setup: done\r\n").unwrap();
    }
    let text = disc.moved("check.ps1").replace("@USER@", "zoe");
    let check = |more: &str, expected: u32| {
        let said = run(
            shell().unwrap(),
            &format!(
                "{WINDOWS}
                function Id($Number) {{ [pscustomobject]@{{ SID = [pscustomobject]@{{ Value = $Number }} }} }}
                $global:service = $true; $global:mode = 'Yes'; $global:name = 'x (RDPUDD Chained DD)'
                $global:run = '\"{helper}\"'; $global:members = 'S-1-5-21-500', 'S-1-5-21-1001'
                function bcdedit.exe {{ 'identifier              {{current}}'; \"highestmode             $global:mode\" }}
                function Get-ChildItem($LiteralPath, [switch]$Recurse, [switch]$File, [switch]$Force, $ErrorAction) {{
                    if ($LiteralPath -like 'HKLM:*') {{ [pscustomobject]@{{ PSPath = '/video' }} }}
                    else {{ Microsoft.PowerShell.Management\\Get-ChildItem -LiteralPath $LiteralPath -Recurse -File -ErrorAction SilentlyContinue }}
                }}
                function Get-ItemProperty($LiteralPath, $Name, $ErrorAction) {{ [pscustomobject]@{{ DriverDesc = $global:name; GuesthouseSession = $global:run }} }}
                function Get-LocalUser($Name, $ErrorAction) {{ if ($Name -ne 'zoe') {{ throw \"no user $Name\" }}; Id 'S-1-5-21-1001' }}
                function Get-LocalGroupMember($SID, $ErrorAction) {{ if ($SID -eq 'S-1-5-32-544') {{ $global:members | ForEach-Object {{ Id $_ }} }} }}
                {more}
                $expected = {expected}\n$store_folder = 'some_folder'\n{text}",
                helper = helper.display(),
            ),
        );
        assert!(said.code == Some(0) && said.stderr.is_empty(), "{said}");
        said.last().to_owned()
    };
    assert_eq!(check("", 1), "all there");
    assert_eq!(
        check("$global:service = $false; $global:task = $true; $global:name = 'Guesthouse Display'", 1),
        "all there"
    );
    let all = check(
        "$global:service = $false; $global:mode = 'No'; $global:name = 'Basic'; $global:run = $null; $global:members = @('S-1-5-21-500')",
        3,
    );
    assert_eq!(
        all,
        "driver files: 1 of 3, the largest screen mode, the display's name for Vulkan, the agent's start with Windows, \
         the session's helper, administrator rights for zoe"
    );
    let unknown = check("function Get-LocalUser { throw 'no such account' }", 1);
    assert_eq!(unknown, "administrator rights for zoe: no such account");
}
